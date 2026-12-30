//! Async deterministic evaluator and host runtime for dynamic workflow scripts.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use futures::future::join_all;
use openo1_core::{ContextManager, TurnHook, TurnParams, run_turn_with_hooks};
use openo1_protocol::{
    CapabilityPolicy, Event, EventMsg, ReasoningEffort, SandboxPolicy, TokenUsage,
    TruncationPolicy, UserInputItem,
};
use openo1_tools::handlers::ApplyPatchHandler;
use openo1_tools::{
    ApprovalRequirement, ConcurrencyDomain, ExecutionTier as CapabilityExecutionTier,
    FunctionToolSpec, MutationDomain, ToolCallRuntime, ToolError, ToolHandler, ToolInvocation,
    ToolPayload, ToolRegistry, ToolResult, ToolRouter, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::journal::{WorkflowJournal, hash_agent_input};
use super::parser::{
    ArrayItem, ArrowBody, AssignOp, BinOp, CallArg, Expr, FuncParam, ObjEntry, ParsedWorkflow,
    Pattern, Stmt, TemplatePart, UnaryOp, parse_workflow_script, reject_hidden_characters,
};
use super::{
    DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES, DynamicWorkflowHost, MAX_BATCH_ITEMS, MAX_LOG_ENTRIES,
    MAX_NESTING_DEPTH, MAX_SCRIPT_STEPS, MAX_WORKFLOW_AGENTS_PER_RUN, MAX_WORKFLOW_FILE_READ_BYTES,
    NON_YIELDING_TIMEOUT_MS, RunBudget, WorkflowMeta, builtins, validate_json_schema,
    validate_schema_shape,
};
use crate::boost::workspace_lease::{LeaseRequest, WorkspaceLeaseManager};
use crate::types::{OrchestrationPhase, WorkerArchetype, WorkspaceIsolationMode};
use crate::workflow::RoleRegistry;

#[derive(Debug, Clone)]
pub struct ScriptError {
    pub kind: &'static str,
    pub message: String,
}

impl ScriptError {
    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            kind: "WorkflowError",
            message: msg.into(),
        }
    }
    fn budget(msg: impl Into<String>) -> Self {
        Self {
            kind: "WorkflowBudgetExceededError",
            message: msg.into(),
        }
    }
    fn agent_cap(msg: impl Into<String>) -> Self {
        Self {
            kind: "WorkflowAgentCapError",
            message: msg.into(),
        }
    }
    fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            kind: "WorkflowCancelledError",
            message: msg.into(),
        }
    }
    fn ambiguous(msg: impl Into<String>) -> Self {
        Self {
            kind: "WorkflowAmbiguousError",
            message: msg.into(),
        }
    }
    fn to_js_error(&self) -> JsVal {
        let mut map = BTreeMap::new();
        map.insert("name".to_owned(), JsVal::String(self.kind.to_owned()));
        map.insert("message".to_owned(), JsVal::String(self.message.clone()));
        JsVal::Object(Arc::new(StdMutex::new(map)))
    }
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

type EvalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone)]
enum Flow {
    None,
    Return(JsVal),
    Break,
    Continue,
}

#[derive(Clone)]
struct Closure {
    params: Vec<FuncParam>,
    body: ArrowBody,
    env: Env,
}

#[derive(Clone)]
struct PromiseHandle(tokio::sync::watch::Receiver<Option<Result<JsVal, ScriptError>>>);

impl PromiseHandle {
    fn ready(res: Result<JsVal, ScriptError>) -> Self {
        let (_tx, rx) = tokio::sync::watch::channel(Some(res));
        Self(rx)
    }

    fn spawn(fut: Pin<Box<dyn Future<Output = Result<JsVal, ScriptError>> + Send + 'static>>) -> Self {
        let (tx, rx) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let res = tokio::spawn(fut)
                .await
                .unwrap_or_else(|e| Err(ScriptError::runtime(format!("workflow task panicked: {e}"))));
            let _ = tx.send(Some(res));
        });
        Self(rx)
    }

    async fn resolve(&self) -> Result<JsVal, ScriptError> {
        let mut rx = self.0.clone();
        loop {
            if let Some(res) = rx.borrow().as_ref() {
                return res.clone();
            }
            if rx.changed().await.is_err() {
                return Err(ScriptError::runtime("workflow promise channel closed"));
            }
        }
    }
}

#[derive(Clone)]
enum NativeFn {
    Boolean,
    StringFn,
    NumberFn,
    JsonStringify,
    JsonParse,
    MathFloor,
    MathCeil,
    MathRound,
    MathMin,
    MathMax,
    MathAbs,
    ArrayIsArray,
    ObjectKeys,
    ObjectValues,
    ObjectEntries,
    Phase,
    Log,
    Agent,
    Pipeline,
    Parallel,
    Workflow,
    Store,
    Load,
    WaitCell,
    HostTool(String),
    BudgetSpent,
    BudgetRemaining,
}

#[derive(Clone)]
enum JsVal {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Arc<StdMutex<Vec<JsVal>>>),
    Object(Arc<StdMutex<BTreeMap<String, JsVal>>>),
    Set(Arc<StdMutex<Vec<JsVal>>>),
    Map(Arc<StdMutex<Vec<(JsVal, JsVal)>>>),
    Closure(Arc<Closure>),
    Native(NativeFn),
    Promise(PromiseHandle),
    Budget,
}

impl std::fmt::Debug for JsVal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undefined => write!(f, "undefined"),
            Self::Null => write!(f, "null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Number(n) => write!(f, "{n}"),
            Self::String(s) => write!(f, "{s:?}"),
            Self::Array(a) => write!(
                f,
                "Array({})",
                a.lock().unwrap_or_else(PoisonError::into_inner).len()
            ),
            Self::Object(o) => write!(
                f,
                "Object({})",
                o.lock().unwrap_or_else(PoisonError::into_inner).len()
            ),
            Self::Set(s) => write!(f, "Set({})", s.lock().unwrap_or_else(PoisonError::into_inner).len()),
            Self::Map(m) => write!(f, "Map({})", m.lock().unwrap_or_else(PoisonError::into_inner).len()),
            Self::Closure(_) => write!(f, "[Function]"),
            Self::Native(_) => write!(f, "[NativeFunction]"),
            Self::Promise(_) => write!(f, "[Promise]"),
            Self::Budget => write!(f, "[Budget]"),
        }
    }
}

impl JsVal {
    fn from_json(v: Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Number(n) => Self::Number(n.as_f64().unwrap_or(0.0)),
            Value::String(s) => Self::String(s),
            Value::Array(arr) => Self::Array(Arc::new(StdMutex::new(
                arr.into_iter().map(Self::from_json).collect(),
            ))),
            Value::Object(map) => Self::Object(Arc::new(StdMutex::new(
                map.into_iter()
                    .map(|(k, v)| (k, Self::from_json(v)))
                    .collect(),
            ))),
        }
    }

    fn to_json(&self) -> Value {
        let mut seen = Vec::new();
        let mut node_budget = 50_000usize;
        self.to_json_inner(0, &mut seen, &mut node_budget)
    }

    fn to_json_inner(&self, depth: usize, seen: &mut Vec<usize>, node_budget: &mut usize) -> Value {
        const MAX_SERIALIZE_DEPTH: usize = 32;
        if depth > MAX_SERIALIZE_DEPTH || *node_budget == 0 {
            return Value::Null;
        }
        *node_budget -= 1;
        match self {
            Self::Undefined | Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Number(n) => serde_json::Number::from_f64(*n)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            Self::String(s) => Value::String(s.clone()),
            Self::Array(arr) => {
                let ptr = Arc::as_ptr(arr) as *const () as usize;
                if seen.contains(&ptr) {
                    return Value::Null;
                }
                let items = arr
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                seen.push(ptr);
                let out = Value::Array(
                    items
                        .iter()
                        .map(|v| v.to_json_inner(depth + 1, seen, node_budget))
                        .collect(),
                );
                seen.pop();
                out
            }
            Self::Object(map) => {
                let ptr = Arc::as_ptr(map) as *const () as usize;
                if seen.contains(&ptr) {
                    return Value::Null;
                }
                let entries: Vec<(String, JsVal)> = map
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|(_, v)| {
                        !matches!(v, Self::Undefined | Self::Closure(_) | Self::Native(_))
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                seen.push(ptr);
                let out = Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k, v.to_json_inner(depth + 1, seen, node_budget)))
                        .collect(),
                );
                seen.pop();
                out
            }
            Self::Set(items) => {
                let ptr = Arc::as_ptr(items) as *const () as usize;
                if seen.contains(&ptr) {
                    return Value::Null;
                }
                let snap = items
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                seen.push(ptr);
                let out = Value::Array(
                    snap.iter()
                        .map(|v| v.to_json_inner(depth + 1, seen, node_budget))
                        .collect(),
                );
                seen.pop();
                out
            }
            Self::Map(entries) => {
                let ptr = Arc::as_ptr(entries) as *const () as usize;
                if seen.contains(&ptr) {
                    return Value::Null;
                }
                let snap = entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                seen.push(ptr);
                let out = Value::Array(
                    snap.iter()
                        .map(|(k, v)| {
                            Value::Array(vec![
                                k.to_json_inner(depth + 1, seen, node_budget),
                                v.to_json_inner(depth + 1, seen, node_budget),
                            ])
                        })
                        .collect(),
                );
                seen.pop();
                out
            }
            Self::Budget => Value::Null,
            Self::Closure(_) | Self::Native(_) | Self::Promise(_) => Value::Null,
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::String(s) => !s.is_empty(),
            _ => true,
        }
    }

    fn js_typeof(&self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Null | Self::Array(_) | Self::Object(_) | Self::Set(_) | Self::Map(_) | Self::Budget | Self::Promise(_) => "object",
            Self::Bool(_) => "boolean",
            Self::Number(_) => "number",
            Self::String(_) => "string",
            Self::Closure(_) | Self::Native(_) => "function",
        }
    }

    fn to_js_string(&self) -> String {
        let mut seen = Vec::new();
        let mut node_budget = 50_000usize;
        self.to_js_string_inner(0, &mut seen, &mut node_budget)
    }

    fn to_js_string_inner(
        &self,
        depth: usize,
        seen: &mut Vec<usize>,
        node_budget: &mut usize,
    ) -> String {
        const MAX_SERIALIZE_DEPTH: usize = 32;
        if depth > MAX_SERIALIZE_DEPTH || *node_budget == 0 {
            return "[Circular]".to_owned();
        }
        *node_budget -= 1;
        match self {
            Self::Undefined => "undefined".to_owned(),
            Self::Null => "null".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.is_nan() {
                    "NaN".to_owned()
                } else if n.is_infinite() {
                    if *n > 0.0 {
                        "Infinity".to_owned()
                    } else {
                        "-Infinity".to_owned()
                    }
                } else if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                }
            }
            Self::String(s) => s.clone(),
            Self::Array(arr) => {
                let ptr = Arc::as_ptr(arr) as *const () as usize;
                if seen.contains(&ptr) {
                    return String::new();
                }
                let snap = arr
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                seen.push(ptr);
                let out = snap
                    .iter()
                    .map(|v| {
                        if v.is_nullish() {
                            String::new()
                        } else {
                            v.to_js_string_inner(depth + 1, seen, node_budget)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                seen.pop();
                out
            }
            Self::Object(_) => "[object Object]".to_owned(),
            Self::Set(_) => "[object Set]".to_owned(),
            Self::Map(_) => "[object Map]".to_owned(),
            Self::Budget => "[object Budget]".to_owned(),
            Self::Closure(_) | Self::Native(_) => "[Function]".to_owned(),
            Self::Promise(_) => "[object Promise]".to_owned(),
        }
    }

    fn to_number(&self) -> f64 {
        match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.0,
            Self::Bool(b) => if *b { 1.0 } else { 0.0 },
            Self::Number(n) => *n,
            Self::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
            _ => f64::NAN,
        }
    }

    fn strict_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => Arc::ptr_eq(a, b),
            (Self::Array(a), Self::Array(b)) => Arc::ptr_eq(a, b),
            (Self::Set(a), Self::Set(b)) => Arc::ptr_eq(a, b),
            (Self::Map(a), Self::Map(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn loose_eq(&self, other: &Self) -> bool {
        if self.strict_eq(other) {
            return true;
        }
        matches!(
            (self, other),
            (Self::Null, Self::Undefined) | (Self::Undefined, Self::Null)
        )
    }

    fn is_nullish(&self) -> bool {
        matches!(self, Self::Null | Self::Undefined)
    }
}

#[derive(Clone)]
struct Env {
    frame: Arc<StdMutex<BTreeMap<String, (JsVal, bool)>>>, // (val, is_const)
    parent: Option<Box<Env>>,
}

impl Env {
    fn root() -> Self {
        Self {
            frame: Arc::new(StdMutex::new(BTreeMap::new())),
            parent: None,
        }
    }

    fn child(&self) -> Self {
        Self {
            frame: Arc::new(StdMutex::new(BTreeMap::new())),
            parent: Some(Box::new(self.clone())),
        }
    }

    fn define(&self, name: String, val: JsVal, is_const: bool) {
        self.frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, (val, is_const));
    }

    fn get(&self, name: &str) -> Option<JsVal> {
        let mut cur = Some(self.clone());
        while let Some(env) = cur {
            if let Some((val, _)) = env
                .frame
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(name)
            {
                return Some(val.clone());
            }
            cur = env.parent.map(|b| *b);
        }
        None
    }

    fn set(&self, name: &str, val: JsVal) -> Result<(), ScriptError> {
        let mut cur = Some(self.clone());
        while let Some(env) = cur {
            let mut map = env.frame.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((slot, is_const)) = map.get_mut(name) {
                if *is_const {
                    return Err(ScriptError::runtime(format!(
                        "Assignment to constant variable '{name}'"
                    )));
                }
                *slot = val;
                return Ok(());
            }
            drop(map);
            cur = env.parent.map(|b| *b);
        }
        Err(ScriptError::runtime(format!("ReferenceError: '{name}' is not defined")))
    }
}

/// Deterministic hierarchical scope path for positional `journal.jsonl` caching.
/// `kv_counter` is tracked independently from `counter` while preserving the full
/// branch hierarchy (e.g. `0`, `1/par[0]/kv/0`, `1/par[1]/kv/0`, `2`).
#[derive(Clone)]
struct ScopePath {
    prefix: String,
    counter: Arc<AtomicUsize>,
    kv_counter: Arc<AtomicUsize>,
}

impl ScopePath {
    fn root() -> Self {
        Self {
            prefix: String::new(),
            counter: Arc::new(AtomicUsize::new(0)),
            kv_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn next_index(&self) -> usize {
        self.counter.fetch_add(1, Ordering::Relaxed)
    }

    fn next_key(&self) -> String {
        let idx = self.next_index();
        if self.prefix.is_empty() {
            idx.to_string()
        } else {
            format!("{}/{idx}", self.prefix)
        }
    }

    fn next_kv_key(&self) -> String {
        let idx = self.kv_counter.fetch_add(1, Ordering::Relaxed);
        if self.prefix.is_empty() {
            format!("kv/{idx}")
        } else {
            format!("{}/kv/{idx}", self.prefix)
        }
    }

    fn child(&self, segment: String) -> Self {
        let prefix = if self.prefix.is_empty() {
            segment
        } else {
            format!("{}/{segment}", self.prefix)
        };
        Self {
            prefix,
            counter: Arc::new(AtomicUsize::new(0)),
            kv_counter: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowPhaseProgress {
    pub index: usize,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunSummary {
    pub run_id: String,
    #[serde(default)]
    pub workflow_lineage_id: String,
    pub workflow_name: String,
    pub status: String,
    pub result: Value,
    pub agent_count: usize,
    pub replayed_agents: usize,
    pub max_concurrent_agents: usize,
    pub total_tokens: u64,
    pub output_tokens: u64,
    pub total_tool_calls: u64,
    pub duration_ms: u64,
    pub phases: Vec<WorkflowPhaseProgress>,
    pub logs: Vec<String>,
    pub error: Option<String>,
    pub dropped_for_budget: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_ops: Vec<super::journal::AmbiguousOpRecord>,
}

#[derive(Clone)]
struct SharedRunState {
    host: DynamicWorkflowHost,
    workflow_run_id: String,
    workflow_lineage_id: String,
    workflow_name: String,
    journal: WorkflowJournal,
    budget: Arc<RunBudget>,
    agent_count: Arc<AtomicUsize>,
    dropped_for_budget: Arc<AtomicUsize>,
    current_phase: Arc<StdMutex<String>>,
    phases: Arc<StdMutex<Vec<WorkflowPhaseProgress>>>,
    logs: Arc<StdMutex<Vec<String>>>,
    roles: Arc<RoleRegistry>,
    steps: Arc<std::sync::atomic::AtomicU64>,
    last_yield: Arc<StdMutex<Instant>>,
    loop_turns: Arc<AtomicUsize>,
    nesting_depth: usize,
    workflow_files_read: Arc<AtomicUsize>,
    scope_path: ScopePath,
    workflow_dir: std::path::PathBuf,
    host_tools: Arc<openo1_tools::ToolRouter>,
    host_tool_specs: Arc<Vec<openo1_tools::ToolSpec>>,
    /// Rust-owned unresolved `AmbiguousPaused` operations. JS `try/catch` and
    /// `pipeline()`/`parallel()` error-to-null conversion CANNOT clear this set.
    ambiguous_ops: Arc<StdMutex<BTreeMap<String, super::journal::AmbiguousOpRecord>>>,
    /// Branch-scoped KV dependency stamps observed before invoking `agent()`.
    kv_deps: Arc<StdMutex<BTreeMap<String, super::journal::KvReadDep>>>,
    cancel: CancellationToken,
}

impl SharedRunState {
    fn child_scope(&self, segment: String) -> Self {
        let mut cloned = self.clone();
        cloned.scope_path = self.scope_path.child(segment);
        let deps_snapshot = self
            .kv_deps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        cloned.kv_deps = Arc::new(StdMutex::new(deps_snapshot));
        cloned
    }

    fn record_ambiguous_op(&self, op: super::journal::AmbiguousOpRecord) {
        self.ambiguous_ops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(op.logical_op_id.clone(), op);
    }

    fn snapshot_kv_deps(&self) -> Vec<super::journal::KvReadDep> {
        self.kv_deps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn merge_kv_deps_from(&self, other: &Self) {
        let incoming = other
            .kv_deps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if incoming.is_empty() {
            return;
        }
        let mut target = self.kv_deps.lock().unwrap_or_else(PoisonError::into_inner);
        for (k, v) in incoming {
            target
                .entry(k)
                .and_modify(|cur| {
                    if v.rev > cur.rev || (v.rev == cur.rev && v.existed && !cur.existed) {
                        *cur = v.clone();
                    }
                })
                .or_insert(v);
        }
    }

    fn emit_phase(&self, title: String) {
        let index = {
            let mut cur = self
                .current_phase
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *cur = title.clone();
            drop(cur);
            let mut list = self.phases.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = list.iter().find(|p| p.title == title) {
                existing.index
            } else {
                let idx = list.len();
                if list.len() < MAX_LOG_ENTRIES {
                    list.push(WorkflowPhaseProgress {
                        index: idx,
                        title: title.clone(),
                    });
                }
                idx
            }
        };
        let _ = self.host.event_tx.send(Event {
            id: self.host.run_id.clone(),
            msg: EventMsg::OrchestrationPhaseChanged {
                run_id: self.host.run_id.clone(),
                from_phase: "workflow".to_owned(),
                to_phase: format!("workflow_phase_{index}: {title}"),
                reason: format!("[{}] {}", self.workflow_name, title),
            },
        });
    }

    fn append_log(&self, message: String) {
        let mut logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        logs.push(message);
        if logs.len() > MAX_LOG_ENTRIES {
            let overflow = logs.len() - MAX_LOG_ENTRIES;
            logs.drain(0..overflow);
        }
    }

    fn tick_step(&self) -> Result<(), ScriptError> {
        if self.cancel.is_cancelled() {
            return Err(ScriptError::cancelled("workflow cancelled"));
        }
        let n = self.steps.fetch_add(1, Ordering::Relaxed) + 1;
        if n > MAX_SCRIPT_STEPS {
            return Err(ScriptError::runtime(format!(
                "Script exceeded maximum deterministic step limit ({MAX_SCRIPT_STEPS})"
            )));
        }
        Ok(())
    }

    fn tick_loop(&self) -> Result<(), ScriptError> {
        self.tick_step()?;
        // Check non-yielding wall clock every 16 iterations (mirrors `__wRg$loop`).
        let turn = self.loop_turns.fetch_add(1, Ordering::Relaxed) + 1;
        if (turn & 15) == 0 {
            let elapsed = self
                .last_yield
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed()
                .as_millis() as u64;
            if elapsed > NON_YIELDING_TIMEOUT_MS {
                return Err(ScriptError::runtime(format!(
                    "Script execution timed out after {NON_YIELDING_TIMEOUT_MS}ms without yielding"
                )));
            }
        }
        Ok(())
    }

    fn mark_yield(&self) {
        *self
            .last_yield
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub async fn execute_workflow(
    host: DynamicWorkflowHost,
    workflow_run_id: String,
    script: &str,
    args: Value,
    resume_from_run_id: Option<&str>,
) -> Result<(WorkflowMeta, WorkflowRunSummary), String> {
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let cancel = host.parent_cancel.child_token();
    execute_workflow_with_shared(host, workflow_run_id, script, args, resume_from_run_id, logs, cancel).await
}

pub async fn execute_workflow_with_shared(
    host: DynamicWorkflowHost,
    workflow_run_id: String,
    script: &str,
    args: Value,
    resume_from_run_id: Option<&str>,
    logs: Arc<StdMutex<Vec<String>>>,
    cancel: CancellationToken,
) -> Result<(WorkflowMeta, WorkflowRunSummary), String> {
    let started = Instant::now();
    let parsed = parse_workflow_script(script)?;
    let meta = parsed.meta.clone();
    let workflow_dir = host.runtime_dir.join("workflows");
    let run_dir = workflow_dir.join(&workflow_run_id);

    let resume_path_buf = if let Some(prev_id) = resume_from_run_id {
        if !valid_run_id(prev_id) {
            return Err("resumeFromRunId must match wf_<alphanumeric>".to_owned());
        }
        Some(workflow_dir.join(prev_id).join("journal.jsonl"))
    } else {
        None
    };
    let resume_ref = resume_from_run_id.zip(resume_path_buf.as_deref());
    let journal = WorkflowJournal::open(&run_dir, &workflow_run_id, resume_ref)?;

    let parent_baseline = host
        .parent_usage
        .as_ref()
        .map(|reader| reader())
        .unwrap_or_default();
    let budget = Arc::new(RunBudget::from_mode_and_baseline(
        host.budget_mode,
        parent_baseline,
    ));
    // Always cancel any unawaited/orphan agent tasks when the workflow exits.
    let _cancel_guard = CancelOnDrop(cancel.clone());
    let initial_phase = meta
        .phases
        .first()
        .map(|p| p.title.clone())
        .unwrap_or_else(|| meta.name.clone());

    let eff_policy = effective_capability_policy(&host);
    let mut host_registry = host.capabilities.build_tool_registry(
        &eff_policy,
        openo1_tools::ExecutionTier::WorkStandard,
        None,
    );
    host_registry.unregister(super::WORKFLOW_TOOL_NAME);
    let host_tool_specs = Arc::new(host_registry.specs());
    let host_tools = Arc::new(openo1_tools::ToolRouter::new(host_registry));

    let initial_ambiguous: BTreeMap<String, super::journal::AmbiguousOpRecord> = journal
        .prior_unresolved_ambiguous()
        .into_iter()
        .map(|op| (op.logical_op_id.clone(), op))
        .collect();
    let workflow_lineage_id = journal.lineage_id().to_owned();
    let shared = SharedRunState {
        host: host.clone(),
        workflow_run_id: workflow_run_id.clone(),
        workflow_lineage_id: workflow_lineage_id.clone(),
        workflow_name: meta.name.clone(),
        journal: journal.clone(),
        budget: Arc::clone(&budget),
        agent_count: Arc::new(AtomicUsize::new(0)),
        dropped_for_budget: Arc::new(AtomicUsize::new(0)),
        current_phase: Arc::new(StdMutex::new(initial_phase)),
        phases: Arc::new(StdMutex::new(Vec::new())),
        logs,
        roles: Arc::new(RoleRegistry::with_builtins()),
        steps: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        last_yield: Arc::new(StdMutex::new(Instant::now())),
        loop_turns: Arc::new(AtomicUsize::new(0)),
        nesting_depth: 0,
        workflow_files_read: Arc::new(AtomicUsize::new(script.len())),
        scope_path: ScopePath::root(),
        workflow_dir,
        host_tools,
        host_tool_specs,
        ambiguous_ops: Arc::new(StdMutex::new(initial_ambiguous)),
        kv_deps: Arc::new(StdMutex::new(BTreeMap::new())),
        cancel,
    };

    let eval_res = run_parsed_script(&shared, &parsed, JsVal::from_json(args)).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let phases = shared
        .phases
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let logs = shared
        .logs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let ambiguous_ops: Vec<super::journal::AmbiguousOpRecord> = shared
        .ambiguous_ops
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect();

    let (status, result, error) = if !ambiguous_ops.is_empty() {
        // Rust-owned guard: unresolved side-effecting ops ALWAYS prevent reporting
        // `completed`, even if JS caught the error or `parallel()` mapped it to `null`.
        let op_ids: Vec<&str> = ambiguous_ops
            .iter()
            .map(|o| o.logical_op_id.as_str())
            .collect();
        let val = match eval_res {
            Ok(v) => v.to_json(),
            Err(_) => Value::Null,
        };
        let msg = format!(
            "workflow paused with {} unresolved ambiguous operation(s): {}",
            ambiguous_ops.len(),
            op_ids.join(", ")
        );
        ("ambiguous_paused".to_owned(), val, Some(msg))
    } else {
        match eval_res {
            Ok(val) => ("completed".to_owned(), val.to_json(), None),
            Err(err) => {
                let st = if err.kind == "WorkflowCancelledError" {
                    "cancelled"
                } else {
                    "failed"
                };
                (st.to_owned(), Value::Null, Some(err.to_string()))
            }
        }
    };

    let summary = WorkflowRunSummary {
        run_id: workflow_run_id,
        workflow_lineage_id,
        workflow_name: meta.name.clone(),
        status,
        result,
        agent_count: shared.agent_count.load(Ordering::Relaxed),
        replayed_agents: shared.journal.replayed_count(),
        max_concurrent_agents: host.concurrency_gate.limit(),
        total_tokens: budget.spent_total_tokens.load(Ordering::Relaxed),
        output_tokens: budget.spent_output_tokens.load(Ordering::Relaxed),
        total_tool_calls: budget.spent_tool_calls.load(Ordering::Relaxed),
        duration_ms,
        phases,
        logs,
        error,
        dropped_for_budget: shared.dropped_for_budget.load(Ordering::Relaxed),
        ambiguous_ops,
    };
    Ok((meta, summary))
}

pub fn valid_run_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("wf_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 48
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn build_env(args: JsVal, host_tool_specs: &[openo1_tools::ToolSpec]) -> Env {
    let env = Env::root();
    env.define("args".to_owned(), args, true);
    env.define("budget".to_owned(), JsVal::Budget, true);
    env.define("Infinity".to_owned(), JsVal::Number(f64::INFINITY), true);
    env.define("NaN".to_owned(), JsVal::Number(f64::NAN), true);
    env.define("Boolean".to_owned(), JsVal::Native(NativeFn::Boolean), true);
    env.define("String".to_owned(), JsVal::Native(NativeFn::StringFn), true);
    env.define("Number".to_owned(), JsVal::Native(NativeFn::NumberFn), true);
    env.define("phase".to_owned(), JsVal::Native(NativeFn::Phase), true);
    env.define("log".to_owned(), JsVal::Native(NativeFn::Log), true);
    env.define("agent".to_owned(), JsVal::Native(NativeFn::Agent), true);
    env.define("pipeline".to_owned(), JsVal::Native(NativeFn::Pipeline), true);
    env.define("parallel".to_owned(), JsVal::Native(NativeFn::Parallel), true);
    env.define("workflow".to_owned(), JsVal::Native(NativeFn::Workflow), true);
    env.define("store".to_owned(), JsVal::Native(NativeFn::Store), true);
    env.define("load".to_owned(), JsVal::Native(NativeFn::Load), true);
    env.define("wait".to_owned(), JsVal::Native(NativeFn::WaitCell), true);

    let mut tools_obj = BTreeMap::new();
    let mut all_tools_arr = Vec::with_capacity(host_tool_specs.len());
    for spec in host_tool_specs {
        let name = spec.name().to_owned();
        tools_obj.insert(name.clone(), JsVal::Native(NativeFn::HostTool(name.clone())));
        let desc = match spec {
            openo1_tools::ToolSpec::Function(f) => f.description.as_str(),
            openo1_tools::ToolSpec::Freeform(f) => f.description.as_str(),
        };
        let params = match spec {
            openo1_tools::ToolSpec::Function(f) => JsVal::from_json(f.parameters.clone()),
            openo1_tools::ToolSpec::Freeform(_) => JsVal::Null,
        };
        let mut entry = BTreeMap::new();
        entry.insert("name".to_owned(), JsVal::String(name));
        entry.insert("description".to_owned(), JsVal::String(desc.to_owned()));
        entry.insert("parameters".to_owned(), params);
        all_tools_arr.push(JsVal::Object(Arc::new(StdMutex::new(entry))));
    }
    env.define(
        "tools".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(tools_obj))),
        true,
    );
    env.define(
        "ALL_TOOLS".to_owned(),
        JsVal::Array(Arc::new(StdMutex::new(all_tools_arr))),
        true,
    );

    let mut json_obj = BTreeMap::new();
    json_obj.insert(
        "stringify".to_owned(),
        JsVal::Native(NativeFn::JsonStringify),
    );
    json_obj.insert("parse".to_owned(), JsVal::Native(NativeFn::JsonParse));
    env.define(
        "JSON".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(json_obj))),
        true,
    );

    let mut math_obj = BTreeMap::new();
    math_obj.insert("floor".to_owned(), JsVal::Native(NativeFn::MathFloor));
    math_obj.insert("ceil".to_owned(), JsVal::Native(NativeFn::MathCeil));
    math_obj.insert("round".to_owned(), JsVal::Native(NativeFn::MathRound));
    math_obj.insert("min".to_owned(), JsVal::Native(NativeFn::MathMin));
    math_obj.insert("max".to_owned(), JsVal::Native(NativeFn::MathMax));
    math_obj.insert("abs".to_owned(), JsVal::Native(NativeFn::MathAbs));
    env.define(
        "Math".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(math_obj))),
        true,
    );

    let mut array_obj = BTreeMap::new();
    array_obj.insert(
        "isArray".to_owned(),
        JsVal::Native(NativeFn::ArrayIsArray),
    );
    env.define(
        "Array".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(array_obj))),
        true,
    );

    let mut object_obj = BTreeMap::new();
    object_obj.insert("keys".to_owned(), JsVal::Native(NativeFn::ObjectKeys));
    object_obj.insert("values".to_owned(), JsVal::Native(NativeFn::ObjectValues));
    object_obj.insert("entries".to_owned(), JsVal::Native(NativeFn::ObjectEntries));
    env.define(
        "Object".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(object_obj))),
        true,
    );

    let mut console_obj = BTreeMap::new();
    console_obj.insert("log".to_owned(), JsVal::Native(NativeFn::Log));
    console_obj.insert("warn".to_owned(), JsVal::Native(NativeFn::Log));
    console_obj.insert("error".to_owned(), JsVal::Native(NativeFn::Log));
    env.define(
        "console".to_owned(),
        JsVal::Object(Arc::new(StdMutex::new(console_obj))),
        true,
    );

    env
}

fn run_parsed_script<'a>(
    shared: &'a SharedRunState,
    parsed: &'a ParsedWorkflow,
    args: JsVal,
) -> EvalFuture<'a, Result<JsVal, ScriptError>> {
    Box::pin(async move {
        let env = build_env(args, &shared.host_tool_specs);
        match eval_block(shared, &env, &parsed.body).await? {
            Flow::Return(val) => match val {
                JsVal::Promise(p) => p.resolve().await,
                other => Ok(other),
            },
            _ => Ok(JsVal::Undefined),
        }
    })
}

fn bind_pattern(env: &Env, pattern: &Pattern, val: JsVal, is_const: bool) {
    match pattern {
        Pattern::Ident(name) => env.define(name.clone(), val, is_const),
        Pattern::Object(fields) => {
            for (key, binding) in fields {
                let v = match &val {
                    JsVal::Object(map) => map
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(key)
                        .cloned()
                        .unwrap_or(JsVal::Undefined),
                    _ => JsVal::Undefined,
                };
                env.define(binding.clone(), v, is_const);
            }
        }
                Pattern::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                if let Some(binding) = item {
                    let v = match &val {
                        JsVal::Array(arr) => arr
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get(i)
                            .cloned()
                            .unwrap_or(JsVal::Undefined),
                        _ => JsVal::Undefined,
                    };
                    env.define(binding.clone(), v, is_const);
                }
            }
        }
    }
}

fn hoist_functions(env: &Env, stmts: &[Stmt]) {
    for stmt in stmts {
        if let Stmt::FuncDecl { name, params, body } = stmt {
            let closure = Arc::new(Closure {
                params: params.clone(),
                body: ArrowBody::Block(body.clone()),
                env: env.clone(),
            });
            env.define(name.clone(), JsVal::Closure(closure), false);
        }
    }
}

fn eval_block<'a>(
    shared: &'a SharedRunState,
    env: &'a Env,
    stmts: &'a [Stmt],
) -> EvalFuture<'a, Result<Flow, ScriptError>> {
    Box::pin(async move {
        hoist_functions(env, stmts);
        for stmt in stmts {
            match eval_stmt(shared, env, stmt).await? {
                Flow::None => {}
                flow => return Ok(flow),
            }
        }
        Ok(Flow::None)
    })
}

fn eval_stmt<'a>(
    shared: &'a SharedRunState,
    env: &'a Env,
    stmt: &'a Stmt,
) -> EvalFuture<'a, Result<Flow, ScriptError>> {
    Box::pin(async move {
        shared.tick_step()?;
        match stmt {
            Stmt::Empty => Ok(Flow::None),
            Stmt::VarDecl { is_const, decls } => {
                for (pat, init) in decls {
                    let val = match init {
                        Some(expr) => eval_expr(shared, env, expr).await?,
                        None => JsVal::Undefined,
                    };
                    bind_pattern(env, pat, val, *is_const);
                }
                Ok(Flow::None)
            }
            Stmt::FuncDecl { .. } => {
                // Already hoisted at the top of the enclosing block scope.
                Ok(Flow::None)
            }
            Stmt::Block(stmts) => eval_block(shared, &env.child(), stmts).await,
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if eval_expr(shared, env, cond).await?.truthy() {
                    eval_block(shared, &env.child(), then_branch).await
                } else if let Some(eb) = else_branch {
                    eval_block(shared, &env.child(), eb).await
                } else {
                    Ok(Flow::None)
                }
            }
            Stmt::While { cond, body } => {
                while eval_expr(shared, env, cond).await?.truthy() {
                    shared.tick_loop()?;
                    match eval_block(shared, &env.child(), body).await? {
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Break => break,
                        Flow::Continue | Flow::None => {}
                    }
                }
                Ok(Flow::None)
            }
            Stmt::ForOf {
                pattern,
                iter,
                body,
            } => {
                let items = match eval_expr(shared, env, iter).await? {
                    JsVal::Array(arr) => arr.lock().unwrap_or_else(PoisonError::into_inner).clone(),
                    JsVal::Set(set) => set.lock().unwrap_or_else(PoisonError::into_inner).clone(),
                    JsVal::String(s) => s.chars().map(|c| JsVal::String(c.to_string())).collect(),
                    other => {
                        return Err(ScriptError::runtime(format!(
                            "value is not iterable in for..of: {other:?}"
                        )));
                    }
                };
                for item in items {
                    shared.tick_loop()?;
                    let inner = env.child();
                    bind_pattern(&inner, pattern, item, true);
                    match eval_block(shared, &inner, body).await? {
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Break => break,
                        Flow::Continue | Flow::None => {}
                    }
                }
                Ok(Flow::None)
            }
            Stmt::ForC {
                init,
                cond,
                update,
                body,
            } => {
                let loop_env = env.child();
                if let Some(init_stmt) = init {
                    let _ = eval_stmt(shared, &loop_env, init_stmt).await?;
                }
                loop {
                    shared.tick_loop()?;
                    if let Some(c) = cond
                        && !eval_expr(shared, &loop_env, c).await?.truthy()
                    {
                        break;
                    }
                    match eval_block(shared, &loop_env.child(), body).await? {
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Break => break,
                        Flow::Continue | Flow::None => {}
                    }
                    if let Some(u) = update {
                        let _ = eval_expr(shared, &loop_env, u).await?;
                    }
                }
                Ok(Flow::None)
            }
            Stmt::Try {
                body,
                catch_param,
                catch_body,
                finally_body,
            } => {
                let mut res = eval_block(shared, &env.child(), body).await;
                if let Err(err) = res.as_ref()
                    && err.kind != "WorkflowCancelledError"
                    && let Some(cb) = catch_body
                {
                    let err_obj = err.to_js_error();
                    let catch_env = env.child();
                    if let Some(name) = catch_param {
                        catch_env.define(name.clone(), err_obj, false);
                    }
                    res = eval_block(shared, &catch_env, cb).await;
                }
                if let Some(fb) = finally_body {
                    let f_res = eval_block(shared, &env.child(), fb).await?;
                    if !matches!(f_res, Flow::None) {
                        return Ok(f_res);
                    }
                }
                res
            }
            Stmt::Return(expr) => {
                let val = match expr {
                    Some(e) => eval_expr(shared, env, e).await?,
                    None => JsVal::Undefined,
                };
                Ok(Flow::Return(val))
            }
            Stmt::Throw(expr) => {
                let val = eval_expr(shared, env, expr).await?;
                let msg = match val {
                    JsVal::Object(ref map) => map
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get("message")
                        .cloned()
                        .map(|v| v.to_js_string())
                        .unwrap_or_else(|| val.to_js_string()),
                    other => other.to_js_string(),
                };
                Err(ScriptError::runtime(msg))
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Expr(expr) => {
                let _ = eval_expr(shared, env, expr).await?;
                Ok(Flow::None)
            }
        }
    })
}

fn eval_call_args<'a>(
    shared: &'a SharedRunState,
    env: &'a Env,
    args: &'a [CallArg],
) -> EvalFuture<'a, Result<Vec<JsVal>, ScriptError>> {
    Box::pin(async move {
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            match arg {
                CallArg::Expr(e) => out.push(eval_expr(shared, env, e).await?),
                CallArg::Spread(e) => match eval_expr(shared, env, e).await? {
                    JsVal::Array(arr) => {
                        out.extend(arr.lock().unwrap_or_else(PoisonError::into_inner).clone())
                    }
                    other => out.push(other),
                },
            }
        }
        Ok(out)
    })
}

fn eval_expr<'a>(
    shared: &'a SharedRunState,
    env: &'a Env,
    expr: &'a Expr,
) -> EvalFuture<'a, Result<JsVal, ScriptError>> {
    Box::pin(async move {
        shared.tick_step()?;
        match expr {
            Expr::Undefined => Ok(JsVal::Undefined),
            Expr::Null => Ok(JsVal::Null),
            Expr::Bool(b) => Ok(JsVal::Bool(*b)),
            Expr::Number(n) => Ok(JsVal::Number(*n)),
            Expr::String(s) => Ok(JsVal::String(s.clone())),
            Expr::Template(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        TemplatePart::Text(t) => out.push_str(t),
                        TemplatePart::Expr(e) => {
                            let val = eval_expr(shared, env, e).await?;
                            out.push_str(&val.to_js_string());
                        }
                    }
                }
                Ok(JsVal::String(out))
            }
            Expr::Ident(name) => env
                .get(name)
                .ok_or_else(|| ScriptError::runtime(format!("ReferenceError: '{name}' is not defined"))),
            Expr::Array(items) => {
                let mut arr = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        ArrayItem::Expr(e) => arr.push(eval_expr(shared, env, e).await?),
                        ArrayItem::Spread(e) => match eval_expr(shared, env, e).await? {
                            JsVal::Array(sub) => {
                                arr.extend(sub.lock().unwrap_or_else(PoisonError::into_inner).clone())
                            }
                            other => arr.push(other),
                        },
                    }
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(arr))))
            }
            Expr::Object(entries) => {
                let mut map = BTreeMap::new();
                for entry in entries {
                    match entry {
                        ObjEntry::Prop { key, value } => {
                            let v = eval_expr(shared, env, value).await?;
                            map.insert(key.clone(), v);
                        }
                        ObjEntry::Spread(e) => {
                            if let JsVal::Object(sub) = eval_expr(shared, env, e).await? {
                                let snap = sub
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .clone();
                                map.extend(snap);
                            }
                        }
                    }
                }
                Ok(JsVal::Object(Arc::new(StdMutex::new(map))))
            }
            Expr::Arrow { params, body } => Ok(JsVal::Closure(Arc::new(Closure {
                params: params.clone(),
                body: body.clone(),
                env: env.clone(),
            }))),
            Expr::Await(inner) => {
                let val = eval_expr(shared, env, inner).await?;
                shared.mark_yield();
                match val {
                    JsVal::Promise(p) => {
                        let res = p.resolve().await;
                        shared.mark_yield();
                        res
                    }
                    other => Ok(other),
                }
            }
            Expr::Unary { op, expr } => {
                let v = eval_expr(shared, env, expr).await?;
                Ok(match op {
                    UnaryOp::Not => JsVal::Bool(!v.truthy()),
                    UnaryOp::Neg => JsVal::Number(-v.to_number()),
                    UnaryOp::Pos => JsVal::Number(v.to_number()),
                    UnaryOp::Typeof => JsVal::String(v.js_typeof().to_owned()),
                })
            }
            Expr::Update {
                target,
                increment,
                prefix,
            } => {
                let lv = resolve_lvalue(shared, env, target).await?;
                let cur = read_lvalue(&lv, env)?.to_number();
                let next = if *increment { cur + 1.0 } else { cur - 1.0 };
                write_lvalue(&lv, env, JsVal::Number(next))?;
                Ok(JsVal::Number(if *prefix { next } else { cur }))
            }
            Expr::Binary { op, left, right } => match op {
                BinOp::And => {
                    let l = eval_expr(shared, env, left).await?;
                    if !l.truthy() {
                        Ok(l)
                    } else {
                        eval_expr(shared, env, right).await
                    }
                }
                BinOp::Or => {
                    let l = eval_expr(shared, env, left).await?;
                    if l.truthy() {
                        Ok(l)
                    } else {
                        eval_expr(shared, env, right).await
                    }
                }
                BinOp::Nullish => {
                    let l = eval_expr(shared, env, left).await?;
                    if !l.is_nullish() {
                        Ok(l)
                    } else {
                        eval_expr(shared, env, right).await
                    }
                }
                other => {
                    let l = eval_expr(shared, env, left).await?;
                    let r = eval_expr(shared, env, right).await?;
                    Ok(match other {
                        BinOp::Add => match (&l, &r) {
                            (JsVal::String(_), _) | (_, JsVal::String(_)) => {
                                JsVal::String(format!("{}{}", l.to_js_string(), r.to_js_string()))
                            }
                            _ => JsVal::Number(l.to_number() + r.to_number()),
                        },
                        BinOp::Sub => JsVal::Number(l.to_number() - r.to_number()),
                        BinOp::Mul => JsVal::Number(l.to_number() * r.to_number()),
                        BinOp::Div => JsVal::Number(l.to_number() / r.to_number()),
                        BinOp::Mod => JsVal::Number(l.to_number() % r.to_number()),
                        BinOp::StrictEq => JsVal::Bool(l.strict_eq(&r)),
                        BinOp::StrictNeq => JsVal::Bool(!l.strict_eq(&r)),
                        BinOp::Eq => JsVal::Bool(l.loose_eq(&r)),
                        BinOp::Neq => JsVal::Bool(!l.loose_eq(&r)),
                        BinOp::Lt => compare_js(&l, &r, |ord| ord < 0),
                        BinOp::Lte => compare_js(&l, &r, |ord| ord <= 0),
                        BinOp::Gt => compare_js(&l, &r, |ord| ord > 0),
                        BinOp::Gte => compare_js(&l, &r, |ord| ord >= 0),
                        BinOp::And | BinOp::Or | BinOp::Nullish => unreachable!(),
                    })
                }
            },
            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if eval_expr(shared, env, cond).await?.truthy() {
                    eval_expr(shared, env, then_expr).await
                } else {
                    eval_expr(shared, env, else_expr).await
                }
            }
            Expr::Assign { op, target, value } => {
                let lv = resolve_lvalue(shared, env, target).await?;
                let rhs = eval_expr(shared, env, value).await?;
                let next = match op {
                    AssignOp::Assign => rhs,
                    AssignOp::AddAssign => {
                        let cur = read_lvalue(&lv, env)?;
                        match (&cur, &rhs) {
                            (JsVal::String(_), _) | (_, JsVal::String(_)) => {
                                JsVal::String(format!("{}{}", cur.to_js_string(), rhs.to_js_string()))
                            }
                            _ => JsVal::Number(cur.to_number() + rhs.to_number()),
                        }
                    }
                    AssignOp::SubAssign => {
                        JsVal::Number(read_lvalue(&lv, env)?.to_number() - rhs.to_number())
                    }
                    AssignOp::MulAssign => {
                        JsVal::Number(read_lvalue(&lv, env)?.to_number() * rhs.to_number())
                    }
                    AssignOp::DivAssign => {
                        JsVal::Number(read_lvalue(&lv, env)?.to_number() / rhs.to_number())
                    }
                };
                write_lvalue(&lv, env, next.clone())?;
                Ok(next)
            }
            Expr::Member {
                object,
                prop,
                optional,
            } => {
                let obj = eval_expr(shared, env, object).await?;
                if obj.is_nullish() {
                    return if *optional {
                        Ok(JsVal::Undefined)
                    } else {
                        Err(ScriptError::runtime(format!(
                            "TypeError: cannot read property '{prop}' of {obj:?}"
                        )))
                    };
                }
                Ok(get_member(shared, &obj, prop))
            }
            Expr::Index {
                object,
                index,
                optional,
            } => {
                let obj = eval_expr(shared, env, object).await?;
                if obj.is_nullish() {
                    return if *optional {
                        Ok(JsVal::Undefined)
                    } else {
                        Err(ScriptError::runtime("TypeError: cannot index null/undefined"))
                    };
                }
                let key = eval_expr(shared, env, index).await?;
                Ok(match obj {
                    JsVal::Array(arr) => {
                        let i = key.to_number();
                        if i.is_finite() && i >= 0.0 && i.fract() == 0.0 {
                            arr.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .get(i as usize)
                                .cloned()
                                .unwrap_or(JsVal::Undefined)
                        } else {
                            JsVal::Undefined
                        }
                    }
                    JsVal::Object(map) => map
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&key.to_js_string())
                        .cloned()
                        .unwrap_or(JsVal::Undefined),
                    JsVal::String(s) => {
                        let i = key.to_number();
                        if i.is_finite() && i >= 0.0 && i.fract() == 0.0 {
                            s.chars()
                                .nth(i as usize)
                                .map(|c| JsVal::String(c.to_string()))
                                .unwrap_or(JsVal::Undefined)
                        } else {
                            JsVal::Undefined
                        }
                    }
                    _ => JsVal::Undefined,
                })
            }
            Expr::New { name, args } => {
                let evaluated = eval_call_args(shared, env, args).await?;
                match name.as_str() {
                    "Set" => {
                        let mut items = Vec::new();
                        if let Some(JsVal::Array(init)) = evaluated.first() {
                            let snap = init.lock().unwrap_or_else(PoisonError::into_inner).clone();
                            for v in snap {
                                if !items.iter().any(|x: &JsVal| x.strict_eq(&v)) {
                                    items.push(v);
                                }
                            }
                        }
                        Ok(JsVal::Set(Arc::new(StdMutex::new(items))))
                    }
                    "Map" => {
                        let mut entries = Vec::new();
                        if let Some(JsVal::Array(init)) = evaluated.first() {
                            let snap = init.lock().unwrap_or_else(PoisonError::into_inner).clone();
                            for pair in snap {
                                if let JsVal::Array(kv) = pair {
                                    let kv_snap = kv.lock().unwrap_or_else(PoisonError::into_inner).clone();
                                    if kv_snap.len() >= 2 {
                                        entries.push((kv_snap[0].clone(), kv_snap[1].clone()));
                                    }
                                }
                            }
                        }
                        Ok(JsVal::Map(Arc::new(StdMutex::new(entries))))
                    }
                    "Error" => {
                        let msg = evaluated
                            .first()
                            .map(JsVal::to_js_string)
                            .unwrap_or_default();
                        Ok(ScriptError::runtime(msg).to_js_error())
                    }
                    other => Err(ScriptError::runtime(format!(
                        "constructor '{other}' is unavailable in workflow sandbox"
                    ))),
                }
            }
            Expr::Call {
                callee,
                args,
                optional,
            } => {
                // Method calls need the receiver object.
                if let Expr::Member {
                    object,
                    prop,
                    optional: mem_opt,
                } = callee.as_ref()
                {
                    let obj = eval_expr(shared, env, object).await?;
                    if obj.is_nullish() {
                        return if *optional || *mem_opt {
                            Ok(JsVal::Undefined)
                        } else {
                            Err(ScriptError::runtime(format!(
                                "TypeError: cannot call method '{prop}' on {obj:?}"
                            )))
                        };
                    }
                    let evaluated = eval_call_args(shared, env, args).await?;
                    return call_method(shared, obj, prop, evaluated).await;
                }
                let func = eval_expr(shared, env, callee).await?;
                if func.is_nullish() && *optional {
                    return Ok(JsVal::Undefined);
                }
                let evaluated = eval_call_args(shared, env, args).await?;
                invoke_val(shared, func, evaluated).await
            }
        }
    })
}

fn compare_js(l: &JsVal, r: &JsVal, pred: fn(i32) -> bool) -> JsVal {
    let ord = match (l, r) {
        (JsVal::String(a), JsVal::String(b)) => Some(a.cmp(b) as i32),
        _ => {
            let (a, b) = (l.to_number(), r.to_number());
            a.partial_cmp(&b).map(|o| o as i32)
        }
    };
    JsVal::Bool(ord.is_some_and(pred))
}

const MAX_ARRAY_ASSIGN_INDEX: usize = 65_536;

enum LValue {
    Var(String),
    ObjectProp {
        obj: Arc<StdMutex<BTreeMap<String, JsVal>>>,
        key: String,
    },
    ArrayIndex {
        arr: Arc<StdMutex<Vec<JsVal>>>,
        index: usize,
    },
}

fn parse_array_index(key: &JsVal) -> Result<usize, ScriptError> {
    let i = key.to_number();
    if !i.is_finite() || i < 0.0 || i.fract() != 0.0 {
        return Err(ScriptError::runtime(
            "array assignment requires a non-negative integer index",
        ));
    }
    let idx = i as usize;
    if idx >= MAX_ARRAY_ASSIGN_INDEX {
        return Err(ScriptError::runtime(format!(
            "array assignment index {idx} exceeds workflow limit ({MAX_ARRAY_ASSIGN_INDEX})"
        )));
    }
    Ok(idx)
}

fn resolve_lvalue<'a>(
    shared: &'a SharedRunState,
    env: &'a Env,
    target: &'a Expr,
) -> EvalFuture<'a, Result<LValue, ScriptError>> {
    Box::pin(async move {
        match target {
            Expr::Ident(name) => Ok(LValue::Var(name.clone())),
            Expr::Member {
                object,
                prop,
                optional: false,
            } => {
                let obj = eval_expr(shared, env, object).await?;
                match obj {
                    JsVal::Object(map) => Ok(LValue::ObjectProp {
                        obj: map,
                        key: prop.clone(),
                    }),
                    other if other.is_nullish() => Err(ScriptError::runtime(format!(
                        "TypeError: cannot set property '{prop}' of {other:?}"
                    ))),
                    other => Err(ScriptError::runtime(format!(
                        "TypeError: cannot set property '{prop}' on {other:?}"
                    ))),
                }
            }
            Expr::Member { optional: true, .. } | Expr::Index { optional: true, .. } => {
                Err(ScriptError::runtime(
                    "SyntaxError: invalid assignment left-hand side (optional chain)",
                ))
            }
            Expr::Index {
                object,
                index,
                optional: false,
            } => {
                let obj = eval_expr(shared, env, object).await?;
                if obj.is_nullish() {
                    return Err(ScriptError::runtime(
                        "TypeError: cannot set index on null/undefined",
                    ));
                }
                let key = eval_expr(shared, env, index).await?;
                match obj {
                    JsVal::Object(map) => Ok(LValue::ObjectProp {
                        obj: map,
                        key: key.to_js_string(),
                    }),
                    JsVal::Array(arr) => Ok(LValue::ArrayIndex {
                        arr,
                        index: parse_array_index(&key)?,
                    }),
                    other => Err(ScriptError::runtime(format!(
                        "TypeError: cannot set index on {other:?}"
                    ))),
                }
            }
            _ => Err(ScriptError::runtime(
                "invalid assignment target in workflow script",
            )),
        }
    })
}

fn read_lvalue(lv: &LValue, env: &Env) -> Result<JsVal, ScriptError> {
    Ok(match lv {
        LValue::Var(name) => env.get(name).ok_or_else(|| {
            ScriptError::runtime(format!("ReferenceError: '{name}' is not defined"))
        })?,
        LValue::ObjectProp { obj, key } => obj
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
            .unwrap_or(JsVal::Undefined),
        LValue::ArrayIndex { arr, index } => arr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(*index)
            .cloned()
            .unwrap_or(JsVal::Undefined),
    })
}

fn write_lvalue(lv: &LValue, env: &Env, val: JsVal) -> Result<(), ScriptError> {
    match lv {
        LValue::Var(name) => env.set(name, val),
        LValue::ObjectProp { obj, key } => {
            obj.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key.clone(), val);
            Ok(())
        }
        LValue::ArrayIndex { arr, index } => {
            let mut guard = arr.lock().unwrap_or_else(PoisonError::into_inner);
            if *index >= guard.len() {
                guard.resize(*index + 1, JsVal::Undefined);
            }
            guard[*index] = val;
            Ok(())
        }
    }
}

fn get_member(shared: &SharedRunState, obj: &JsVal, prop: &str) -> JsVal {
    match obj {
        JsVal::Object(map) => map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(prop)
            .cloned()
            .unwrap_or(JsVal::Undefined),
        JsVal::Array(arr) if prop == "length" => {
            JsVal::Number(arr.lock().unwrap_or_else(PoisonError::into_inner).len() as f64)
        }
        JsVal::String(s) if prop == "length" => JsVal::Number(s.chars().count() as f64),
        JsVal::Set(s) if prop == "size" => {
            JsVal::Number(s.lock().unwrap_or_else(PoisonError::into_inner).len() as f64)
        }
        JsVal::Map(m) if prop == "size" => {
            JsVal::Number(m.lock().unwrap_or_else(PoisonError::into_inner).len() as f64)
        }
        JsVal::Budget => match prop {
            "total" => shared
                .budget
                .display_total()
                .map_or(JsVal::Null, |n| JsVal::Number(n as f64)),
            "spent" => JsVal::Native(NativeFn::BudgetSpent),
            "remaining" => JsVal::Native(NativeFn::BudgetRemaining),
            _ => JsVal::Undefined,
        },
        _ => JsVal::Undefined,
    }
}

fn invoke_val<'a>(
    shared: &'a SharedRunState,
    callee: JsVal,
    args: Vec<JsVal>,
) -> EvalFuture<'a, Result<JsVal, ScriptError>> {
    Box::pin(async move {
        match callee {
            JsVal::Closure(cl) => {
                let call_env = cl.env.child();
                for (i, param) in cl.params.iter().enumerate() {
                    let arg_val = match args.get(i) {
                        Some(v) if !matches!(v, JsVal::Undefined) => v.clone(),
                        _ => match &param.default {
                            Some(def) => eval_expr(shared, &call_env, def).await?,
                            None => JsVal::Undefined,
                        },
                    };
                    bind_pattern(&call_env, &param.pattern, arg_val, false);
                }
                match &cl.body {
                    ArrowBody::Expr(e) => eval_expr(shared, &call_env, e).await,
                    ArrowBody::Block(stmts) => match eval_block(shared, &call_env, stmts).await? {
                        Flow::Return(v) => Ok(v),
                        _ => Ok(JsVal::Undefined),
                    },
                }
            }
            JsVal::Native(native) => call_native(shared, native, args).await,
            other => Err(ScriptError::runtime(format!(
                "TypeError: value is not callable: {other:?}"
            ))),
        }
    })
}

fn call_method<'a>(
    shared: &'a SharedRunState,
    obj: JsVal,
    method: &'a str,
    args: Vec<JsVal>,
) -> EvalFuture<'a, Result<JsVal, ScriptError>> {
    Box::pin(async move {
        match obj {
            JsVal::Object(map) => {
                let member = map
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(method)
                    .cloned()
                    .unwrap_or(JsVal::Undefined);
                invoke_val(shared, member, args).await
            }
            JsVal::Budget => match method {
                "spent" => Ok(JsVal::Number(shared.budget.spent_for_budget() as f64)),
                "remaining" => Ok(JsVal::Number(
                    shared
                        .budget
                        .remaining()
                        .map_or(f64::INFINITY, |n| n as f64),
                )),
                _ => Err(ScriptError::runtime(format!("budget.{method} is not a function"))),
            },
            JsVal::Promise(p) => match method {
                "then" => {
                    let on_ok = args.first().cloned().unwrap_or(JsVal::Undefined);
                    let on_err = args.get(1).cloned().unwrap_or(JsVal::Undefined);
                    let shared_clone = shared.clone();
                    Ok(JsVal::Promise(PromiseHandle::spawn(Box::pin(async move {
                        match p.resolve().await {
                            Ok(val) => {
                                if matches!(on_ok, JsVal::Closure(_) | JsVal::Native(_)) {
                                    let next = invoke_val(&shared_clone, on_ok, vec![val]).await?;
                                    match next {
                                        JsVal::Promise(inner) => inner.resolve().await,
                                        other => Ok(other),
                                    }
                                } else {
                                    Ok(val)
                                }
                            }
                            Err(err) => {
                                if err.kind != "WorkflowCancelledError"
                                    && matches!(on_err, JsVal::Closure(_) | JsVal::Native(_))
                                {
                                    let next = invoke_val(
                                        &shared_clone,
                                        on_err,
                                        vec![err.to_js_error()],
                                    )
                                    .await?;
                                    match next {
                                        JsVal::Promise(inner) => inner.resolve().await,
                                        other => Ok(other),
                                    }
                                } else {
                                    Err(err)
                                }
                            }
                        }
                    }))))
                }
                "catch" => {
                    let on_err = args.first().cloned().unwrap_or(JsVal::Undefined);
                    let shared_clone = shared.clone();
                    Ok(JsVal::Promise(PromiseHandle::spawn(Box::pin(async move {
                        match p.resolve().await {
                            Ok(val) => Ok(val),
                            Err(err) => {
                                if err.kind != "WorkflowCancelledError"
                                    && matches!(on_err, JsVal::Closure(_) | JsVal::Native(_))
                                {
                                    let next = invoke_val(
                                        &shared_clone,
                                        on_err,
                                        vec![err.to_js_error()],
                                    )
                                    .await?;
                                    match next {
                                        JsVal::Promise(inner) => inner.resolve().await,
                                        other => Ok(other),
                                    }
                                } else {
                                    Err(err)
                                }
                            }
                        }
                    }))))
                }
                _ => Err(ScriptError::runtime(format!("Promise.{method} is not supported"))),
            },
            JsVal::String(s) => Ok(call_string_method(&s, method, &args)?),
            JsVal::Array(arr) => call_array_method(shared, arr, method, args).await,
            JsVal::Set(set) => Ok(call_set_method(set, method, &args)?),
            JsVal::Map(map) => Ok(call_map_method(map, method, &args)?),
            other => Err(ScriptError::runtime(format!(
                "TypeError: cannot call method '{method}' on {other:?}"
            ))),
        }
    })
}

fn call_string_method(s: &str, method: &str, args: &[JsVal]) -> Result<JsVal, ScriptError> {
    let first_str = || args.first().map(JsVal::to_js_string).unwrap_or_default();
    Ok(match method {
        "trim" => JsVal::String(s.trim().to_owned()),
        "toLowerCase" => JsVal::String(s.to_lowercase()),
        "toUpperCase" => JsVal::String(s.to_uppercase()),
        "includes" => JsVal::Bool(s.contains(&first_str())),
        "startsWith" => JsVal::Bool(s.starts_with(&first_str())),
        "endsWith" => JsVal::Bool(s.ends_with(&first_str())),
        "indexOf" => {
            let needle = first_str();
            let pos = s.find(&needle).map_or(-1.0, |byte_idx| s[..byte_idx].chars().count() as f64);
            JsVal::Number(pos)
        }
        "split" => {
            let sep = first_str();
            let parts = if sep.is_empty() {
                s.chars().map(|c| JsVal::String(c.to_string())).collect()
            } else {
                s.split(&sep).map(|p| JsVal::String(p.to_owned())).collect()
            };
            JsVal::Array(Arc::new(StdMutex::new(parts)))
        }
        "replace" => {
            let from = first_str();
            let to = args.get(1).map(JsVal::to_js_string).unwrap_or_default();
            JsVal::String(s.replacen(&from, &to, 1))
        }
        "replaceAll" => {
            let from = first_str();
            let to = args.get(1).map(JsVal::to_js_string).unwrap_or_default();
            JsVal::String(s.replace(&from, &to))
        }
        "slice" => {
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as isize;
            let norm = |idx: f64, default: isize| -> usize {
                if !idx.is_finite() {
                    return default.max(0) as usize;
                }
                let raw = idx as isize;
                let v = if raw < 0 { len + raw } else { raw };
                v.clamp(0, len) as usize
            };
            let start = args.first().map_or(0, |v| norm(v.to_number(), 0));
            let end = args.get(1).map_or(chars.len(), |v| norm(v.to_number(), len));
            if start >= end {
                JsVal::String(String::new())
            } else {
                JsVal::String(chars[start..end].iter().collect())
            }
        }
        _ => {
            return Err(ScriptError::runtime(format!(
                "string method '{method}' is not available in workflow sandbox"
            )));
        }
    })
}

fn call_array_method<'a>(
    shared: &'a SharedRunState,
    arr_arc: Arc<StdMutex<Vec<JsVal>>>,
    method: &'a str,
    args: Vec<JsVal>,
) -> EvalFuture<'a, Result<JsVal, ScriptError>> {
    Box::pin(async move {
        if method == "push" {
            let mut guard = arr_arc.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend(args);
            return Ok(JsVal::Number(guard.len() as f64));
        }
        let arr = arr_arc
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match method {
            "map" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                let mut out = Vec::with_capacity(arr.len());
                for (i, item) in arr.into_iter().enumerate() {
                    out.push(invoke_val(shared, cb.clone(), vec![item, JsVal::Number(i as f64)]).await?);
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(out))))
            }
            "filter" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                let mut out = Vec::new();
                for (i, item) in arr.into_iter().enumerate() {
                    if invoke_val(shared, cb.clone(), vec![item.clone(), JsVal::Number(i as f64)])
                        .await?
                        .truthy()
                    {
                        out.push(item);
                    }
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(out))))
            }
            "find" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                for (i, item) in arr.into_iter().enumerate() {
                    if invoke_val(shared, cb.clone(), vec![item.clone(), JsVal::Number(i as f64)])
                        .await?
                        .truthy()
                    {
                        return Ok(item);
                    }
                }
                Ok(JsVal::Undefined)
            }
            "some" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                for (i, item) in arr.into_iter().enumerate() {
                    if invoke_val(shared, cb.clone(), vec![item, JsVal::Number(i as f64)])
                        .await?
                        .truthy()
                    {
                        return Ok(JsVal::Bool(true));
                    }
                }
                Ok(JsVal::Bool(false))
            }
            "every" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                for (i, item) in arr.into_iter().enumerate() {
                    if !invoke_val(shared, cb.clone(), vec![item, JsVal::Number(i as f64)])
                        .await?
                        .truthy()
                    {
                        return Ok(JsVal::Bool(false));
                    }
                }
                Ok(JsVal::Bool(true))
            }
            "reduce" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                let mut iter = arr.into_iter().enumerate();
                let mut acc = if let Some(init) = args.get(1) {
                    init.clone()
                } else {
                    iter.next().map(|(_, v)| v).unwrap_or(JsVal::Undefined)
                };
                for (i, item) in iter {
                    acc = invoke_val(shared, cb.clone(), vec![acc, item, JsVal::Number(i as f64)])
                        .await?;
                }
                Ok(acc)
            }
            "flatMap" => {
                let cb = args.first().cloned().unwrap_or(JsVal::Undefined);
                let mut out = Vec::new();
                for (i, item) in arr.into_iter().enumerate() {
                    match invoke_val(shared, cb.clone(), vec![item, JsVal::Number(i as f64)]).await? {
                        JsVal::Array(sub) => {
                            out.extend(sub.lock().unwrap_or_else(PoisonError::into_inner).clone())
                        }
                        other => out.push(other),
                    }
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(out))))
            }
            "flat" => {
                let mut out = Vec::new();
                for item in arr {
                    match item {
                        JsVal::Array(sub) => {
                            out.extend(sub.lock().unwrap_or_else(PoisonError::into_inner).clone())
                        }
                        other => out.push(other),
                    }
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(out))))
            }
            "join" => {
                let sep = args
                    .first()
                    .map(JsVal::to_js_string)
                    .unwrap_or_else(|| ",".to_owned());
                Ok(JsVal::String(
                    arr.iter()
                        .map(|v| {
                            if v.is_nullish() {
                                String::new()
                            } else {
                                v.to_js_string()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(&sep),
                ))
            }
            "includes" => {
                let target = args.first().cloned().unwrap_or(JsVal::Undefined);
                Ok(JsVal::Bool(arr.iter().any(|x| x.strict_eq(&target))))
            }
            "indexOf" => {
                let target = args.first().cloned().unwrap_or(JsVal::Undefined);
                Ok(JsVal::Number(
                    arr.iter()
                        .position(|x| x.strict_eq(&target))
                        .map_or(-1.0, |i| i as f64),
                ))
            }
            "concat" => {
                let mut out = arr;
                for arg in args {
                    match arg {
                        JsVal::Array(sub) => {
                            out.extend(sub.lock().unwrap_or_else(PoisonError::into_inner).clone())
                        }
                        other => out.push(other),
                    }
                }
                Ok(JsVal::Array(Arc::new(StdMutex::new(out))))
            }
            "slice" => {
                let len = arr.len() as isize;
                let norm = |idx: f64, default: isize| -> usize {
                    if !idx.is_finite() {
                        return default.max(0) as usize;
                    }
                    let raw = idx as isize;
                    (if raw < 0 { len + raw } else { raw }).clamp(0, len) as usize
                };
                let start = args.first().map_or(0, |v| norm(v.to_number(), 0));
                let end = args.get(1).map_or(arr.len(), |v| norm(v.to_number(), len));
                if start >= end {
                    Ok(JsVal::Array(Arc::new(StdMutex::new(Vec::new()))))
                } else {
                    Ok(JsVal::Array(Arc::new(StdMutex::new(
                        arr[start..end].to_vec(),
                    ))))
                }
            }
            _ => Err(ScriptError::runtime(format!(
                "array method '{method}' is not available in workflow sandbox"
            ))),
        }
    })
}

fn call_set_method(
    set: Arc<StdMutex<Vec<JsVal>>>,
    method: &str,
    args: &[JsVal],
) -> Result<JsVal, ScriptError> {
    let v = args.first().cloned().unwrap_or(JsVal::Undefined);
    let mut guard = set.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(match method {
        "has" => JsVal::Bool(guard.iter().any(|x| x.strict_eq(&v))),
        "add" => {
            if !guard.iter().any(|x| x.strict_eq(&v)) {
                guard.push(v);
            }
            drop(guard);
            JsVal::Set(set)
        }
        "delete" => {
            if let Some(pos) = guard.iter().position(|x| x.strict_eq(&v)) {
                guard.remove(pos);
                JsVal::Bool(true)
            } else {
                JsVal::Bool(false)
            }
        }
        _ => return Err(ScriptError::runtime(format!("Set.{method} is not supported"))),
    })
}

fn call_map_method(
    map: Arc<StdMutex<Vec<(JsVal, JsVal)>>>,
    method: &str,
    args: &[JsVal],
) -> Result<JsVal, ScriptError> {
    let k = args.first().cloned().unwrap_or(JsVal::Undefined);
    let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(match method {
        "has" => JsVal::Bool(guard.iter().any(|(ek, _)| ek.strict_eq(&k))),
        "get" => guard
            .iter()
            .find(|(ek, _)| ek.strict_eq(&k))
            .map(|(_, ev)| ev.clone())
            .unwrap_or(JsVal::Undefined),
        "set" => {
            let v = args.get(1).cloned().unwrap_or(JsVal::Undefined);
            if let Some((_, ev)) = guard.iter_mut().find(|(ek, _)| ek.strict_eq(&k)) {
                *ev = v;
            } else {
                guard.push((k, v));
            }
            drop(guard);
            JsVal::Map(map)
        }
        _ => return Err(ScriptError::runtime(format!("Map.{method} is not supported"))),
    })
}

async fn call_native(
    shared: &SharedRunState,
    native: NativeFn,
    args: Vec<JsVal>,
) -> Result<JsVal, ScriptError> {
    match native {
        NativeFn::Boolean => Ok(JsVal::Bool(args.first().is_some_and(JsVal::truthy))),
        NativeFn::StringFn => Ok(JsVal::String(
            args.first().map(JsVal::to_js_string).unwrap_or_default(),
        )),
        NativeFn::NumberFn => Ok(JsVal::Number(
            args.first().map_or(0.0, JsVal::to_number),
        )),
        NativeFn::JsonStringify => {
            let val = args.first().map(JsVal::to_json).unwrap_or(Value::Null);
            Ok(JsVal::String(
                serde_json::to_string(&val).unwrap_or_else(|_| "null".to_owned()),
            ))
        }
        NativeFn::JsonParse => {
            let s = args.first().map(JsVal::to_js_string).unwrap_or_default();
            let v: Value = serde_json::from_str(&s)
                .map_err(|e| ScriptError::runtime(format!("JSON.parse error: {e}")))?;
            Ok(JsVal::from_json(v))
        }
        NativeFn::MathFloor => Ok(JsVal::Number(
            args.first().map_or(f64::NAN, |v| v.to_number().floor()),
        )),
        NativeFn::MathCeil => Ok(JsVal::Number(
            args.first().map_or(f64::NAN, |v| v.to_number().ceil()),
        )),
        NativeFn::MathRound => Ok(JsVal::Number(
            args.first().map_or(f64::NAN, |v| v.to_number().round()),
        )),
        NativeFn::MathAbs => Ok(JsVal::Number(
            args.first().map_or(f64::NAN, |v| v.to_number().abs()),
        )),
        NativeFn::MathMin => Ok(JsVal::Number(
            args.iter()
                .map(JsVal::to_number)
                .fold(f64::INFINITY, f64::min),
        )),
        NativeFn::MathMax => Ok(JsVal::Number(
            args.iter()
                .map(JsVal::to_number)
                .fold(f64::NEG_INFINITY, f64::max),
        )),
        NativeFn::ArrayIsArray => Ok(JsVal::Bool(matches!(args.first(), Some(JsVal::Array(_))))),
        NativeFn::ObjectKeys => Ok(JsVal::Array(Arc::new(StdMutex::new(match args.first() {
            Some(JsVal::Object(m)) => m
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keys()
                .cloned()
                .map(JsVal::String)
                .collect(),
            _ => Vec::new(),
        })))),
        NativeFn::ObjectValues => Ok(JsVal::Array(Arc::new(StdMutex::new(match args.first() {
            Some(JsVal::Object(m)) => m
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect(),
            _ => Vec::new(),
        })))),
        NativeFn::ObjectEntries => Ok(JsVal::Array(Arc::new(StdMutex::new(match args.first() {
            Some(JsVal::Object(m)) => m
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|(k, v)| {
                    JsVal::Array(Arc::new(StdMutex::new(vec![
                        JsVal::String(k.clone()),
                        v.clone(),
                    ])))
                })
                .collect(),
            _ => Vec::new(),
        })))),
        NativeFn::BudgetSpent => Ok(JsVal::Number(shared.budget.spent_for_budget() as f64)),
        NativeFn::BudgetRemaining => Ok(JsVal::Number(
            shared
                .budget
                .remaining()
                .map_or(f64::INFINITY, |n| n as f64),
        )),
        NativeFn::Phase => {
            let title = args
                .first()
                .map(JsVal::to_js_string)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !title.is_empty() {
                shared.emit_phase(title);
            }
            Ok(JsVal::Undefined)
        }
        NativeFn::Log => {
            let msg = args
                .iter()
                .map(JsVal::to_js_string)
                .collect::<Vec<_>>()
                .join(" ");
            shared.append_log(msg);
            Ok(JsVal::Undefined)
        }
        NativeFn::Agent => spawn_agent_promise(shared.clone(), args),
        NativeFn::Pipeline => run_pipeline(shared, args).await,
        NativeFn::Parallel => run_parallel(shared, args).await,
        NativeFn::Workflow => run_nested_workflow(shared, args).await,
        NativeFn::Store => {
            let kv_key = args.first().map(JsVal::to_js_string).unwrap_or_default();
            let val = args.get(1).map(JsVal::to_json).unwrap_or(Value::Null);
            let call_key = shared.scope_path.next_kv_key();
            let val_hash = openo1_tools::sha256_hex(
                &serde_json::to_vec(&val).unwrap_or_default(),
            );
            let prior = shared.journal.prior_kv_write(&call_key);
            if let Some(ref p) = prior
                && p.kv_key == kv_key
                && p.deleted == val.is_null()
                && p.value_hash == val_hash
            {
                let live = super::exec_ext::kv_store_get_versioned(&shared.workflow_dir, &kv_key)
                    .map_err(ScriptError::runtime)?;
                if live.rev == p.new_rev {
                    shared
                        .kv_deps
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(
                            live.kv_key.clone(),
                            super::journal::KvReadDep::from_snapshot(&live),
                        );
                    return Ok(JsVal::Bool(true));
                }
            }
            let expected_rev = prior
                .as_ref()
                .filter(|p| p.kv_key == kv_key)
                .map(|p| p.new_rev);
            match super::exec_ext::kv_store_put_checked(
                &shared.workflow_dir,
                &kv_key,
                val,
                expected_rev,
            )
            .map_err(ScriptError::runtime)?
            {
                super::exec_ext::KvWriteOutcome::Written {
                    new_rev,
                    deleted,
                    value_hash,
                    tombstone_floor_rev,
                } => {
                    shared
                        .journal
                        .append_kv_write(&call_key, &kv_key, expected_rev, new_rev, deleted, &value_hash)
                        .map_err(ScriptError::runtime)?;
                    shared
                        .kv_deps
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(
                            kv_key.trim().to_owned(),
                            super::journal::KvReadDep {
                                kv_key: kv_key.trim().to_owned(),
                                existed: !deleted,
                                rev: new_rev,
                                value_hash,
                                tombstone_floor_rev,
                            },
                        );
                    Ok(JsVal::Bool(true))
                }
                super::exec_ext::KvWriteOutcome::StaleConflict {
                    current_rev, ..
                } => Err(ScriptError::runtime(format!(
                    "KV write conflict at {call_key} for key '{kv_key}': live rev {current_rev} is newer than prior rev {}",
                    expected_rev.unwrap_or(0)
                ))),
            }
        }
        NativeFn::Load => {
            let kv_key = args.first().map(JsVal::to_js_string).unwrap_or_default();
            let call_key = shared.scope_path.next_kv_key();
            let snap = super::exec_ext::kv_store_get_versioned(&shared.workflow_dir, &kv_key)
                .map_err(ScriptError::runtime)?;
            shared.journal.append_kv_read(&call_key, &snap);
            shared
                .kv_deps
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    snap.kv_key.clone(),
                    super::journal::KvReadDep::from_snapshot(&snap),
                );
            Ok(snap.value.map_or(JsVal::Null, JsVal::from_json))
        }
        NativeFn::WaitCell => {
            let cell_id = args.first().map(JsVal::to_js_string).unwrap_or_default();
            let timeout_ms = args
                .get(1)
                .map(JsVal::to_number)
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n as u64);
            let Some(ref mgr) = shared.host.cell_manager else {
                return Err(ScriptError::runtime(
                    "wait() is unavailable because no WorkflowCellManager is attached",
                ));
            };
            let outcome = mgr
                .wait_json(&cell_id, timeout_ms)
                .await
                .map_err(ScriptError::runtime)?;
            Ok(JsVal::from_json(outcome))
        }
        NativeFn::HostTool(name) => call_host_tool(shared, &name, args).await,
    }
}

async fn call_host_tool(
    shared: &SharedRunState,
    tool_name: &str,
    args: Vec<JsVal>,
) -> Result<JsVal, ScriptError> {
    if shared.cancel.is_cancelled() {
        return Err(ScriptError::cancelled("workflow cancelled before host tool call"));
    }
    let arg_val = args
        .first()
        .map(JsVal::to_json)
        .unwrap_or_else(|| serde_json::json!({}));
    let call_key = shared.scope_path.next_key();
    let input_fingerprint = openo1_tools::sha256_hex(
        serde_json::json!({
            "tool": tool_name,
            "args": arg_val,
        })
        .to_string()
        .as_bytes(),
    );
    let logical_op_id = super::journal::compute_logical_op_id(
        &shared.workflow_lineage_id,
        &call_key,
        &input_fingerprint,
    );
    let idempotency_key = super::journal::idempotency_key_for_op(&logical_op_id);

    let payload = if tool_name == "apply_patch"
        && let Some(raw) = arg_val.as_str()
    {
        openo1_tools::ToolPayload::Custom {
            input: raw.to_owned(),
        }
    } else if tool_name == "apply_patch"
        && let Some(raw) = arg_val.get("patch").and_then(Value::as_str)
    {
        openo1_tools::ToolPayload::Custom {
            input: raw.to_owned(),
        }
    } else {
        openo1_tools::ToolPayload::Function {
            arguments: serde_json::to_string(&arg_val).unwrap_or_else(|_| "{}".to_owned()),
        }
    };

    let policy = effective_capability_policy(&shared.host);
    let mut ctx = openo1_tools::ToolContext::new(
        shared.host.workspace_root.clone(),
        shared.host.workspace_root.clone(),
    );
    ctx.role_tag = "workflow_tool".to_owned();
    ctx.scope_id = shared.host.run_id.clone();
    ctx.work_id = Some(shared.host.run_id.clone());
    ctx.work_project = shared.host.work_project;
    ctx.capability_policy = policy.clone();
    ctx.sandbox_policy = policy.to_sandbox_policy();
    ctx.approval_policy = policy.to_approval_policy();
    ctx.approvals = Arc::clone(&shared.host.approvals);
    ctx.approval_requester =
        Arc::clone(&shared.host.approval_broker) as Arc<dyn openo1_tools::ApprovalRequester>;
    ctx.event_emitter = openo1_core::ChannelEventEmitter::new(
        shared.host.run_id.clone(),
        shared.host.event_tx.clone(),
    );
    ctx.workspace_locks = Arc::new(openo1_tools::WorkspaceLockManager::from_coordinator(
        Arc::clone(shared.host.capabilities.coordinator()),
    ));
    ctx.daemon_loopback_port = shared.host.daemon_loopback_port;
    ctx.binary_artifact_writer = shared.host.binary_artifact_writer.clone();
    ctx.skill_registry = shared.host.skill_registry.clone();
    ctx.valid_receipt_ids = shared.host.valid_receipt_ids.clone();
    ctx.milestone_observer = shared.host.milestone_observer.clone();
    ctx.idempotency_key = Some(idempotency_key.clone());
    ctx.cancel_token = shared.cancel.clone();

    let call = openo1_tools::ToolCall {
        call_id: format!("wftool_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
        name: tool_name.to_owned(),
        payload,
    };
    let ctx_arc = Arc::new(ctx);
    let replay_class = shared.host_tools.replay_class(&call, Arc::clone(&ctx_arc));

    // Verify-before-retry against durable lineage state.
    let mut attempt: u32 = 1;
    if let Some(prior) = shared.journal.prior_op_state(&logical_op_id) {
        attempt = prior.last_attempt.saturating_add(1);
        if prior.resolved == Some(super::journal::AmbiguousResolution::Abort) {
            let reason = prior.error.unwrap_or_else(|| {
                format!("side-effecting tool '{tool_name}' ({call_key}) was aborted by user")
            });
            return Err(ScriptError::runtime(reason));
        }
        match prior.status {
            super::journal::OpStatus::CompletedSynced => {
                shared.append_log(format!("[op cache hit] {tool_name} ({call_key})"));
                let cached = prior.result.unwrap_or_else(|| {
                    serde_json::json!({
                        "success": true,
                        "content": "operation confirmed completed by user adjudication",
                        "metadata": { "resolved": "confirm_completed" },
                    })
                });
                return Ok(JsVal::from_json(cached));
            }
            super::journal::OpStatus::AmbiguousPaused => {
                let rec = super::journal::AmbiguousOpRecord {
                    logical_op_id: logical_op_id.clone(),
                    attempt_id: prior.attempt_id,
                    idempotency_key,
                    call_key,
                    tool_name: tool_name.to_owned(),
                    reason: prior.error.unwrap_or_else(|| {
                        "prior attempt paused in AmbiguousPaused; awaiting user resolution"
                            .to_owned()
                    }),
                };
                shared.record_ambiguous_op(rec.clone());
                return Err(ScriptError::ambiguous(rec.reason));
            }
            super::journal::OpStatus::IntentPersisted
                if replay_class == openo1_tools::ReplayClass::SideEffecting =>
            {
                let reason = format!(
                    "side-effecting tool '{tool_name}' ({call_key}) crashed after IntentPersisted; refusing automatic retry"
                );
                let _ = shared.journal.append_op_outcome(
                    &logical_op_id,
                    &prior.attempt_id,
                    prior.last_attempt,
                    super::journal::OpStatus::AmbiguousPaused,
                    &call_key,
                    tool_name,
                    &input_fingerprint,
                    None,
                    Some(reason.clone()),
                );
                shared.record_ambiguous_op(super::journal::AmbiguousOpRecord {
                    logical_op_id,
                    attempt_id: prior.attempt_id,
                    idempotency_key,
                    call_key,
                    tool_name: tool_name.to_owned(),
                    reason: reason.clone(),
                });
                return Err(ScriptError::ambiguous(reason));
            }
            super::journal::OpStatus::ConfirmedFailedNoEffect
            | super::journal::OpStatus::Pending
            | super::journal::OpStatus::IntentPersisted => {}
        }
    }

    if shared.budget.is_exceeded() {
        shared.dropped_for_budget.fetch_add(1, Ordering::Relaxed);
        return Err(ScriptError::budget(format!(
            "Workflow token budget exceeded ({}). Refusing host tool '{tool_name}'.",
            shared.budget.exceeded_label(),
        )));
    }

    let attempt_id =
        super::journal::compute_attempt_id(&shared.workflow_run_id, &logical_op_id, attempt);
    // Fail-closed: persist and sync OpIntent before dispatching side-effecting ops.
    if replay_class == openo1_tools::ReplayClass::SideEffecting {
        shared
            .journal
            .append_op_intent(
                &logical_op_id,
                &attempt_id,
                attempt,
                &idempotency_key,
                &call_key,
                tool_name,
                &input_fingerprint,
                replay_class,
            )
            .map_err(|e| ScriptError::runtime(format!("failed persisting op intent: {e}")))?;
    }

    let result = shared.host_tools.dispatch(call.clone(), ctx_arc).await;
    if let Some(ref valid_ids) = shared.host.valid_receipt_ids
        && let Ok(mut set) = valid_ids.write()
    {
        set.insert(call.call_id);
        if let Some(art_ref) = result
            .metadata
            .get("raw_artifact_ref")
            .and_then(Value::as_str)
        {
            set.insert(art_ref.to_owned());
        }
    }
    shared.budget.record(openo1_protocol::TokenUsage::default(), 1);
    if let Some(ref sink) = shared.host.usage_sink {
        sink(openo1_protocol::TokenUsage::default(), 1);
    }

    let out_json = serde_json::json!({
        "success": result.success,
        "content": result.content,
        "metadata": result.metadata,
    });
    if replay_class == openo1_tools::ReplayClass::SideEffecting {
        let tool_ambiguous = result
            .metadata
            .get("ambiguous")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let confirmed_no_effect = result
            .metadata
            .get("no_effect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let outcome_status = if tool_ambiguous {
            super::journal::OpStatus::AmbiguousPaused
        } else if result.success {
            super::journal::OpStatus::CompletedSynced
        } else if confirmed_no_effect {
            super::journal::OpStatus::ConfirmedFailedNoEffect
        } else {
            super::journal::OpStatus::AmbiguousPaused
        };
        let sync_res = shared.journal.append_op_outcome(
            &logical_op_id,
            &attempt_id,
            attempt,
            outcome_status,
            &call_key,
            tool_name,
            &input_fingerprint,
            Some(out_json.clone()),
            (!result.success).then(|| result.content.clone()),
        );
        if outcome_status == super::journal::OpStatus::AmbiguousPaused || sync_res.is_err() {
            let reason = match sync_res {
                Err(e) => format!(
                    "side-effecting tool '{tool_name}' ({call_key}) ran, but outcome persistence failed: {e}"
                ),
                Ok(()) if tool_ambiguous => format!(
                    "side-effecting tool '{tool_name}' ({call_key}) returned ambiguous outcome: {}",
                    result.content
                ),
                Ok(()) => format!(
                    "side-effecting tool '{tool_name}' ({call_key}) failed without confirmed no_effect guarantee: {}",
                    result.content
                ),
            };
            shared.record_ambiguous_op(super::journal::AmbiguousOpRecord {
                logical_op_id,
                attempt_id,
                idempotency_key,
                call_key,
                tool_name: tool_name.to_owned(),
                reason: reason.clone(),
            });
            return Err(ScriptError::ambiguous(reason));
        }
    }

    Ok(JsVal::from_json(out_json))
}

async fn run_pipeline(shared: &SharedRunState, args: Vec<JsVal>) -> Result<JsVal, ScriptError> {
    if args.len() < 2 {
        return Err(ScriptError::runtime(
            "pipeline() expects (items, stage1, stage2, ...)",
        ));
    }
    let JsVal::Array(items_arc) = args[0].clone() else {
        return Err(ScriptError::runtime("pipeline() first argument must be an array"));
    };
    let items = items_arc
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if items.len() > MAX_BATCH_ITEMS {
        return Err(ScriptError::runtime(format!(
            "pipeline() accepts at most {MAX_BATCH_ITEMS} items (got {})",
            items.len()
        )));
    }
    let stages: Vec<JsVal> = args[1..].to_vec();
    for s in &stages {
        if !matches!(s, JsVal::Closure(_) | JsVal::Native(_)) {
            return Err(ScriptError::runtime("pipeline() stages must be functions"));
        }
    }
    let pipe_site = shared.scope_path.next_index();
    let futs = items.into_iter().enumerate().map(|(i, orig_item)| {
        let item_shared = shared.child_scope(format!("{pipe_site}/pipe[{i}]"));
        let parent_shared = shared.clone();
        let stages = stages.clone();
        async move {
            let mut prev = orig_item.clone();
            for (k, stage) in stages.into_iter().enumerate() {
                let stage_shared = item_shared.child_scope(format!("s[{k}]"));
                let stage_res = invoke_val(
                    &stage_shared,
                    stage,
                    vec![prev, orig_item.clone(), JsVal::Number(i as f64)],
                )
                .await;
                match stage_res {
                    Ok(JsVal::Promise(p)) => {
                        let resolved = p.resolve().await;
                        item_shared.merge_kv_deps_from(&stage_shared);
                        match resolved {
                            Ok(val) => prev = val,
                            Err(err) => {
                                if err.kind == "WorkflowCancelledError" {
                                    parent_shared.merge_kv_deps_from(&item_shared);
                                    return Err(err);
                                }
                                stage_shared.append_log(format!(
                                    "pipeline item {i} stage {k} failed: {}",
                                    err.message
                                ));
                                parent_shared.merge_kv_deps_from(&item_shared);
                                return Ok(JsVal::Null);
                            }
                        }
                    }
                    Ok(val) => {
                        item_shared.merge_kv_deps_from(&stage_shared);
                        prev = val;
                    }
                    Err(err) => {
                        item_shared.merge_kv_deps_from(&stage_shared);
                        if err.kind == "WorkflowCancelledError" {
                            parent_shared.merge_kv_deps_from(&item_shared);
                            return Err(err);
                        }
                        stage_shared.append_log(format!(
                            "pipeline item {i} stage {k} failed: {}",
                            err.message
                        ));
                        parent_shared.merge_kv_deps_from(&item_shared);
                        return Ok(JsVal::Null);
                    }
                }
            }
            parent_shared.merge_kv_deps_from(&item_shared);
            Ok(prev)
        }
    });
    let raw_results = join_all(futs).await;
    shared.mark_yield();
    let mut results = Vec::with_capacity(raw_results.len());
    for item in raw_results {
        results.push(item?);
    }
    if shared.cancel.is_cancelled() {
        return Err(ScriptError::cancelled("workflow cancelled"));
    }
    Ok(JsVal::Array(Arc::new(StdMutex::new(results))))
}

async fn run_parallel(shared: &SharedRunState, args: Vec<JsVal>) -> Result<JsVal, ScriptError> {
    let Some(JsVal::Array(thunks_arc)) = args.into_iter().next() else {
        return Err(ScriptError::runtime(
            "parallel() expects an array of functions, not promises. Wrap each call: () => agent(...)",
        ));
    };
    let thunks = thunks_arc
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if thunks.len() > MAX_BATCH_ITEMS {
        return Err(ScriptError::runtime(format!(
            "parallel() accepts at most {MAX_BATCH_ITEMS} items (got {})",
            thunks.len()
        )));
    }
    for thunk in &thunks {
        if !matches!(thunk, JsVal::Closure(_) | JsVal::Native(_)) {
            return Err(ScriptError::runtime(
                "parallel() expects an array of functions, not promises. Wrap each call: () => agent(...)",
            ));
        }
    }
    let par_site = shared.scope_path.next_index();
    let local_dropped = Arc::new(AtomicUsize::new(0));
    let futs = thunks.into_iter().enumerate().map(|(i, thunk)| {
        let branch_shared = shared.child_scope(format!("{par_site}/par[{i}]"));
        let parent_shared = shared.clone();
        let local_dropped = Arc::clone(&local_dropped);
        async move {
            let res = match invoke_val(&branch_shared, thunk, Vec::new()).await {
                Ok(JsVal::Promise(p)) => p.resolve().await,
                other => other,
            };
            parent_shared.merge_kv_deps_from(&branch_shared);
            match res {
                Ok(val) => Ok(val),
                Err(err) => {
                    if err.kind == "WorkflowBudgetExceededError" {
                        local_dropped.fetch_add(1, Ordering::Relaxed);
                    } else if err.kind == "WorkflowCancelledError" {
                        return Err(err);
                    } else {
                        branch_shared.append_log(format!(
                            "parallel branch {i} failed: {}",
                            err.message
                        ));
                    }
                    Ok(JsVal::Null)
                }
            }
        }
    });
    let raw_results = join_all(futs).await;
    shared.mark_yield();
    let dropped_here = local_dropped.load(Ordering::Relaxed);
    if dropped_here > 0 {
        shared.append_log(format!(
            "parallel: {dropped_here} dropped — token budget exceeded"
        ));
    }
    let mut results = Vec::with_capacity(raw_results.len());
    for item in raw_results {
        results.push(item?);
    }
    if shared.cancel.is_cancelled() {
        return Err(ScriptError::cancelled("workflow cancelled"));
    }
    Ok(JsVal::Array(Arc::new(StdMutex::new(results))))
}

pub fn effective_capability_policy(host: &DynamicWorkflowHost) -> CapabilityPolicy {
    let mut policy = host.capability_policy.clone();
    if let Some(live_tier) = host.approvals.permission_fence().0 {
        policy.intersect(CapabilityPolicy::from_tier(live_tier));
    }
    if policy.permission_tier == openo1_protocol::PermissionTier::ReadOnly {
        policy.allow_workspace_write = false;
        policy.allow_web_write = false;
        policy.allow_browser_interact = false;
        policy.allow_shell = false;
        policy.allow_computer_use = false;
    }
    if host.work_project {
        policy = crate::boost::engine::work_project_policy(policy, None);
    }
    policy
}

pub fn read_workflow_script_file(path: &std::path::Path, max_bytes: usize) -> Result<String, String> {
    use std::io::Read;
    super::journal::check_not_symlink(path)?;
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("failed opening workflow script '{}': {e}", path.display()))?;
    super::journal::check_single_link(&file, path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed inspecting workflow script '{}': {e}", path.display()))?;
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "workflow script '{}' exceeds maximum size ({} bytes > {max_bytes} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| format!("failed reading workflow script '{}': {e}", path.display()))?;
    if content.len() > max_bytes {
        return Err(format!(
            "workflow script '{}' exceeds maximum size ({} bytes > {max_bytes} bytes)",
            path.display(),
            content.len()
        ));
    }
    Ok(content)
}

async fn run_nested_workflow(
    shared: &SharedRunState,
    args: Vec<JsVal>,
) -> Result<JsVal, ScriptError> {
    if shared.nesting_depth >= MAX_NESTING_DEPTH {
        return Err(ScriptError::runtime(
            "workflow() cannot be called from within a child workflow — nesting is limited to one level.",
        ));
    }
    let target = args.first().ok_or_else(|| {
        ScriptError::runtime("workflow() expects a built-in name or { scriptPath }")
    })?;
    let (label, script_text) = match target {
        JsVal::String(name) => {
            let src = builtins::builtin_script(name).ok_or_else(|| {
                ScriptError::runtime(format!("unknown workflow name: '{name}'"))
            })?;
            (name.clone(), src.to_owned())
        }
        JsVal::Object(map) => {
            let sp = map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get("scriptPath")
                .cloned()
                .map(|v| v.to_js_string())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ScriptError::runtime("workflow({ scriptPath }) requires a non-empty scriptPath"))?;
            let policy = effective_capability_policy(&shared.host);
            let path = resolve_allowed_script_path_with_policy(
                &shared.host.workspace_root,
                &shared.workflow_dir,
                &sp,
                policy.allow_workspace_read && !shared.host.independent_scratch,
            )
            .map_err(ScriptError::runtime)?;
            let src = read_workflow_script_file(&path, super::MAX_SCRIPT_BYTES)
                .map_err(ScriptError::runtime)?;
            (path.file_name().and_then(|n| n.to_str()).unwrap_or("child").to_owned(), src)
        }
        _ => {
            return Err(ScriptError::runtime(
                "workflow() expects a string name or { scriptPath: '...' }",
            ));
        }
    };

    let total_read = shared
        .workflow_files_read
        .fetch_add(script_text.len(), Ordering::Relaxed)
        + script_text.len();
    if total_read > MAX_WORKFLOW_FILE_READ_BYTES {
        return Err(ScriptError::runtime(
            "workflow() can't load more than 64 million characters per run",
        ));
    }
    let parsed = parse_workflow_script(&script_text).map_err(ScriptError::runtime)?;
    let wf_site = shared.scope_path.next_index();
    let mut child_shared = shared.child_scope(format!("{wf_site}/wf[{label}]"));
    child_shared.nesting_depth = shared.nesting_depth + 1;
    child_shared.workflow_name = parsed.meta.name.clone();
    child_shared.current_phase = Arc::new(StdMutex::new(
        parsed
            .meta
            .phases
            .first()
            .map(|p| p.title.clone())
            .unwrap_or_else(|| parsed.meta.name.clone()),
    ));
    let child_args = args.get(1).cloned().unwrap_or(JsVal::Undefined);
    let result = run_parsed_script(&child_shared, &parsed, child_args).await?;
    shared.merge_kv_deps_from(&child_shared);
    shared.mark_yield();
    Ok(result)
}

pub fn resolve_allowed_script_path(
    workspace_root: &std::path::Path,
    workflow_dir: &std::path::Path,
    raw_path: &str,
) -> Result<std::path::PathBuf, String> {
    resolve_allowed_script_path_with_policy(workspace_root, workflow_dir, raw_path, true)
}

pub fn resolve_allowed_script_path_with_policy(
    workspace_root: &std::path::Path,
    workflow_dir: &std::path::Path,
    raw_path: &str,
    allow_workspace_read: bool,
) -> Result<std::path::PathBuf, String> {
    reject_hidden_characters(raw_path, "scriptPath")?;
    let raw_trimmed = raw_path.trim();
    let candidate = {
        let p = std::path::Path::new(raw_trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else if allow_workspace_read {
            workspace_root.join(p)
        } else {
            return Err(
                "scriptPath relative to workspace is unavailable when workspace reading is disabled"
                    .to_owned(),
            );
        }
    };
    super::journal::check_not_symlink(workflow_dir)?;
    // Reject symlinks/junctions along the user-supplied suffix before canonicalizing
    // so an in-workspace symlink cannot masquerade as a regular target file.
    if let Ok(rel) = candidate.strip_prefix(workspace_root) {
        let mut cur = workspace_root.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            super::journal::check_not_symlink(&cur)?;
        }
    } else if let Ok(rel) = candidate.strip_prefix(workflow_dir) {
        let mut cur = workflow_dir.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            super::journal::check_not_symlink(&cur)?;
        }
    } else {
        super::journal::check_not_symlink(&candidate)?;
    }
    let canon = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("scriptPath '{}' is not readable: {e}", raw_trimmed))?;
    let allowed_ws = allow_workspace_read
        .then(|| std::fs::canonicalize(workspace_root).ok())
        .flatten();
    let allowed_wf = std::fs::canonicalize(workflow_dir).ok();
    let in_ws = allowed_ws.as_ref().is_some_and(|w| canon.starts_with(w));
    let in_wf = allowed_wf.as_ref().is_some_and(|w| canon.starts_with(w));
    if !in_ws && !in_wf {
        return Err(if allow_workspace_read {
            format!(
                "scriptPath '{}' must be inside the current workspace or this Work's workflows directory",
                raw_path.trim()
            )
        } else {
            format!(
                "scriptPath '{}' is not allowed when workspace reading is disabled (only this Work's workflows directory is allowed)",
                raw_path.trim()
            )
        });
    }
    Ok(canon)
}

#[derive(Debug, Clone)]
struct AgentOpts {
    label: Option<String>,
    phase: Option<String>,
    model: Option<String>,
    effort: Option<ReasoningEffort>,
    agent_type: Option<String>,
    isolation: Option<String>,
    schema: Option<Value>,
    disallowed_tools: Vec<String>,
}

fn parse_agent_opts(raw: Option<JsVal>, fallback_phase: &str) -> Result<AgentOpts, ScriptError> {
    let mut opts = AgentOpts {
        label: None,
        phase: Some(fallback_phase.to_owned()),
        model: None,
        effort: None,
        agent_type: None,
        isolation: None,
        schema: None,
        disallowed_tools: Vec::new(),
    };
    let Some(val) = raw else {
        return Ok(opts);
    };
    if val.is_nullish() {
        return Ok(opts);
    }
    let JsVal::Object(map_arc) = val else {
        return Err(ScriptError::runtime("agent() opts must be a plain object literal"));
    };
    let map = map_arc
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(v) = map.get("label") {
        if !matches!(v, JsVal::String(_) | JsVal::Undefined | JsVal::Null) {
            return Err(ScriptError::runtime("agent() opts.label must be a string"));
        }
        if let JsVal::String(s) = v {
            opts.label = Some(s.trim().to_owned()).filter(|x| !x.is_empty());
        }
    }
    if let Some(v) = map.get("phase") {
        if !matches!(v, JsVal::String(_) | JsVal::Undefined | JsVal::Null) {
            return Err(ScriptError::runtime("agent() opts.phase must be a string"));
        }
        if let JsVal::String(s) = v {
            opts.phase = Some(s.trim().to_owned()).filter(|x| !x.is_empty());
        }
    }
    if let Some(v) = map.get("model") {
        match v {
            JsVal::String(s) if !s.trim().is_empty() => opts.model = Some(s.trim().to_owned()),
            JsVal::Undefined | JsVal::Null => {}
            _ => {
                return Err(ScriptError::runtime(
                    "agent() opts.model not a string · spawn refused",
                ));
            }
        }
    }
    if let Some(v) = map.get("effort")
        && !v.is_nullish()
    {
        let s = v.to_js_string();
        opts.effort = match s.as_str() {
            "none" => Some(ReasoningEffort::Off),
            "minimal" => Some(ReasoningEffort::Minimal),
            "low" => Some(ReasoningEffort::Low),
            "medium" => Some(ReasoningEffort::Medium),
            "high" => Some(ReasoningEffort::High),
            "xhigh" => Some(ReasoningEffort::XHigh),
            "max" => Some(ReasoningEffort::Max),
            _ => {
                return Err(ScriptError::runtime(format!(
                    "agent() opts.effort invalid: '{s}'"
                )));
            }
        };
    }
    if let Some(v) = map.get("agentType")
        && !v.is_nullish()
    {
        let JsVal::String(s) = v else {
            return Err(ScriptError::runtime("agent() opts.agentType must be a string"));
        };
        opts.agent_type = Some(s.trim().to_owned()).filter(|x| !x.is_empty());
    }
    if let Some(v) = map.get("isolation")
        && !v.is_nullish()
    {
        let JsVal::String(s) = v else {
            return Err(ScriptError::runtime("agent() opts.isolation must be a string"));
        };
        match s.as_str() {
            "worktree" => opts.isolation = Some("worktree".to_owned()),
            "remote" => {
                return Err(ScriptError::runtime(
                    "agent({isolation:'remote'}) is not available in this local build",
                ));
            }
            other => {
                return Err(ScriptError::runtime(format!(
                    "agent() opts.isolation invalid: '{other}'"
                )));
            }
        }
    }
    if let Some(v) = map.get("disallowedTools")
        && !v.is_nullish()
    {
        let JsVal::Array(arr_arc) = v else {
            return Err(ScriptError::runtime(
                "agent() opts.disallowedTools must be an array of strings",
            ));
        };
        let arr = arr_arc
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut tools = Vec::with_capacity(arr.len());
        for item in arr {
            let JsVal::String(name) = item else {
                return Err(ScriptError::runtime(
                    "agent() opts.disallowedTools entries must be strings",
                ));
            };
            if name.is_empty() || name.trim() != name {
                return Err(ScriptError::runtime(
                    "agent() opts.disallowedTools entries must be non-empty without leading/trailing whitespace",
                ));
            }
            tools.push(name.clone());
        }
        tools.sort();
        tools.dedup();
        opts.disallowed_tools = tools;
    }
    if let Some(v) = map.get("schema")
        && !v.is_nullish()
    {
        let schema_json = v.to_json();
        validate_schema_shape(&schema_json).map_err(ScriptError::runtime)?;
        if opts.disallowed_tools.iter().any(|t| {
            t.eq_ignore_ascii_case("structured_output")
                || t.eq_ignore_ascii_case("StructuredOutput")
        }) {
            return Err(ScriptError::runtime(
                "agent({schema}) cannot disallow structured_output tool",
            ));
        }
        opts.schema = Some(schema_json);
    }
    Ok(opts)
}

fn spawn_agent_promise(shared: SharedRunState, args: Vec<JsVal>) -> Result<JsVal, ScriptError> {
    let prompt = args
        .first()
        .map(JsVal::to_js_string)
        .unwrap_or_default();
    if prompt.trim().is_empty() {
        return Err(ScriptError::runtime("agent() prompt must be a non-empty string"));
    }
    let fallback_phase = shared
        .current_phase
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let opts = parse_agent_opts(args.get(1).cloned(), &fallback_phase)?;
    let call_key = shared.scope_path.next_key();
    let label = opts
        .label
        .clone()
        .unwrap_or_else(|| format!("agent:{call_key}"));
    let canonical_opts = json!({
        "label": opts.label,
        "phase": opts.phase,
        "model": opts.model,
        "effort": opts.effort,
        "agentType": opts.agent_type,
        "isolation": opts.isolation,
        "schema": opts.schema,
        "disallowedTools": opts.disallowed_tools,
    });
    let input_hash = hash_agent_input(&prompt, &canonical_opts);

    if let Some(phase_name) = &opts.phase {
        let mut list = shared.phases.lock().unwrap_or_else(PoisonError::into_inner);
        if !list.iter().any(|p| p.title == *phase_name) && list.len() < MAX_LOG_ENTRIES {
            let index = list.len();
            list.push(WorkflowPhaseProgress {
                index,
                title: phase_name.clone(),
            });
        }
    }

    if shared.cancel.is_cancelled() {
        return Ok(JsVal::Promise(PromiseHandle::ready(Err(
            ScriptError::cancelled("workflow cancelled"),
        ))));
    }
    // Check positional resume cache synchronously at invocation site so concurrent
    // parallel()/pipeline() branches observe deterministic script order without spawning.
    if let Some(cached) =
        shared
            .journal
            .try_replay_with_kv(&call_key, &input_hash, Some(&shared.workflow_dir))
    {
        shared.append_log(format!("[cache hit] {label} ({call_key})"));
        return Ok(JsVal::Promise(PromiseHandle::ready(Ok(JsVal::from_json(
            cached,
        )))));
    }
    let agent_kv_deps = shared.snapshot_kv_deps();

    Ok(JsVal::Promise(PromiseHandle::spawn(Box::pin(async move {
        if shared.cancel.is_cancelled() {
            return Err(ScriptError::cancelled("workflow cancelled"));
        }

        if shared.budget.is_exceeded() {
            shared.dropped_for_budget.fetch_add(1, Ordering::Relaxed);
            return Err(ScriptError::budget(format!(
                "Workflow token budget exceeded ({}). Stopping further agent() calls. In-flight agents will complete; their results are preserved.",
                shared.budget.exceeded_label(),
            )));
        }

        if shared.agent_count.load(Ordering::Acquire) >= MAX_WORKFLOW_AGENTS_PER_RUN {
            return Err(ScriptError::agent_cap(format!(
                "Workflow agent count exceeded lifetime cap ({MAX_WORKFLOW_AGENTS_PER_RUN})"
            )));
        }

        // Acquire permit from the resizable Work/daemon-wide concurrency gate.
        let _permit = shared
            .host
            .concurrency_gate
            .acquire(&shared.cancel)
            .await
            .map_err(ScriptError::cancelled)?;

        if shared.cancel.is_cancelled() {
            return Err(ScriptError::cancelled("workflow cancelled"));
        }
        if shared.budget.is_exceeded() {
            shared.dropped_for_budget.fetch_add(1, Ordering::Relaxed);
            return Err(ScriptError::budget(format!(
                "Workflow token budget exceeded ({}). Stopping further agent() calls.",
                shared.budget.exceeded_label(),
            )));
        }

        let prev = shared
            .agent_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < MAX_WORKFLOW_AGENTS_PER_RUN).then_some(cur + 1)
            })
            .map_err(|_| {
                ScriptError::agent_cap(format!(
                    "Workflow agent count exceeded lifetime cap ({MAX_WORKFLOW_AGENTS_PER_RUN})"
                ))
            })?;
        let seq = prev + 1;

        shared.journal.append_started(&call_key, &input_hash, &label);
        let worker_id = format!("wf_agent_{seq}_{}", &Uuid::new_v4().simple().to_string()[..6]);
        let phase_label = opts.phase.clone().unwrap_or_else(|| shared.workflow_name.clone());
        let _ = shared.host.event_tx.send(Event {
            id: shared.host.run_id.clone(),
            msg: EventMsg::WorkerLifecycle {
                run_id: shared.host.run_id.clone(),
                worker_id: worker_id.clone(),
                archetype: opts.agent_type.clone().unwrap_or_else(|| "workflow_agent".to_owned()),
                status: "running".to_owned(),
                phase: phase_label.clone(),
                summary: Some(label.clone()),
            },
        });

        let started = Instant::now();
        let res = run_workflow_subagent(&shared, &worker_id, &prompt, &opts).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        match res {
            Ok((value, usage, tool_calls)) => {
                shared.budget.record(usage, tool_calls);
                if let Some(ref sink) = shared.host.usage_sink {
                    sink(usage, tool_calls);
                }
                // Do NOT re-emit EventMsg::TokenCount here: `run_turn_with_hooks`
                // already emits TokenCount for every model step inside the subagent.
                let total_tokens = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                };
                shared.journal.append_result_with_kv_deps(
                    &call_key,
                    &input_hash,
                    &label,
                    &value,
                    super::journal::ResultMetrics {
                        usage_tokens: total_tokens,
                        tool_calls,
                        duration_ms,
                    },
                    agent_kv_deps,
                );
                let _ = shared.host.event_tx.send(Event {
                    id: shared.host.run_id.clone(),
                    msg: EventMsg::WorkerLifecycle {
                        run_id: shared.host.run_id.clone(),
                        worker_id,
                        archetype: opts.agent_type.clone().unwrap_or_else(|| "workflow_agent".to_owned()),
                        status: "completed".to_owned(),
                        phase: phase_label,
                        summary: Some(label),
                    },
                });
                Ok(JsVal::from_json(value))
            }
            Err(err) => {
                shared
                    .journal
                    .append_failed(&call_key, &input_hash, &label, &err.message);
                let _ = shared.host.event_tx.send(Event {
                    id: shared.host.run_id.clone(),
                    msg: EventMsg::WorkerLifecycle {
                        run_id: shared.host.run_id.clone(),
                        worker_id,
                        archetype: opts.agent_type.clone().unwrap_or_else(|| "workflow_agent".to_owned()),
                        status: "failed".to_owned(),
                        phase: phase_label,
                        summary: Some(format!("{label}: {}", err.message)),
                    },
                });
                Err(err)
            }
        }
    }))))
}

struct StructuredOutputTool {
    schema: Value,
    accepted: Arc<StdMutex<Option<Value>>>,
    failures: Arc<AtomicUsize>,
    last_error: Arc<StdMutex<Option<String>>>,
}

#[async_trait]
impl ToolHandler for StructuredOutputTool {
    fn name(&self) -> &'static str {
        "structured_output"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "structured_output".to_owned(),
            description: "Submit the required structured JSON output matching the schema. Call this exactly once and end your turn after it succeeds.".to_owned(),
            parameters: self.schema.clone(),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(ToolError::RespondToModel(
                "structured_output expects JSON function arguments".to_owned(),
            ));
        };
        if self
            .accepted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            return Ok(ToolResult::ok(
                "Structured output was already accepted. End your turn now.".to_owned(),
            ));
        }
        let parsed: Value = match serde_json::from_str(&arguments) {
            Ok(v) => v,
            Err(err) => {
                let slot = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.is_some() {
                    return Ok(ToolResult::ok(
                        "Structured output was already accepted. End your turn now.".to_owned(),
                    ));
                }
                let fails = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
                let msg = format!("invalid JSON: {err}");
                *self.last_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(msg.clone());
                drop(slot);
                return Err(ToolError::RespondToModel(format!(
                    "structured_output validation failed (attempt {fails}/{DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES}): {msg}"
                )));
            }
        };
        if let Err(err) = validate_json_schema(&self.schema, &parsed) {
            let slot = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.is_some() {
                return Ok(ToolResult::ok(
                    "Structured output was already accepted. End your turn now.".to_owned(),
                ));
            }
            let fails = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
            *self.last_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(err.clone());
            drop(slot);
            return Err(ToolError::RespondToModel(format!(
                "structured_output schema mismatch (attempt {fails}/{DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES}): {err}. Fix the shape and call structured_output again."
            )));
        }
        let mut slot = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Ok(ToolResult::ok(
                "Structured output was already accepted. End your turn now.".to_owned(),
            ));
        }
        *slot = Some(parsed);
        Ok(ToolResult::ok(
            "Structured output accepted. End your turn now.".to_owned(),
        ))
    }
}

struct WorkflowAgentHook {
    capability_policy: CapabilityPolicy,
    daemon_loopback_port: Option<u16>,
    binary_artifact_writer: Option<Arc<dyn openo1_tools::BinaryArtifactWriter>>,
    accepted_output: Option<Arc<StdMutex<Option<Value>>>>,
    schema_failures: Option<Arc<AtomicUsize>>,
    cancel: CancellationToken,
}

#[async_trait]
impl TurnHook for WorkflowAgentHook {
    fn configure_tool_context(&self, ctx: &mut openo1_tools::ToolContext) {
        ctx.capability_policy = self.capability_policy.clone();
        ctx.daemon_loopback_port = self.daemon_loopback_port;
        ctx.binary_artifact_writer = self.binary_artifact_writer.clone();
    }

    async fn should_stop_after_step(&self, _step: usize) -> bool {
        if self.cancel.is_cancelled() {
            return true;
        }
        if let Some(ref acc) = self.accepted_output
            && acc.lock().unwrap_or_else(PoisonError::into_inner).is_some()
        {
            return true;
        }
        if let Some(ref fails) = self.schema_failures
            && fails.load(Ordering::Relaxed) >= DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES
        {
            return true;
        }
        false
    }
}

async fn run_workflow_subagent(
    shared: &SharedRunState,
    worker_id: &str,
    prompt: &str,
    opts: &AgentOpts,
) -> Result<(Value, TokenUsage, usize), ScriptError> {
    let host = &shared.host;
    let role_def = opts
        .agent_type
        .as_deref()
        .and_then(|name| shared.roles.get(name));
    let archetype = role_def
        .map(|r| r.archetype)
        .unwrap_or(WorkerArchetype::Investigator);
    let mut resolved = host.model_router.resolve_with_preference(
        archetype,
        OrchestrationPhase::Execution,
        opts.model.as_deref(),
    );
    if let Some(effort) = opts.effort {
        resolved.reasoning_effort = Some(effort);
    }

    // Never allow a workflow subagent to escalate above the parent Work's live capability policy.
    let policy = effective_capability_policy(host);
    let use_worktree = opts.isolation.as_deref() == Some("worktree");
    let mut active_lease: Option<(WorkspaceLeaseManager, crate::boost::workspace_lease::WorkspaceLease)> = None;
    struct LeaseGuard {
        lease: Option<(WorkspaceLeaseManager, crate::boost::workspace_lease::WorkspaceLease)>,
    }
    impl Drop for LeaseGuard {
        fn drop(&mut self) {
            if let Some((mgr, lease)) = self.lease.take() {
                mgr.release_lease(&lease);
            }
        }
    }
    struct ScopeGuard {
        broker: Arc<openo1_core::ApprovalBroker>,
        scope_id: String,
    }
    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            self.broker.clear_scope_context(&self.scope_id);
        }
    }
    let workdir = if use_worktree {
        if !policy.allow_workspace_write {
            return Err(ScriptError::runtime(
                "agent({isolation:'worktree'}) requires write permission in this Work",
            ));
        }
        let scratch = host.runtime_dir.join("workflow-worktrees").join(worker_id);
        let lease_mgr = WorkspaceLeaseManager::with_coordinator(
            host.workspace_root.clone(),
            scratch,
            Arc::clone(host.capabilities.coordinator()),
        );
        let req_a = LeaseRequest {
            worker_id: worker_id.to_owned(),
            route_id: shared.workflow_run_id.clone(),
            writable_paths: Vec::new(),
            read_only: false,
        };
        let req_b = LeaseRequest {
            worker_id: format!("{worker_id}_sentinel"),
            route_id: shared.workflow_run_id.clone(),
            writable_paths: Vec::new(),
            read_only: false,
        };
        let leases = lease_mgr
            .acquire_scoped_leases(&[req_a, req_b], true)
            .map_err(|e| ScriptError::runtime(format!("failed creating git worktree: {e}")))?;
        let mut iter = leases.into_iter();
        let mine = iter.next().ok_or_else(|| ScriptError::runtime("missing worktree lease"))?;
        if let Some(sentinel) = iter.next() {
            lease_mgr.release_lease(&sentinel);
        }
        if !matches!(mine.isolation_mode, WorkspaceIsolationMode::GitWorktree { .. }) {
            lease_mgr.release_lease(&mine);
            return Err(ScriptError::runtime(
                "agent({isolation:'worktree'}) requires a Git repository with a valid HEAD",
            ));
        }
        let dir = mine.effective_workdir.clone();
        active_lease = Some((lease_mgr, mine));
        dir
    } else {
        host.workspace_root.clone()
    };

    let mut registry = host.capabilities.build_tool_registry(
        &policy,
        CapabilityExecutionTier::WorkBoost,
        None,
    );
    // Explicitly remove `workflow` so subagents cannot spawn nested workflows directly.
    if registry.get("apply_patch").is_some() {
        registry.register(Arc::new(ApplyPatchHandler::new(
            resolved.client.preferred_apply_patch_mode(),
        )));
    }
    let mut final_registry = ToolRegistry::new();
    for name in registry.names() {
        if name == super::WORKFLOW_TOOL_NAME {
            continue;
        }
        let denied = opts.disallowed_tools.iter().any(|pat| {
            if let Some(prefix) = pat.strip_suffix('*') {
                name.starts_with(prefix)
            } else {
                name == *pat
            }
        });
        if denied {
            continue;
        }
        if let Some(handler) = registry.get(&name) {
            final_registry.register(Arc::clone(handler));
        }
    }

    let accepted_output = opts.schema.as_ref().map(|_| Arc::new(StdMutex::new(None)));
    let schema_failures = opts.schema.as_ref().map(|_| Arc::new(AtomicUsize::new(0)));
    let schema_last_err = opts.schema.as_ref().map(|_| Arc::new(StdMutex::new(None)));
    if let (Some(schema), Some(acc), Some(fails), Some(last_err)) = (
        opts.schema.clone(),
        accepted_output.clone(),
        schema_failures.clone(),
        schema_last_err.clone(),
    ) {
        final_registry.register(Arc::new(StructuredOutputTool {
            schema,
            accepted: acc,
            failures: fails,
            last_error: last_err,
        }));
    }

    let mut instructions = String::from(
        "You are a subagent spawned by a workflow orchestration script. Use the tools available to complete the task. Your final text is returned directly as data to the script, not shown as a chat message to the user.",
    );
    if let Some(role) = role_def {
        instructions.push_str("\n\nRole instructions:\n");
        instructions.push_str(&role.prompt);
    }
    if let Some(proj) = &host.project_instructions {
        instructions.push_str("\n\n");
        instructions.push_str(proj);
    }
    if opts.schema.is_some() {
        instructions.push_str(
            "\n\nCRITICAL: You MUST call the structured_output tool exactly once with valid JSON matching the required schema. If schema validation fails, read the error and call structured_output again with a corrected shape. After calling structured_output successfully, end your turn.",
        );
    }

    let runtime = ToolCallRuntime::with_coordinator(
        Arc::new(ToolRouter::new(final_registry)),
        Arc::clone(host.capabilities.coordinator()),
    );
    let sandbox = policy.to_sandbox_policy();
    let effective_sandbox = if use_worktree {
        match sandbox {
            SandboxPolicy::ReadOnly => SandboxPolicy::ReadOnly,
            SandboxPolicy::WorkspaceWrite { network_access, .. } => SandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access,
            },
            SandboxPolicy::DangerFullAccess => SandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access: true,
            },
        }
    } else {
        sandbox
    };

    let hook = Arc::new(WorkflowAgentHook {
        capability_policy: policy.clone(),
        daemon_loopback_port: host.daemon_loopback_port,
        binary_artifact_writer: host.binary_artifact_writer.clone(),
        accepted_output: accepted_output.clone(),
        schema_failures: schema_failures.clone(),
        cancel: shared.cancel.clone(),
    });
    let history = Arc::new(Mutex::new(ContextManager::new()));
    let plan_state = Arc::new(Mutex::new(None));
    let mut lease_guard = LeaseGuard {
        lease: active_lease,
    };
    let scope_id = format!("wf_{}_{}", shared.workflow_run_id, worker_id);
    host.approval_broker.set_scope_context(
        scope_id.clone(),
        host.approval_broker.work_scope_context(&host.run_id),
    );
    let _scope_guard = ScopeGuard {
        broker: Arc::clone(&host.approval_broker),
        scope_id: scope_id.clone(),
    };

    let mut total_usage = TokenUsage::default();
    let mut total_calls = 0usize;
    let outcome = run_turn_with_hooks(
        TurnParams {
            submission_id: worker_id.to_owned(),
            items: vec![UserInputItem::text(prompt.to_owned())],
            cwd: workdir.clone(),
            workspace_root: workdir.clone(),
            role_tag: "workflow_agent".to_owned(),
            scope_id: scope_id.clone(),
            model: resolved.model.clone(),
            instructions: instructions.clone(),
            approval_policy: policy.to_approval_policy(),
            sandbox_policy: effective_sandbox.clone(),
            truncation_policy: TruncationPolicy::default(),
            max_turns: Some(host.default_step_limit.max(4)),
            max_history_tokens: 64_000,
            max_output_tokens: resolved.max_output_tokens,
            reasoning_effort: resolved.reasoning_effort,
            temperature: resolved.temperature,
            sampling_defaults: None,
            model_client: Arc::clone(&resolved.client),
            runtime: runtime.clone(),
            history: Arc::clone(&history),
            approvals: Arc::clone(&host.approvals),
            approval_broker: Arc::clone(&host.approval_broker),
            plan_state: Arc::clone(&plan_state),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            event_tx: host.event_tx.clone(),
            cancel: shared.cancel.clone(),
            emit_turn_lifecycle: false,
            emit_agent_messages: false,
        },
        vec![Arc::clone(&hook) as Arc<dyn TurnHook>],
    )
    .await;
    total_usage += outcome.usage;
    total_calls += outcome.tool_calls_count;

    // One in-conversation nudge if `opts.schema` was requested and model stopped without valid `structured_output`.
    if let (Some(acc), Some(fails)) = (&accepted_output, &schema_failures)
        && acc.lock().unwrap_or_else(PoisonError::into_inner).is_none()
        && fails.load(Ordering::Relaxed) < DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES
        && !shared.cancel.is_cancelled()
        && outcome.completed
    {
        let prior_fails = fails.load(Ordering::Relaxed);
        let nudge_msg = if prior_fails > 0 {
            let last = schema_last_err
                .as_ref()
                .and_then(|e| e.lock().unwrap_or_else(PoisonError::into_inner).clone())
                .unwrap_or_default();
            if last.is_empty() {
                format!(
                    "Your previous structured_output call failed schema validation ({prior_fails}/{DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES}). Fix the JSON shape and call structured_output again."
                )
            } else {
                format!(
                    "Your previous structured_output call failed schema validation ({prior_fails}/{DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES}): {last}. Fix the JSON shape and call structured_output again."
                )
            }
        } else {
            "You finished without calling structured_output. Call structured_output now with valid JSON matching the schema.".to_owned()
        };
        let nudge = run_turn_with_hooks(
            TurnParams {
                submission_id: format!("{worker_id}_nudge"),
                items: vec![UserInputItem::text(nudge_msg)],
                cwd: workdir.clone(),
                workspace_root: workdir.clone(),
                role_tag: "workflow_agent".to_owned(),
                scope_id: scope_id.clone(),
                model: resolved.model,
                instructions,
                approval_policy: policy.to_approval_policy(),
                sandbox_policy: effective_sandbox,
                truncation_policy: TruncationPolicy::default(),
                max_turns: Some(3),
                max_history_tokens: 64_000,
                max_output_tokens: resolved.max_output_tokens,
                reasoning_effort: resolved.reasoning_effort,
                temperature: resolved.temperature,
                sampling_defaults: None,
                model_client: resolved.client,
                runtime,
                history,
                approvals: Arc::clone(&host.approvals),
                approval_broker: Arc::clone(&host.approval_broker),
                plan_state,
                access_policy: None,
                verification_shell_policy: None,
                raw_output_recorder: None,
                event_tx: host.event_tx.clone(),
                cancel: shared.cancel.clone(),
                emit_turn_lifecycle: false,
                emit_agent_messages: false,
            },
            vec![hook as Arc<dyn TurnHook>],
        )
        .await;
        total_usage += nudge.usage;
        total_calls += nudge.tool_calls_count;
    }

    // Summarize worktree changes (tracked + untracked) off the async executor, then release cleanly.
    let mut worktree_note = None;
    if let Some((mgr, lease)) = lease_guard.lease.take() {
        let wt_dir = lease.effective_workdir.clone();
        worktree_note = tokio::task::spawn_blocking(move || {
            let mut parts = Vec::new();
            if let Ok(output) = std::process::Command::new("git")
                .args(["diff", "--stat"])
                .current_dir(&wt_dir)
                .output()
            {
                let diff_stat = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !diff_stat.is_empty() {
                    parts.push(diff_stat);
                }
            }
            if let Ok(output) = std::process::Command::new("git")
                .args(["status", "--short", "--untracked-files=normal"])
                .current_dir(&wt_dir)
                .output()
            {
                let untracked: Vec<String> = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|l| l.starts_with("?? "))
                    .map(str::to_owned)
                    .collect();
                if !untracked.is_empty() {
                    parts.push(format!("untracked:\n{}", untracked.join("\n")));
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        })
        .await
        .ok()
        .flatten();
        mgr.release_lease(&lease);
    }

    if shared.cancel.is_cancelled() {
        return Err(ScriptError::cancelled("workflow agent cancelled"));
    }

    if let (Some(acc), Some(fails), Some(last_err)) =
        (accepted_output, schema_failures, schema_last_err)
    {
        if let Some(val) = acc.lock().unwrap_or_else(PoisonError::into_inner).take() {
            return Ok((val, total_usage, total_calls));
        }
        let n = fails.load(Ordering::Relaxed);
        let detail = last_err
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "subagent completed without calling structured_output".to_owned());
        if n >= DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES {
            return Err(ScriptError::runtime(format!(
                "agent({{schema}}): StructuredOutput retry cap ({DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES}) exceeded — {n} failed calls with no valid output — last error: {detail}"
            )));
        }
        return Err(ScriptError::runtime(format!(
            "agent({{schema}}): {detail}"
        )));
    }

    if !outcome.completed {
        return Err(ScriptError::runtime(format!(
            "agent failed with abort reason {:?}",
            outcome.abort_reason
        )));
    }

    let mut text = outcome.last_agent_message.unwrap_or_default();
    if let Some(note) = worktree_note {
        text.push_str("\n\n[isolated worktree diff stat]\n");
        text.push_str(&note);
    }
    Ok((Value::String(text), total_usage, total_calls))
}


