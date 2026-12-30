//! Pure-Rust deterministic dynamic workflow engine embedded directly inside Work.
//!
//! No external Node/Bun runtime is required. Scripts start with a strict
//! pure-literal `export const meta = { ... }` header and run inside a bare,
//! deterministic async orchestration sandbox exposing `args`, `budget`,
//! `phase`, `log`, `agent`, `pipeline`, `parallel`, and single-level `workflow`.

pub mod builtins;
pub mod exec_ext;
pub mod journal;
pub mod parser;
pub mod runtime;
pub mod tool;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;

use openo1_core::ApprovalBroker;
use openo1_protocol::BudgetMode;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::Event;
use openo1_protocol::TokenUsage;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::CapabilityRegistry;
use openo1_tools::SessionApprovals;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::boost::model_router::ModelRouter;
use crate::store::ArtifactStore;

pub use builtins::{builtin_names, builtin_script};
pub use tool::WorkflowTool;

pub const WORKFLOW_TOOL_NAME: &str = "workflow";
pub const MIN_CONCURRENT_AGENTS: usize = 1;
pub const MAX_CONCURRENT_AGENTS: usize = 256;
pub const MAX_WORKFLOW_AGENTS_PER_RUN: usize = 1000;
pub const MAX_BATCH_ITEMS: usize = 256;
pub const MAX_SCRIPT_BYTES: usize = 256 * 1024;
pub const MAX_LOG_ENTRIES: usize = 1000;
pub const MAX_RESULT_PREVIEW_CHARS: usize = 8000;
pub const DEFAULT_MAX_STRUCTURED_OUTPUT_RETRIES: usize = 3;
pub const NON_YIELDING_TIMEOUT_MS: u64 = 30_000;
pub const MAX_SCRIPT_STEPS: u64 = 500_000;
pub const MAX_NESTING_DEPTH: usize = 1;
pub const MAX_FUNCTION_PARAMS: usize = 1000;
pub const MAX_WORKFLOW_FILE_READ_BYTES: usize = 64 * 1024 * 1024;

/// Default concurrent agent limit derived from CPU count, bounded conservatively
/// when the user has not entered an explicit value in Settings.
pub fn default_max_concurrent_agents() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(MIN_CONCURRENT_AGENTS, 16)
}

pub fn validate_max_concurrent_agents(value: u64) -> Result<usize, String> {
    let min = MIN_CONCURRENT_AGENTS as u64;
    let max = MAX_CONCURRENT_AGENTS as u64;
    if !(min..=max).contains(&value) {
        return Err(format!(
            "同时运行的 Agent 上限必须是 {min} 到 {max} 之间的整数。"
        ));
    }
    Ok(value as usize)
}

/// Resizable, cancel-safe, drop-safe async concurrency gate shared across
/// dynamic workflows. Lowering `limit` never kills in-flight agents; new agents
/// wait until `in_flight < limit`. Raising `limit` wakes waiting tasks right away.
pub struct ConcurrencyGate {
    state: StdMutex<GateState>,
    notify: Notify,
}

struct GateState {
    in_flight: usize,
    limit: usize,
}

impl ConcurrencyGate {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(GateState {
                in_flight: 0,
                limit: limit.clamp(MIN_CONCURRENT_AGENTS, MAX_CONCURRENT_AGENTS),
            }),
            notify: Notify::new(),
        })
    }

    pub fn limit(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).limit
    }

    pub fn in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .in_flight
    }

    pub fn set_limit(&self, new_limit: usize) {
        let clamped = new_limit.clamp(MIN_CONCURRENT_AGENTS, MAX_CONCURRENT_AGENTS);
        let grew = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let grew = clamped > st.limit;
            st.limit = clamped;
            grew
        };
        if grew {
            self.notify.notify_waiters();
        }
    }

    pub async fn acquire(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<ConcurrencyPermit, String> {
        loop {
            if cancel.is_cancelled() {
                return Err("workflow cancelled while waiting for agent slot".to_string());
            }
            // Register waiter before re-checking predicate under the mutex so no
            // permit release or limit increase can slip between check and await.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if st.in_flight < st.limit {
                    st.in_flight += 1;
                    return Ok(ConcurrencyPermit {
                        gate: Arc::clone(self),
                    });
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err("workflow cancelled while waiting for agent slot".to_string());
                }
                _ = &mut notified => {}
            }
        }
    }
}

pub struct ConcurrencyPermit {
    gate: Arc<ConcurrencyGate>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let wake = {
            let mut st = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.in_flight = st.in_flight.saturating_sub(1);
            st.in_flight < st.limit
        };
        if wake {
            self.gate.notify.notify_one();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPhaseMeta {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowMeta {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    #[serde(default)]
    pub phases: Vec<WorkflowPhaseMeta>,
}

/// Callback invoked whenever a workflow subagent completes so the parent Work
/// hook can fold subagent usage and tool calls into the Work's authoritative total.
pub type UsageSink = Arc<dyn Fn(TokenUsage, usize) + Send + Sync>;

/// Snapshot reader returning the parent Work's cumulative token usage at workflow start
/// so `budget.spent()` / `budget.remaining()` enforce the Work-wide ceiling.
pub type UsageReader = Arc<dyn Fn() -> TokenUsage + Send + Sync>;

/// Shared immutable host context bound to a Work's `workflow` tool.
#[derive(Clone)]
pub struct DynamicWorkflowHost {
    pub run_id: String,
    pub runtime_dir: PathBuf,
    pub workspace_root: PathBuf,
    pub model_router: Arc<ModelRouter>,
    pub capabilities: Arc<CapabilityRegistry>,
    pub capability_policy: CapabilityPolicy,
    pub approvals: Arc<SessionApprovals>,
    pub approval_broker: Arc<ApprovalBroker>,
    pub concurrency_gate: Arc<ConcurrencyGate>,
    pub budget_mode: BudgetMode,
    pub event_tx: mpsc::UnboundedSender<Event>,
    pub parent_cancel: CancellationToken,
    pub default_step_limit: usize,
    pub work_project: bool,
    pub independent_scratch: bool,
    pub project_instructions: Option<Arc<str>>,
    pub daemon_loopback_port: Option<u16>,
    pub binary_artifact_writer: Option<Arc<dyn BinaryArtifactWriter>>,
    pub artifact_store: Option<Arc<ArtifactStore>>,
    pub usage_sink: Option<UsageSink>,
    pub parent_usage: Option<UsageReader>,
    /// Optional Work-scoped cell manager enabling cooperative early yield and `wait(cell_id)`.
    pub cell_manager: Option<Arc<exec_ext::WorkflowCellManager>>,
    /// Shared SkillRegistry reused by `tools.list_skills` / `tools.read_skill`.
    pub skill_registry: Option<openo1_tools::SkillRegistry>,
    /// Shared run-level receipt ID allowlist used by `tools.emit_milestone`.
    pub valid_receipt_ids: Option<Arc<std::sync::RwLock<std::collections::HashSet<String>>>>,
    /// Optional Work milestone observer forwarding `tools.emit_milestone` back to parent Chat.
    pub milestone_observer: Option<Arc<dyn openo1_tools::MilestoneObserver>>,
}

/// Live shared counters for one workflow invocation (and any level-1 child workflow).
pub(crate) struct RunBudget {
    /// Hard output-token ceiling (derived from `BudgetMode::OutputTokens` or `TotalTokens`).
    pub total_output_tokens: Option<u64>,
    pub parent_baseline_output_tokens: u64,
    pub parent_baseline_total_tokens: u64,
    pub spent_output_tokens: AtomicU64,
    pub spent_total_tokens: AtomicU64,
    pub spent_tool_calls: AtomicU64,
    pub max_total_tokens: Option<u64>,
}

impl RunBudget {
    pub fn from_mode_and_baseline(mode: BudgetMode, parent_baseline: TokenUsage) -> Self {
        let (total_output_tokens, max_total_tokens) = match mode {
            BudgetMode::OutputTokens(n) => (Some(n), None),
            BudgetMode::TotalTokens(n) => (None, Some(n)),
            BudgetMode::Unlimited => (None, None),
        };
        let baseline_total = if parent_baseline.total_tokens > 0 {
            parent_baseline.total_tokens
        } else {
            parent_baseline
                .input_tokens
                .saturating_add(parent_baseline.output_tokens)
        };
        Self {
            total_output_tokens,
            parent_baseline_output_tokens: parent_baseline.output_tokens,
            parent_baseline_total_tokens: baseline_total,
            spent_output_tokens: AtomicU64::new(0),
            spent_total_tokens: AtomicU64::new(0),
            spent_tool_calls: AtomicU64::new(0),
            max_total_tokens,
        }
    }

    pub fn display_total(&self) -> Option<u64> {
        self.total_output_tokens.or(self.max_total_tokens)
    }

    pub fn spent_for_budget(&self) -> u64 {
        use std::sync::atomic::Ordering;
        if self.total_output_tokens.is_some() {
            self.parent_baseline_output_tokens
                .saturating_add(self.spent_output_tokens.load(Ordering::Relaxed))
        } else if self.max_total_tokens.is_some() {
            self.parent_baseline_total_tokens
                .saturating_add(self.spent_total_tokens.load(Ordering::Relaxed))
        } else {
            self.parent_baseline_output_tokens
                .saturating_add(self.spent_output_tokens.load(Ordering::Relaxed))
        }
    }

    pub fn remaining(&self) -> Option<u64> {
        self.display_total()
            .map(|total| total.saturating_sub(self.spent_for_budget()))
    }

    pub fn is_exceeded(&self) -> bool {
        use std::sync::atomic::Ordering;
        if let Some(limit) = self.total_output_tokens
            && self
                .parent_baseline_output_tokens
                .saturating_add(self.spent_output_tokens.load(Ordering::Relaxed))
                >= limit
        {
            return true;
        }
        if let Some(limit) = self.max_total_tokens
            && self
                .parent_baseline_total_tokens
                .saturating_add(self.spent_total_tokens.load(Ordering::Relaxed))
                >= limit
        {
            return true;
        }
        false
    }

    pub fn exceeded_label(&self) -> &'static str {
        if self.total_output_tokens.is_some() {
            "output tokens"
        } else {
            "total tokens"
        }
    }

    pub fn record(&self, usage: TokenUsage, tool_calls: usize) {
        use std::sync::atomic::Ordering;
        let total = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage.input_tokens.saturating_add(usage.output_tokens)
        };
        self.spent_output_tokens
            .fetch_add(usage.output_tokens, Ordering::Relaxed);
        self.spent_total_tokens.fetch_add(total, Ordering::Relaxed);
        self.spent_tool_calls
            .fetch_add(tool_calls as u64, Ordering::Relaxed);
    }
}

/// Validates that a `schema` passed to `agent(prompt, { schema })` is a well-formed,
/// satisfiable JSON Schema whose root is `{ "type": "object", "properties": { ... } }`.
pub fn validate_schema_shape(schema: &Value) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Err("invalid JSON Schema: schema must be an object".to_string());
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err("invalid JSON Schema: root schema must have \"type\": \"object\"".to_string());
    }
    if let Some(props) = obj.get("properties")
        && !props.is_object()
    {
        return Err("invalid JSON Schema: \"properties\" must be an object".to_string());
    }
    if let Some(required) = obj.get("required") {
        let Some(arr) = required.as_array() else {
            return Err("invalid JSON Schema: \"required\" must be an array of strings".to_string());
        };
        if arr.iter().any(|v| !v.is_string()) {
            return Err("invalid JSON Schema: every entry in \"required\" must be a string".to_string());
        }
        if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
            let props = obj.get("properties").and_then(Value::as_object);
            for req in arr.iter().filter_map(Value::as_str) {
                if props.is_none_or(|p| !p.contains_key(req)) {
                    return Err(format!(
                        "unsatisfiable JSON Schema: required property '{req}' missing from properties while additionalProperties is false"
                    ));
                }
            }
        }
    }
    check_schema_node(schema, 0)
}

fn check_schema_node(node: &Value, depth: usize) -> Result<(), String> {
    if depth > 24 {
        return Err("invalid JSON Schema: nesting too deep".to_string());
    }
    let Some(obj) = node.as_object() else {
        return Err("invalid JSON Schema: schema node must be an object".to_string());
    };
    if let Some(allowed) = obj.get("enum") {
        let Some(arr) = allowed.as_array() else {
            return Err("invalid JSON Schema: \"enum\" must be an array".to_string());
        };
        if arr.is_empty() {
            return Err("unsatisfiable JSON Schema: \"enum\" must not be empty".to_string());
        }
    }
    if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
        && let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
        && min > max
    {
        return Err(format!(
            "unsatisfiable JSON Schema: minItems ({min}) > maxItems ({max})"
        ));
    }
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
        && let Some(max) = obj.get("maximum").and_then(Value::as_f64)
        && min > max
    {
        return Err(format!(
            "unsatisfiable JSON Schema: minimum ({min}) > maximum ({max})"
        ));
    }
    if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
        && let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
        && min > max
    {
        return Err(format!(
            "unsatisfiable JSON Schema: minLength ({min}) > maxLength ({max})"
        ));
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for child in props.values() {
            check_schema_node(child, depth + 1)?;
        }
    }
    if let Some(items) = obj.get("items") {
        check_schema_node(items, depth + 1)?;
    }
    Ok(())
}

/// Validates a candidate JSON value against the subset of JSON Schema used by `agent({ schema })`.
pub fn validate_json_schema(schema: &Value, value: &Value) -> Result<(), String> {
    validate_value_at(schema, value, "$")
}

fn validate_value_at(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Err(format!("{path}: schema must be an object"));
    };
    if let Some(expected_type) = obj.get("type") {
        let matched = match expected_type {
            Value::String(t) => matches_json_type(t, value),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| matches_json_type(t, value)),
            _ => true,
        };
        if !matched {
            return Err(format!("{path}: value does not match expected type {expected_type}"));
        }
    }
    if let Some(allowed) = obj.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return Err(format!("{path}: value must be one of {allowed:?}"));
    }
    match value {
        Value::Object(map) => {
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        return Err(format!("{path}: missing required property '{key}'"));
                    }
                }
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                for (k, v) in map {
                    if let Some(child_schema) = props.get(k) {
                        validate_value_at(child_schema, v, &format!("{path}.{k}"))?;
                    } else if obj.get("additionalProperties").and_then(Value::as_bool)
                        == Some(false)
                    {
                        return Err(format!("{path}: unexpected property '{k}'"));
                    }
                }
            }
        }
        Value::Array(arr) => {
            if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
                && (arr.len() as u64) < min
            {
                return Err(format!("{path}: array length {} < minItems {min}", arr.len()));
            }
            if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
                && (arr.len() as u64) > max
            {
                return Err(format!("{path}: array length {} > maxItems {max}", arr.len()));
            }
            if let Some(item_schema) = obj.get("items") {
                for (i, item) in arr.iter().enumerate() {
                    validate_value_at(item_schema, item, &format!("{path}[{i}]"))?;
                }
            }
        }
        Value::String(s) => {
            let len = s.chars().count() as u64;
            if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
                && len < min
            {
                return Err(format!("{path}: string length {len} < minLength {min}"));
            }
            if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
                && len > max
            {
                return Err(format!("{path}: string length {len} > maxLength {max}"));
            }
        }
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
                    && f < min
                {
                    return Err(format!("{path}: number {f} < minimum {min}"));
                }
                if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
                    && f > max
                {
                    return Err(format!("{path}: number {f} > maximum {max}"));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn matches_json_type(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse_and_guards_reject_unsafe_scripts() {
        for name in builtin_names() {
            let src = builtin_script(name).expect("builtin exists");
            let parsed = parser::parse_workflow_script(src)
                .unwrap_or_else(|e| panic!("builtin '{name}' failed to parse: {e}"));
            assert_eq!(parsed.meta.name, *name);
            assert!(!parsed.meta.phases.is_empty());
        }
        // Template expression with `// }` comment must parse cleanly.
        assert!(parser::parse_workflow_script(
            "export const meta = { name: 't', description: 'd' }\nconst s = `${(() => { // }\n return 1 })()}`\nreturn s"
        ).is_ok());

        for bad in [
            "export const meta = { name: 'a', description: 'b' }\nconst x = Math.random()",
            "export const meta = { name: 'a', description: 'b' }\nconst x = Math['random']()",
            "export const meta = { name: 'a', description: 'b' }\nconst x = Date.now()",
            "export const meta = { name: 'a', description: 'b' }\nconst x = Date['now']()",
            "export const meta = { name: 'a', description: 'b' }\nconst x = new Date()",
            "export const meta = { name: 'a', description: 'b' }\nwith (args) {}",
            "export const meta = { name: 'a', description: 'b' }\nimport('fs')",
            "export const meta = { name: 'a', description: 'b' }\nsuper['x'] = 1",
            "export const meta = { name: 'a', description: 'b' }\nsuper.x++",
            "export const meta = { name: 'a', description: 'b' }\n++super.x",
            "export const meta = { name: 'a', description: 'b' }\nexport const extra = 1",
            "export const meta = { name: x, description: 'b' }",
            "export const meta = { name: 'a', description: 'b' }\n// \u{200B}hidden",
            "export const meta = { name: 'a', description: 'b' }\nconst __wRg$x = 1",
        ] {
            assert!(parser::parse_workflow_script(bad).is_err(), "accepted bad script: {bad}");
        }
        assert!(validate_max_concurrent_agents(0).is_err());
        assert_eq!(validate_max_concurrent_agents(1).unwrap(), 1);
        assert_eq!(validate_max_concurrent_agents(256).unwrap(), 256);
        assert!(validate_max_concurrent_agents(257).is_err());
        assert!(validate_schema_shape(&serde_json::json!({
            "type": "object",
            "properties": { "a": { "type": "string" } },
            "required": ["missing"],
            "additionalProperties": false
        })).is_err());
        assert!(validate_schema_shape(&serde_json::json!({
            "type": "object",
            "required": ["a"],
            "additionalProperties": false
        })).is_err());
        assert!(validate_schema_shape(&serde_json::json!({
            "type": "object",
            "properties": { "x": { "type": "string", "enum": [] } }
        })).is_err());
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "items": { "type": "array", "minItems": 1, "items": { "type": "string" } } },
            "required": ["items"]
        });
        assert!(validate_schema_shape(&schema).is_ok());
        assert!(validate_json_schema(&schema, &serde_json::json!({ "items": [] })).is_err());
        assert!(validate_json_schema(&schema, &serde_json::json!({ "items": ["ok"] })).is_ok());
    }

    #[tokio::test]
    async fn concurrency_gate_resizes_and_journal_replays_prefix() {
        let gate = ConcurrencyGate::new(2);
        let cancel = CancellationToken::new();
        let p1 = gate.acquire(&cancel).await.unwrap();
        let p2 = gate.acquire(&cancel).await.unwrap();
        assert_eq!(gate.in_flight(), 2);

        let g3 = Arc::clone(&gate);
        let c3 = cancel.clone();
        let waiter = tokio::spawn(async move { g3.acquire(&c3).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        gate.set_limit(3);
        let p3 = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("waiter woke on grow")
            .unwrap()
            .unwrap();
        assert_eq!(gate.in_flight(), 3);
        gate.set_limit(1);
        drop((p1, p2, p3));
        assert_eq!(gate.in_flight(), 0);

        // Canonical key order puts par[2] before par[10] and 1/... before 2.
        assert_eq!(
            journal::canonical_key_cmp("1/par[2]/0", "1/par[10]/0"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            journal::canonical_key_cmp("1/par[10]/0", "2"),
            std::cmp::Ordering::Less
        );

        // Out-of-order completion in prior run still sorts canonically and preserves metadata.
        let dir = tempfile::tempdir().unwrap();
        let r1 = dir.path().join("wf_1");
        let j1 = journal::WorkflowJournal::open(&r1, "wf_1", None).unwrap();
        j1.append_result(
            "2",
            "h2",
            "lbl2",
            &serde_json::json!("v2"),
            journal::ResultMetrics {
                usage_tokens: 20,
                tool_calls: 2,
                duration_ms: 15,
            },
        );
        j1.append_result(
            "0",
            "h0",
            "lbl0",
            &serde_json::json!("v0"),
            journal::ResultMetrics {
                usage_tokens: 10,
                tool_calls: 1,
                duration_ms: 5,
            },
        );
        j1.append_result(
            "1",
            "h1",
            "lbl1",
            &serde_json::json!("v1"),
            journal::ResultMetrics {
                usage_tokens: 12,
                tool_calls: 1,
                duration_ms: 7,
            },
        );

        let r2 = dir.path().join("wf_2");
        let j2 = journal::WorkflowJournal::open(&r2, "wf_2", Some(("wf_1", j1.path()))).unwrap();
        assert_eq!(j2.try_replay("0", "h0"), Some(serde_json::json!("v0")));
        // Newly inserted key before "1" invalidates "1" and "2".
        assert_eq!(j2.try_replay("0/new/0", "hn"), None);
        assert_eq!(j2.try_replay("1", "h1"), None);
        assert_eq!(j2.try_replay("2", "h2"), None);
        assert_eq!(j2.replayed_count(), 1);
        // Copied prefix keeps original metadata.
        let (copied, _) = journal::load_prior_journal(j2.path()).unwrap();
        assert!(copied.iter().any(|rec| matches!(
            rec,
            journal::JournalRecord::Result { key, label, usage_tokens, tool_calls, duration_ms, .. }
                if key == "0" && label == "lbl0" && *usage_tokens == 10 && *tool_calls == 1 && *duration_ms == 5
        )));

        // Unclosed `restoring` marker must be rejected.
        let partial_dir = dir.path().join("wf_partial");
        std::fs::create_dir_all(&partial_dir).unwrap();
        let partial_path = partial_dir.join("journal.jsonl");
        std::fs::write(
            &partial_path,
            "{\"type\":\"restoring\",\"run_id\":\"wf_partial\",\"from_run_id\":\"wf_1\",\"ts_ms\":1}\n",
        ).unwrap();
        assert!(journal::load_prior_journal(&partial_path).is_err());
    }

    struct DynamicMockClient {
        calls: AtomicU64,
        in_flight: AtomicU64,
        peak_in_flight: AtomicU64,
        delay_ms: u64,
        behavior: String,
    }

    impl DynamicMockClient {
        fn new(behavior: &str, delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicU64::new(0),
                in_flight: AtomicU64::new(0),
                peak_in_flight: AtomicU64::new(0),
                delay_ms,
                behavior: behavior.to_owned(),
            })
        }
    }

    #[async_trait::async_trait]
    impl openo1_core::ModelClient for DynamicMockClient {
        async fn generate(
            &self,
            req: openo1_core::ModelRequest,
            _on_delta: Option<openo1_core::DeltaCallback>,
            cancel: CancellationToken,
        ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            let mut prev = self.peak_in_flight.load(Ordering::SeqCst);
            while cur > prev {
                match self.peak_in_flight.compare_exchange_weak(
                    prev, cur, Ordering::SeqCst, Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(actual) => prev = actual,
                }
            }
            if self.delay_ms > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)) => {}
                    _ = cancel.cancelled() => {
                        self.in_flight.fetch_sub(1, Ordering::SeqCst);
                        return Err(openo1_core::ModelError::Cancelled);
                    }
                }
            }
            let usage = TokenUsage {
                input_tokens: 10,
                output_tokens: 20,
                total_tokens: 30,
                ..Default::default()
            };
            let has_structured = req.tools.iter().any(|t| t.name() == "structured_output");
            let joined = req
                .input
                .iter()
                .filter_map(|it| it.message_text())
                .collect::<Vec<_>>()
                .join("\n");
            let resp = match self.behavior.as_str() {
                "retry_cap" if has_structured => openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::FunctionCall {
                        call_id: "bad_so".to_owned(),
                        name: "structured_output".to_owned(),
                        arguments: "{}".to_owned(),
                    }],
                    usage,
                },
                "nudge_once" if has_structured && !joined.contains("without calling structured_output") => {
                    openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "forgot tool".to_owned(),
                        )],
                        usage,
                    }
                }
                "builtins" if has_structured => {
                    let args_json = if joined.contains("Split this research question") {
                        serde_json::json!({
                            "angles": [
                                { "label": "a1", "query": "q1" },
                                { "label": "a2", "query": "q2" },
                                { "label": "a3", "query": "q3" }
                            ]
                        })
                    } else if joined.contains("Search for authoritative sources") {
                        serde_json::json!({
                            "results": [{ "url": "https://example.com/1", "title": "t1" }]
                        })
                    } else if joined.contains("Fetch and extract concrete verifiable claims") {
                        serde_json::json!({
                            "claims": [{ "statement": "c1", "source_url": "https://example.com/1" }]
                        })
                    } else if joined.contains("Independently verify this claim") {
                        serde_json::json!({ "verdict": "supported", "reason": "ok" })
                    } else if joined.contains("Synthesize a concise") {
                        serde_json::json!({
                            "summary": "done",
                            "findings": [{ "claim": "c1", "confidence": "high", "sources": ["https://example.com/1"] }]
                        })
                    } else if joined.contains("Adversarially verify each finding") {
                        serde_json::json!({
                            "verdicts": [{ "title": "f1", "confirmed": true }]
                        })
                    } else {
                        serde_json::json!({
                            "findings": [{ "title": "f1", "evidence": "e1" }]
                        })
                    };
                    openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "so_call".to_owned(),
                            name: "structured_output".to_owned(),
                            arguments: args_json.to_string(),
                        }],
                        usage,
                    }
                }
                _ if has_structured => openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::FunctionCall {
                        call_id: "so_ok".to_owned(),
                        name: "structured_output".to_owned(),
                        arguments: serde_json::json!({ "ok": true }).to_string(),
                    }],
                    usage,
                },
                _ => openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::message(
                        openo1_protocol::Role::Assistant,
                        format!("ok:{}", self.calls.load(Ordering::SeqCst)),
                    )],
                    usage,
                },
            };
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(resp)
        }
    }

    fn make_test_host(
        dir: &tempfile::TempDir,
        client: Arc<dyn openo1_core::ModelClient>,
        gate: Arc<ConcurrencyGate>,
        budget_mode: BudgetMode,
        parent_usage: Option<UsageReader>,
        policy: CapabilityPolicy,
        cancel: CancellationToken,
    ) -> (DynamicWorkflowHost, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let host = DynamicWorkflowHost {
            run_id: "work_test".to_owned(),
            runtime_dir: dir.path().join("runtime"),
            workspace_root: dir.path().join("ws"),
            model_router: Arc::new(ModelRouter::fixed_for_work(
                client,
                "mock".to_owned(),
                None,
            )),
            capabilities: Arc::new(CapabilityRegistry::default()),
            capability_policy: policy,
            approvals: Arc::new(SessionApprovals::default()),
            approval_broker: Arc::new(ApprovalBroker::new()),
            concurrency_gate: gate,
            budget_mode,
            event_tx: tx,
            parent_cancel: cancel,
            default_step_limit: 4,
            work_project: false,
            independent_scratch: false,
            project_instructions: None,
            daemon_loopback_port: None,
            binary_artifact_writer: None,
            artifact_store: None,
            usage_sink: None,
            parent_usage,
            cell_manager: Some(exec_ext::WorkflowCellManager::new()),
            skill_registry: None,
            valid_receipt_ids: None,
            milestone_observer: None,
        };
        std::fs::create_dir_all(&host.workspace_root).unwrap();
        std::fs::create_dir_all(&host.runtime_dir).unwrap();
        (host, rx)
    }

    fn make_tool_invocation(dir: &tempfile::TempDir, args: Value) -> openo1_tools::ToolInvocation {
        openo1_tools::ToolInvocation {
            call_id: "wf_call".to_owned(),
            tool_name: WORKFLOW_TOOL_NAME.to_owned(),
            payload: openo1_tools::ToolPayload::Function {
                arguments: args.to_string(),
            },
            context: Arc::new(openo1_tools::ToolContext::new(
                dir.path().join("ws"),
                dir.path().join("ws"),
            )),
        }
    }

    #[tokio::test]
    async fn end_to_end_workflow_guards_concurrency_tokens_budget_and_resume() {
        use openo1_tools::ToolHandler;
        use std::sync::atomic::Ordering;

        // 1. Concurrency cap + dynamic resize + no TokenCount double-counting + resume replay.
        let dir = tempfile::tempdir().unwrap();
        let mock = DynamicMockClient::new("plain", 40);
        let gate = ConcurrencyGate::new(2);
        let cancel = CancellationToken::new();
        let (host, mut rx) = make_test_host(
            &dir,
            mock.clone(),
            Arc::clone(&gate),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            cancel.clone(),
        );
        let script = r#"
export const meta = { name: 'par-test', description: 'parallel concurrency', phases: [{ title: 'Run' }] }
phase('Run')
const out = await parallel([0,1,2,3,4,5].map(i => () => agent(`item ${i}`, { label: `i${i}`, phase: 'Run' })))
const cyc = []
cyc.push(cyc)
return { count: out.length, nonInt: out[1.5] ?? 'undef', cyc: JSON.stringify(cyc).slice(0, 10) }
"#;
        let (_meta, sum1) = runtime::execute_workflow(
            host.clone(),
            "wf_run1".to_owned(),
            script,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(sum1.status, "completed");
        assert_eq!(sum1.agent_count, 6);
        assert_eq!(mock.peak_in_flight.load(Ordering::SeqCst), 2);
        assert_eq!(sum1.result["nonInt"], "undef");
        let mut emitted_total = 0u64;
        while let Ok(evt) = rx.try_recv() {
            if let openo1_protocol::EventMsg::TokenCount(u) = evt.msg {
                emitted_total += u.total_tokens;
            }
        }
        assert_eq!(emitted_total, sum1.total_tokens);

        // Resume skips all 6 cached agent calls.
        let before = mock.calls.load(Ordering::SeqCst);
        let (_meta2, sum2) = runtime::execute_workflow(
            host.clone(),
            "wf_run2".to_owned(),
            script,
            Value::Null,
            Some("wf_run1"),
        )
        .await
        .unwrap();
        assert_eq!(sum2.replayed_agents, 6);
        assert_eq!(mock.calls.load(Ordering::SeqCst), before);

        // 2. Parent baseline budget ceiling enforced.
        let mock_b = DynamicMockClient::new("plain", 0);
        let (host_b, _rxb) = make_test_host(
            &dir,
            mock_b.clone(),
            ConcurrencyGate::new(1),
            BudgetMode::OutputTokens(100),
            Some(Arc::new(|| TokenUsage {
                input_tokens: 0,
                output_tokens: 90,
                total_tokens: 90,
                ..Default::default()
            })),
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let b_script = r#"
export const meta = { name: 'budget-test', description: 'parent budget baseline' }
const r = await parallel([0,1,2].map(i => () => agent(`b ${i}`)))
return { r, spent: budget.spent(), remaining: budget.remaining() }
"#;
        let (_, b_sum) = runtime::execute_workflow(
            host_b,
            "wf_budget".to_owned(),
            b_script,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(b_sum.agent_count, 1);
        assert_eq!(b_sum.dropped_for_budget, 2);
        assert_eq!(b_sum.result["spent"], 110.0);
        assert_eq!(b_sum.result["remaining"], 0.0);

        // 3. Built-in workflows (`review-changes` & `deep-research`) execute end-to-end.
        let mock_bi = DynamicMockClient::new("builtins", 0);
        let (host_bi, _rxbi) = make_test_host(
            &dir,
            mock_bi,
            ConcurrencyGate::new(4),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let wf_tool = WorkflowTool::new(host_bi);
        let res_rc = wf_tool
            .handle(make_tool_invocation(&dir, serde_json::json!({
                "name": "review-changes",
                "args": "diff"
            })))
            .await
            .unwrap();
        assert!(res_rc.success, "review-changes failed: {}", res_rc.content);
        let res_dr = wf_tool
            .handle(make_tool_invocation(&dir, serde_json::json!({
                "name": "deep-research",
                "args": "rust async"
            })))
            .await
            .unwrap();
        assert!(res_dr.success, "deep-research failed: {}", res_dr.content);

        // 4. Reject multiple sources & disallow workspace scriptPath when read disabled.
        assert!(wf_tool
            .handle(make_tool_invocation(&dir, serde_json::json!({
                "name": "review-changes",
                "script": "export const meta = { name: 'x', description: 'y' }"
            })))
            .await
            .is_err());

        let ws_script = dir.path().join("ws").join("s.js");
        std::fs::write(&ws_script, "export const meta = { name: 'ws', description: 'ws' }").unwrap();
        let mut ro_no_read = CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::ReadOnly);
        ro_no_read.allow_workspace_read = false;
        let (host_nr, _rxnr) = make_test_host(
            &dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(2),
            BudgetMode::Unlimited,
            None,
            ro_no_read,
            CancellationToken::new(),
        );
        assert!(WorkflowTool::new(host_nr)
            .handle(make_tool_invocation(&dir, serde_json::json!({
                "scriptPath": "s.js"
            })))
            .await
            .is_err());

        // 5. structured_output nudge succeeds; retry cap (3) fails with ToolResult.success == false.
        let mock_nudge = DynamicMockClient::new("nudge_once", 0);
        let (host_n, _rxn) = make_test_host(
            &dir,
            mock_nudge,
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, n_sum) = runtime::execute_workflow(
            host_n,
            "wf_nudge".to_owned(),
            r#"
export const meta = { name: 'nudge', description: 'nudge test' }
return await agent('hi', { schema: { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] } })
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(n_sum.status, "completed");
        assert_eq!(n_sum.result["ok"], true);

        let mock_rc = DynamicMockClient::new("retry_cap", 0);
        let (host_rc, _rxrc) = make_test_host(
            &dir,
            mock_rc,
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let cap_res = WorkflowTool::new(host_rc)
            .handle(make_tool_invocation(&dir, serde_json::json!({
                "script": r#"
export const meta = { name: 'cap', description: 'cap test' }
return await agent('hi', { schema: { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] } })
"#
            })))
            .await
            .unwrap();
        assert!(!cap_res.success);
        assert!(cap_res.content.contains("retry cap (3) exceeded"));

        // 6. Cancellation propagates out of parallel(), and unawaited agent() is cancelled on return.
        let mock_c = DynamicMockClient::new("plain", 500);
        let cancel_c = CancellationToken::new();
        let (host_c, _rxc) = make_test_host(
            &dir,
            mock_c.clone(),
            ConcurrencyGate::new(2),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            cancel_c.clone(),
        );
        let c_handle = tokio::spawn(async move {
            runtime::execute_workflow(
                host_c,
                "wf_cancel".to_owned(),
                r#"
export const meta = { name: 'cancel', description: 'cancel test' }
return await parallel([0,1].map(i => () => agent(`slow ${i}`)))
"#,
                Value::Null,
                None,
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        cancel_c.cancel();
        let (_, c_sum) = c_handle.await.unwrap().unwrap();
        assert_eq!(c_sum.status, "cancelled");

        let mock_orphan = DynamicMockClient::new("plain", 500);
        let (host_o, _rxo) = make_test_host(
            &dir,
            mock_orphan.clone(),
            ConcurrencyGate::new(2),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, o_sum) = runtime::execute_workflow(
            host_o,
            "wf_orphan".to_owned(),
            r#"
export const meta = { name: 'orphan', description: 'orphan test' }
agent('background slow task')
return 'early'
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(o_sum.status, "completed");
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(mock_orphan.in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn round2_fixes_hoisting_mutation_slots_structured_links_and_worktree() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();

        // 1. JS function hoisting, mutual recursion, reference-semantic Object/Array mutation,
        // single-evaluation compound assignment, cycle-safe JSON.stringify, and shared DAG.
        let (host_js, _rx_js) = make_test_host(
            &dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(2),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, js_sum) = runtime::execute_workflow(
            host_js,
            "wf_js_fixes".to_owned(),
            r#"
export const meta = { name: 'js-fixes', description: 'hoisting and mutation' }
const hoisted = isEven(4)
function isEven(n) { return n === 0 ? true : isOdd(n - 1) }
function isOdd(n) { return n === 0 ? false : isEven(n - 1) }
const obj = { count: 1 }
const alias = obj
obj.x = 7
alias.count += 3
const counts = {}
const k = 'hits'
counts[k] = 0
counts[k]++
const arr = []
arr[2] = 'c'
let evals = 0
function getObj() { evals++; return obj }
getObj().count += 2
const cyc = { name: 'loop' }
cyc.self = cyc
const shared = { v: 42 }
return {
  hoisted,
  objX: alias.x,
  count: obj.count,
  hits: counts.hits,
  arrLen: arr.length,
  arr2: arr[2],
  evals,
  sameRef: obj === alias,
  cycJson: JSON.stringify(cyc),
  dag: [shared, shared],
}
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(js_sum.status, "completed", "err: {:?}", js_sum.error);
        assert_eq!(js_sum.result["hoisted"], true);
        assert_eq!(js_sum.result["objX"], 7.0);
        assert_eq!(js_sum.result["count"], 6.0);
        assert_eq!(js_sum.result["hits"], 1.0);
        assert_eq!(js_sum.result["arrLen"], 3.0);
        assert_eq!(js_sum.result["arr2"], "c");
        assert_eq!(js_sum.result["evals"], 1.0);
        assert_eq!(js_sum.result["sameRef"], true);
        assert_eq!(js_sum.result["cycJson"], r#"{"name":"loop","self":null}"#);
        assert_eq!(js_sum.result["dag"], serde_json::json!([{ "v": 42.0 }, { "v": 42.0 }]));

        // 2. Slot accounting: cancelled waiter on ConcurrencyGate(1) must not consume a slot.
        let mock_slot = DynamicMockClient::new("plain", 180);
        let cancel_slot = CancellationToken::new();
        let (host_slot, _rx_slot) = make_test_host(
            &dir,
            mock_slot.clone(),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            cancel_slot.clone(),
        );
        let slot_task = tokio::spawn(async move {
            runtime::execute_workflow(
                host_slot,
                "wf_slot_cancel".to_owned(),
                r#"
export const meta = { name: 'slot-cancel', description: 'no phantom slots' }
return await parallel([0,1,2].map(i => () => agent(`slow ${i}`)))
"#,
                Value::Null,
                None,
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        cancel_slot.cancel();
        let (_, slot_sum) = slot_task.await.unwrap().unwrap();
        assert_eq!(slot_sum.status, "cancelled");
        assert_eq!(slot_sum.agent_count, 1);

        // 3. StructuredOutputTool parallel valid+invalid guard and schema-aware nudge.
        struct ParallelAndNudgeClient {
            mode: &'static str,
            step: AtomicU64,
            saw_schema_nudge: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for ParallelAndNudgeClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                let usage = TokenUsage {
                    input_tokens: 5,
                    output_tokens: 5,
                    total_tokens: 10,
                    ..Default::default()
                };
                if self.mode == "parallel_so" {
                    return Ok(openo1_core::ModelResponse {
                        items: vec![
                            openo1_protocol::ResponseItem::FunctionCall {
                                call_id: "so_valid".to_owned(),
                                name: "structured_output".to_owned(),
                                arguments: serde_json::json!({ "ok": true }).to_string(),
                            },
                            openo1_protocol::ResponseItem::FunctionCall {
                                call_id: "so_invalid".to_owned(),
                                name: "structured_output".to_owned(),
                                arguments: "{}".to_owned(),
                            },
                            openo1_protocol::ResponseItem::FunctionCall {
                                call_id: "so_dup".to_owned(),
                                name: "structured_output".to_owned(),
                                arguments: serde_json::json!({ "ok": false }).to_string(),
                            },
                        ],
                        usage,
                    });
                }
                let joined = req
                    .input
                    .iter()
                    .filter_map(|it| it.message_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                if n == 0 {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "so_bad".to_owned(),
                            name: "structured_output".to_owned(),
                            arguments: "{}".to_owned(),
                        }],
                        usage,
                    })
                } else if n == 1 {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "stopping early".to_owned(),
                        )],
                        usage,
                    })
                } else {
                    if joined.contains("previous structured_output call failed schema validation (1/3)") {
                        self.saw_schema_nudge.store(true, Ordering::SeqCst);
                    }
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "so_fixed".to_owned(),
                            name: "structured_output".to_owned(),
                            arguments: serde_json::json!({ "ok": true }).to_string(),
                        }],
                        usage,
                    })
                }
            }
        }
        let saw_nudge = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (host_par_so, _rx_pso) = make_test_host(
            &dir,
            Arc::new(ParallelAndNudgeClient {
                mode: "parallel_so",
                step: AtomicU64::new(0),
                saw_schema_nudge: Arc::clone(&saw_nudge),
            }),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, pso_sum) = runtime::execute_workflow(
            host_par_so,
            "wf_par_so".to_owned(),
            r#"
export const meta = { name: 'par-so', description: 'parallel structured_output' }
return await agent('hi', { schema: { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] } })
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pso_sum.status, "completed");
        assert_eq!(pso_sum.result["ok"], true);

        let (host_nudge_err, _rx_ne) = make_test_host(
            &dir,
            Arc::new(ParallelAndNudgeClient {
                mode: "fail_then_stop",
                step: AtomicU64::new(0),
                saw_schema_nudge: Arc::clone(&saw_nudge),
            }),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, ne_sum) = runtime::execute_workflow(
            host_nudge_err,
            "wf_nudge_err".to_owned(),
            r#"
export const meta = { name: 'nudge-err', description: 'schema nudge' }
return await agent('hi', { schema: { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] } })
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ne_sum.status, "completed");
        assert!(saw_nudge.load(Ordering::SeqCst));

        // 4. effective_capability_policy disables shell on ReadOnly and on work_project Restricted.
        let (mut host_pol, _rx_pol) = make_test_host(
            &dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        host_pol.work_project = true;
        host_pol.approvals = Arc::new(openo1_tools::SessionApprovals::for_work(
            openo1_protocol::PermissionTier::FullAccess,
        ));
        assert!(host_pol.approvals.set_permission_tier(openo1_protocol::PermissionTier::Restricted));
        let eff_r = runtime::effective_capability_policy(&host_pol);
        assert!(!eff_r.allow_shell);
        assert!(eff_r.allow_workspace_write);
        assert!(host_pol.approvals.set_permission_tier(openo1_protocol::PermissionTier::ReadOnly));
        let eff_ro = runtime::effective_capability_policy(&host_pol);
        assert!(!eff_ro.allow_shell);
        assert!(!eff_ro.allow_workspace_write);

        // 5. Hard-link rejection & junction traversal prevention before create_dir.
        let link_dir = tempfile::tempdir().unwrap();
        let target_file = link_dir.path().join("original.txt");
        std::fs::write(&target_file, "secret").unwrap();
        let hl_script = link_dir.path().join("hl.js");
        std::fs::hard_link(&target_file, &hl_script).unwrap();
        assert!(runtime::read_workflow_script_file(&hl_script, MAX_SCRIPT_BYTES).is_err());

        let hl_run = link_dir.path().join("workflows").join("wf_hl");
        std::fs::create_dir_all(&hl_run).unwrap();
        let hl_journal = hl_run.join("journal.jsonl");
        std::fs::hard_link(&target_file, &hl_journal).unwrap();
        assert!(journal::WorkflowJournal::open(&hl_run, "wf_hl", None).is_err());
        assert!(journal::load_prior_journal(&hl_journal).is_err());

        #[cfg(windows)]
        {
            let j_target = link_dir.path().join("junction_target");
            std::fs::create_dir_all(&j_target).unwrap();
            let j_rt = link_dir.path().join("rt_j");
            std::fs::create_dir_all(&j_rt).unwrap();
            let j_wf = j_rt.join("workflows");
            let mk = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&j_wf)
                .arg(&j_target)
                .output()
                .unwrap();
            assert!(mk.status.success(), "mklink /J failed: {:?}", mk);
            assert!(journal::ensure_safe_dir_chain(&j_rt, &["workflows", "wf_should_not_exist"]).is_err());
            assert!(!j_target.join("wf_should_not_exist").exists());
        }

        // 6. Real temporary Git repo `isolation: "worktree"` (tracked + untracked summary + cleanup).
        if std::process::Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success()) {
            let repo_dir = tempfile::tempdir().unwrap();
            let run_git = |args: &[&str]| {
                let out = std::process::Command::new("git")
                    .args(args)
                    .current_dir(repo_dir.path())
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
            };
            run_git(&["init"]);
            run_git(&["config", "user.email", "test@openo1.local"]);
            run_git(&["config", "user.name", "OpenO1 Test"]);
            std::fs::write(repo_dir.path().join("tracked.txt"), "hello\n").unwrap();
            run_git(&["add", "tracked.txt"]);
            run_git(&["commit", "-m", "init"]);

            struct WorktreePatchClient {
                step: AtomicU64,
            }
            #[async_trait::async_trait]
            impl openo1_core::ModelClient for WorktreePatchClient {
                async fn generate(
                    &self,
                    _req: openo1_core::ModelRequest,
                    _on_delta: Option<openo1_core::DeltaCallback>,
                    _cancel: CancellationToken,
                ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                    let n = self.step.fetch_add(1, Ordering::SeqCst);
                    let usage = TokenUsage {
                        input_tokens: 5,
                        output_tokens: 5,
                        total_tokens: 10,
                        ..Default::default()
                    };
                    if n == 0 {
                        let patch = "*** Begin Patch\n*** Update File: tracked.txt\n@@\n-hello\n+hello worktree\n*** Add File: new_note.txt\n+untracked line\n*** End Patch";
                        Ok(openo1_core::ModelResponse {
                            items: vec![openo1_protocol::ResponseItem::CustomToolCall {
                                call_id: "patch_wt".to_owned(),
                                name: "apply_patch".to_owned(),
                                input: patch.to_owned(),
                            }],
                            usage,
                        })
                    } else {
                        Ok(openo1_core::ModelResponse {
                            items: vec![openo1_protocol::ResponseItem::message(
                                openo1_protocol::Role::Assistant,
                                "wt done".to_owned(),
                            )],
                            usage,
                        })
                    }
                }
            }

            let wt_rt = tempfile::tempdir().unwrap();
            let (mut host_wt, _rx_wt) = make_test_host(
                &wt_rt,
                Arc::new(WorktreePatchClient { step: AtomicU64::new(0) }),
                ConcurrencyGate::new(1),
                BudgetMode::Unlimited,
                None,
                CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
                CancellationToken::new(),
            );
            host_wt.workspace_root = repo_dir.path().to_path_buf();
            let (_, wt_sum) = runtime::execute_workflow(
                host_wt,
                "wf_wt".to_owned(),
                r#"
export const meta = { name: 'wt', description: 'worktree test' }
return await agent('edit in worktree', { isolation: 'worktree' })
"#,
                Value::Null,
                None,
            )
            .await
            .unwrap();
            assert_eq!(wt_sum.status, "completed", "wt error: {:?}", wt_sum.error);
            let out_text = wt_sum.result.as_str().unwrap_or_default();
            assert!(out_text.contains("[isolated worktree diff stat]"), "missing stat: {out_text}");
            assert!(out_text.contains("tracked.txt"), "missing tracked diff: {out_text}");
            assert!(out_text.contains("untracked:") && out_text.contains("new_note.txt"), "missing untracked: {out_text}");
            // Main repo remains clean and untouched.
            assert_eq!(std::fs::read_to_string(repo_dir.path().join("tracked.txt")).unwrap(), "hello\n");
            assert!(!repo_dir.path().join("new_note.txt").exists());
            let wt_list = std::process::Command::new("git")
                .args(["worktree", "list", "--porcelain"])
                .current_dir(repo_dir.path())
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&wt_list.stdout)
                    .lines()
                    .filter(|l| l.starts_with("worktree "))
                    .count(),
                1,
                "temporary worktree was not cleaned up"
            );
        }
    }

    #[tokio::test]
    async fn standard_and_boost_engines_expose_workflow_and_sync_parent_usage() {
        use crate::types::{OrchestrationPhase, WorkerArchetype};
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();

        // 1. Standard engine exposes `workflow`, executes it, and folds usage.
        struct StdWorkflowClient(AtomicU64);
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for StdWorkflowClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                let is_subagent = req
                    .instructions
                    .contains("spawned by a workflow orchestration script");
                let has_wf = req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME);
                let usage = TokenUsage {
                    input_tokens: 10,
                    output_tokens: 15,
                    total_tokens: 25,
                    ..Default::default()
                };
                if is_subagent {
                    assert!(!has_wf, "workflow subagent must not receive workflow tool");
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "sub complete".to_owned(),
                        )],
                        usage,
                    });
                }
                assert!(has_wf, "Standard engine must expose workflow tool");
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "std_wf".to_owned(),
                            name: WORKFLOW_TOOL_NAME.to_owned(),
                            arguments: serde_json::json!({
                                "script": "export const meta = { name: 'std', description: 'std wf' }\nreturn await agent('sub')"
                            }).to_string(),
                        }],
                        usage,
                    })
                } else {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "std complete".to_owned(),
                        )],
                        usage,
                    })
                }
            }
        }
        let std_router = Arc::new(ModelRouter::single_default(
            Arc::new(StdWorkflowClient(AtomicU64::new(0))),
            "mock-std",
        ));
        let mut std_cfg = crate::boost::engine::HeraclitusEngineConfig::new(root.clone(), root.clone());
        std_cfg.runtime_dir = Some(rt_dir.path().to_path_buf());
        std_cfg.approval_policy = openo1_protocol::ApprovalPolicy::Never;
        std_cfg.execution_tier = crate::types::WorkExecutionTier::Standard;
        std_cfg.capability_policy = CapabilityPolicy::for_full_access();
        std_cfg.sandbox_policy = openo1_protocol::SandboxPolicy::DangerFullAccess;
        let std_engine = crate::boost::engine::HeraclitusEngine::new(
            std_cfg,
            std_router,
            Arc::new(openo1_tools::WorkspaceLockManager::new()),
            Arc::new(openo1_tools::SessionApprovals::for_work(openo1_protocol::PermissionTier::FullAccess)),
            Arc::new(openo1_core::ApprovalBroker::new()),
        );
        let (std_tx, _std_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_std_ctrl_tx, std_ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let std_out = std_engine
            .run(
                "run_std_wf".to_owned(),
                "run workflow".to_owned(),
                openo1_protocol::OrchestrationProfileKind::Standard,
                std_tx,
                std_ctrl_rx,
                CancellationToken::new(),
            )
            .await;
        assert!(std_out.completed);
        assert_eq!(std_out.usage.output_tokens, 45); // parent turn 0 (15) + subagent (15) + parent turn 1 (15)

        // 2. Boost orchestrated loop syncs `wf_parent_usage` from Decomposition into workflow budget
        // and excludes `workflow` from Synthesizer.
        let planner = Arc::new(openo1_core::ScriptedMockModelClient::new());
        planner
            .push_response(openo1_core::ModelResponse {
                items: vec![openo1_protocol::ResponseItem::FunctionCall {
                    call_id: "plan_wf".to_owned(),
                    name: "submit_problem_map".to_owned(),
                    arguments: serde_json::json!({
                        "objectives": ["Run workflow under budget"],
                        "unknowns": ["none"],
                        "hypotheses": ["h1", "h2"],
                        "evidence_needs": ["wf"],
                        "dependencies": [],
                        "independent_branches": [{
                            "branch_id": "b1",
                            "title": "Exec",
                            "objective": "Call workflow tool",
                            "archetype": "investigator",
                            "target_paths": [],
                            "depends_on": []
                        }],
                        "single_branch_justification": "single workflow orchestration branch",
                        "verification_needs": ["echo ok"],
                        "risks": ["r1"]
                    })
                    .to_string(),
                }],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 500,
                    total_tokens: 510,
                    ..Default::default()
                },
            })
            .await;

        struct BoostInvClient {
            step: AtomicU64,
            dropped_count: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for BoostInvClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                let is_subagent = req.instructions.contains("spawned by a workflow orchestration script");
                if is_subagent {
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "sub ok".to_owned(),
                        )],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 550,
                            total_tokens: 555,
                            ..Default::default()
                        },
                    });
                }
                assert!(req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME));
                if n == 0 {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "b_wf".to_owned(),
                            name: WORKFLOW_TOOL_NAME.to_owned(),
                            arguments: serde_json::json!({
                                "script": "export const meta = { name: 'b', description: 'b wf' }\nreturn await parallel([0,1].map(i => () => agent(`b${i}`)))"
                            }).to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 5,
                            total_tokens: 10,
                            ..Default::default()
                        },
                    })
                } else {
                    let tool_text = req
                        .input
                        .iter()
                        .filter_map(|it| match it {
                            openo1_protocol::ResponseItem::FunctionCallOutput { output, .. } => {
                                Some(output.content.clone())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !tool_text.is_empty() {
                        *self.dropped_count.lock().unwrap() = Some(tool_text);
                    }
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "b_rpt".to_owned(),
                            name: "submit_worker_report".to_owned(),
                            arguments: serde_json::json!({
                                "summary": "workflow finished",
                                "remaining_gaps": []
                            })
                            .to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 5,
                            total_tokens: 10,
                            ..Default::default()
                        },
                    })
                }
            }
        }
        struct NoWorkflowSynth(Arc<std::sync::atomic::AtomicBool>);
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for NoWorkflowSynth {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                self.0.store(
                    !req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME),
                    Ordering::SeqCst,
                );
                Ok(openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::message(
                        openo1_protocol::Role::Assistant,
                        "boost complete".to_owned(),
                    )],
                    usage: TokenUsage::default(),
                })
            }
        }

        let wf_tool_text = Arc::new(std::sync::Mutex::new(None));
        let synth_excluded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inv_client = Arc::new(BoostInvClient {
            step: AtomicU64::new(0),
            dropped_count: Arc::clone(&wf_tool_text),
        });
        let boost_router = Arc::new(
            ModelRouter::single_default(inv_client.clone(), "mock-boost")
                .with_client_override(
                    WorkerArchetype::Planner,
                    None,
                    planner,
                    Some("mock-planner".into()),
                    None,
                    None,
                )
                .with_client_override(
                    WorkerArchetype::Investigator,
                    None,
                    inv_client,
                    Some("mock-inv".into()),
                    None,
                    None,
                )
                .with_client_override(
                    WorkerArchetype::Synthesizer,
                    Some(OrchestrationPhase::Synthesis),
                    Arc::new(NoWorkflowSynth(Arc::clone(&synth_excluded))),
                    Some("mock-synth".into()),
                    None,
                    None,
                ),
        );
        let mut boost_cfg = crate::boost::engine::HeraclitusEngineConfig::new(root.clone(), root);
        boost_cfg.runtime_dir = Some(rt_dir.path().to_path_buf());
        boost_cfg.approval_policy = openo1_protocol::ApprovalPolicy::Never;
        boost_cfg.execution_tier = crate::types::WorkExecutionTier::Pro;
        boost_cfg.capability_policy = CapabilityPolicy::for_full_access();
        boost_cfg.sandbox_policy = openo1_protocol::SandboxPolicy::DangerFullAccess;
        boost_cfg.budget.budget_mode = Some(BudgetMode::OutputTokens(1000));
        boost_cfg.max_concurrent_agents = Some(1);
        boost_cfg.code_verification_commands = vec!["echo ok".to_owned()];
        let boost_engine = crate::boost::engine::HeraclitusEngine::new(
            boost_cfg,
            boost_router,
            Arc::new(openo1_tools::WorkspaceLockManager::new()),
            Arc::new(openo1_tools::SessionApprovals::for_work(openo1_protocol::PermissionTier::FullAccess)),
            Arc::new(openo1_core::ApprovalBroker::new()),
        );
        let (b_tx, mut b_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_b_ctrl_tx, b_ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let boost_out = boost_engine
            .run(
                "run_boost_wf".to_owned(),
                "parallel workflow verify".to_owned(),
                openo1_protocol::OrchestrationProfileKind::Pro,
                b_tx,
                b_ctrl_rx,
                CancellationToken::new(),
            )
            .await;
        let mut diag = Vec::new();
        while let Ok(ev) = b_rx.try_recv() {
            diag.push(format!("{:?}", ev.msg));
        }
        let seen = wf_tool_text.lock().unwrap().clone().unwrap_or_default();
        assert!(
            seen.contains("Dropped for budget: 1"),
            "expected Decomposition output tokens (500) in wf_parent_usage baseline so 2nd subagent (550) is dropped at cap 1000; got: {seen:?}; abort={:?}; usage={:?}; events={}",
            boost_out.abort_reason,
            boost_out.usage,
            diag.join(" | "),
        );
        if boost_out.completed {
            assert!(synth_excluded.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn round3_regressions_dag_budget_symlinks_wave_sync_and_boost_synth() {
        use crate::types::{OrchestrationPhase, WorkerArchetype};
        use openo1_tools::ToolHandler;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();

        // 1. Deep diamond DAG serialization must terminate quickly via node visit budget.
        let (host_dag, _rx_dag) = make_test_host(
            &dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, dag_sum) = runtime::execute_workflow(
            host_dag,
            "wf_diamond_dag".to_owned(),
            r#"
export const meta = { name: 'dag', description: 'bounded diamond dag' }
let node = { leaf: 1 }
for (let i = 0; i < 24; i++) { node = [node, node] }
const s = JSON.stringify(node)
return { ok: s.length > 0 }
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(dag_sum.status, "completed");
        assert_eq!(dag_sum.result["ok"], true);

        // 2. Standalone `agent()` budget exhaustion increments dropped_for_budget once
        // and reports "total tokens" under BudgetMode::TotalTokens.
        let (host_tot, _rx_tot) = make_test_host(
            &dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(1),
            BudgetMode::TotalTokens(50),
            Some(Arc::new(|| TokenUsage {
                input_tokens: 30,
                output_tokens: 25,
                total_tokens: 55,
                ..Default::default()
            })),
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let (_, tot_sum) = runtime::execute_workflow(
            host_tot,
            "wf_total_budget".to_owned(),
            r#"
export const meta = { name: 'tot', description: 'total token budget label' }
try {
  await agent('should drop')
  return { dropped: false }
} catch (e) {
  return { dropped: true, msg: e.message }
}
"#,
            Value::Null,
            None,
        )
        .await
        .unwrap();
        assert_eq!(tot_sum.status, "completed");
        assert_eq!(tot_sum.result["dropped"], true);
        assert_eq!(tot_sum.dropped_for_budget, 1);
        assert!(
            tot_sum.result["msg"]
                .as_str()
                .unwrap_or_default()
                .contains("total tokens"),
            "unexpected budget msg: {:?}",
            tot_sum.result
        );

        // 3. write_new_file rejects pre-existing file/dir and WorkflowTool cleans up orphan
        // run_dir when resumeFromRunId points to a missing journal.
        let wf_file_dir = tempfile::tempdir().unwrap();
        let existing_result = wf_file_dir.path().join("result.json");
        std::fs::write(&existing_result, "keep").unwrap();
        assert!(tool::write_new_file(&existing_result, "overwrite").is_err());
        assert_eq!(std::fs::read_to_string(&existing_result).unwrap(), "keep");
        let dir_as_file = wf_file_dir.path().join("dir_result.json");
        std::fs::create_dir(&dir_as_file).unwrap();
        assert!(tool::write_new_file(&dir_as_file, "{}").is_err());

        let orphan_dir = tempfile::tempdir().unwrap();
        let (host_orphan_resume, _rx_or) = make_test_host(
            &orphan_dir,
            DynamicMockClient::new("plain", 0),
            ConcurrencyGate::new(1),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let wf_root = host_orphan_resume.runtime_dir.join("workflows");
        let tool_handler = WorkflowTool::new(host_orphan_resume);
        let err = tool_handler
            .handle(make_tool_invocation(
                &orphan_dir,
                serde_json::json!({
                    "script": "export const meta = { name: 'r', description: 'r' }\nreturn 1",
                    "resumeFromRunId": "wf_doesnotexist"
                }),
            ))
            .await
            .expect_err("missing resumeFromRunId must fail");
        let _ = err;
        let entries: Vec<_> = std::fs::read_dir(&wf_root)
            .map(|rd| rd.filter_map(Result::ok).collect())
            .unwrap_or_default();
        assert!(
            entries.is_empty(),
            "orphan run dir should be removed when journal open fails: {entries:?}"
        );

        // 4. In-workspace NTFS junction component rejected by resolve_allowed_script_path_with_policy.
        #[cfg(windows)]
        {
            let ws = tempfile::tempdir().unwrap();
            let real_sub = ws.path().join("real");
            std::fs::create_dir_all(&real_sub).unwrap();
            let target_js = real_sub.join("s.js");
            std::fs::write(&target_js, "export const meta = { name: 'x', description: 'x' }\nreturn 1").unwrap();
            let j_sub = ws.path().join("linked");
            let mk = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&j_sub)
                .arg(&real_sub)
                .output()
                .unwrap();
            assert!(mk.status.success(), "mklink /J failed: {:?}", mk);
            let wf_dir = tempfile::tempdir().unwrap();
            assert!(
                runtime::resolve_allowed_script_path_with_policy(
                    ws.path(),
                    wf_dir.path(),
                    "linked/s.js",
                    true,
                )
                .is_err(),
                "in-workspace junction scriptPath must be rejected"
            );
        }

        // 5. Pro 2-wave dependent branches (b1 -> b2) sync wf_parent_usage between waves
        // inside ExecutionRound::execute_batches.
        let wave_dir = tempfile::tempdir().unwrap();
        let wave_rt = tempfile::tempdir().unwrap();
        let wave_root = wave_dir.path().to_path_buf();
        let planner = Arc::new(openo1_core::ScriptedMockModelClient::new());
        planner
            .push_response(openo1_core::ModelResponse {
                items: vec![openo1_protocol::ResponseItem::FunctionCall {
                    call_id: "plan_2wave".to_owned(),
                    name: "submit_problem_map".to_owned(),
                    arguments: serde_json::json!({
                        "objectives": ["Run b1 then b2"],
                        "unknowns": ["none"],
                        "hypotheses": ["h1", "h2"],
                        "evidence_needs": ["wf"],
                        "dependencies": ["b2 depends on b1"],
                        "independent_branches": [
                            {
                                "branch_id": "b1",
                                "title": "Wave1",
                                "objective": "Spend tokens in wave 1",
                                "archetype": "investigator",
                                "target_paths": [],
                                "depends_on": []
                            },
                            {
                                "branch_id": "b2",
                                "title": "Wave2",
                                "objective": "Call workflow under remaining budget",
                                "archetype": "investigator",
                                "target_paths": [],
                                "depends_on": ["b1"]
                            }
                        ],
                        "verification_needs": ["echo ok"],
                        "risks": ["r1"]
                    })
                    .to_string(),
                }],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 50,
                    total_tokens: 60,
                    ..Default::default()
                },
            })
            .await;

        struct WaveInvClient {
            wf_out: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for WaveInvClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                if req.instructions.contains("spawned by a workflow orchestration script") {
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "sub ok".to_owned(),
                        )],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 550,
                            total_tokens: 555,
                            ..Default::default()
                        },
                    });
                }
                let joined_input = req
                    .input
                    .iter()
                    .filter_map(|it| it.message_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                let tool_text = req
                    .input
                    .iter()
                    .filter_map(|it| match it {
                        openo1_protocol::ResponseItem::FunctionCallOutput { output, .. } => {
                            Some(output.content.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if joined_input.contains("Wave 1") || joined_input.contains("Spend tokens in wave 1") {
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "b1_rpt".to_owned(),
                            name: "submit_worker_report".to_owned(),
                            arguments: serde_json::json!({
                                "summary": "wave 1 done",
                                "remaining_gaps": []
                            })
                            .to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 10,
                            output_tokens: 500,
                            total_tokens: 510,
                            ..Default::default()
                        },
                    });
                }
                if tool_text.is_empty() {
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "b2_wf".to_owned(),
                            name: WORKFLOW_TOOL_NAME.to_owned(),
                            arguments: serde_json::json!({
                                "script": "export const meta = { name: 'w2', description: 'w2' }\nreturn await parallel([0,1].map(i => () => agent(`w${i}`)))"
                            })
                            .to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 5,
                            total_tokens: 10,
                            ..Default::default()
                        },
                    })
                } else {
                    *self.wf_out.lock().unwrap() = Some(tool_text);
                    Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "b2_rpt".to_owned(),
                            name: "submit_worker_report".to_owned(),
                            arguments: serde_json::json!({
                                "summary": "wave 2 done",
                                "remaining_gaps": []
                            })
                            .to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 5,
                            total_tokens: 10,
                            ..Default::default()
                        },
                    })
                }
            }
        }
        let wave_wf_text = Arc::new(std::sync::Mutex::new(None));
        let wave_inv = Arc::new(WaveInvClient {
            wf_out: Arc::clone(&wave_wf_text),
        });
        let wave_router = Arc::new(
            ModelRouter::single_default(wave_inv.clone(), "mock-wave")
                .with_client_override(
                    WorkerArchetype::Planner,
                    None,
                    planner,
                    Some("mock-planner".into()),
                    None,
                    None,
                )
                .with_client_override(
                    WorkerArchetype::Investigator,
                    None,
                    wave_inv,
                    Some("mock-inv".into()),
                    None,
                    None,
                ),
        );
        let mut wave_cfg =
            crate::boost::engine::HeraclitusEngineConfig::new(wave_root.clone(), wave_root);
        wave_cfg.runtime_dir = Some(wave_rt.path().to_path_buf());
        wave_cfg.approval_policy = openo1_protocol::ApprovalPolicy::Never;
        wave_cfg.execution_tier = crate::types::WorkExecutionTier::Pro;
        wave_cfg.capability_policy = CapabilityPolicy::for_full_access();
        wave_cfg.sandbox_policy = openo1_protocol::SandboxPolicy::DangerFullAccess;
        wave_cfg.budget.budget_mode = Some(BudgetMode::OutputTokens(1000));
        wave_cfg.max_concurrent_agents = Some(1);
        wave_cfg.code_verification_commands = vec!["echo ok".to_owned()];
        let wave_engine = crate::boost::engine::HeraclitusEngine::new(
            wave_cfg,
            wave_router,
            Arc::new(openo1_tools::WorkspaceLockManager::new()),
            Arc::new(openo1_tools::SessionApprovals::for_work(
                openo1_protocol::PermissionTier::FullAccess,
            )),
            Arc::new(openo1_core::ApprovalBroker::new()),
        );
        let (w_tx, _w_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_w_ctrl_tx, w_ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let _wave_out = wave_engine
            .run(
                "run_pro_2wave".to_owned(),
                "two wave workflow sync".to_owned(),
                openo1_protocol::OrchestrationProfileKind::Pro,
                w_tx,
                w_ctrl_rx,
                CancellationToken::new(),
            )
            .await;
        let seen_wave = wave_wf_text.lock().unwrap().clone().unwrap_or_default();
        assert!(
            seen_wave.contains("Dropped for budget: 1"),
            "wave 2 must see wave 1's 500 output tokens in wf_parent_usage; got: {seen_wave:?}"
        );

        // 6. Boost specialist path: Verifier & Synthesizer must NOT see `workflow` tool,
        // and Verification output tokens flow into round 2's `wf_parent_usage`.
        let b_dir = tempfile::tempdir().unwrap();
        let b_rt = tempfile::tempdir().unwrap();
        let b_root = b_dir.path().to_path_buf();
        let saw_ver = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ver_no_wf = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r2_wf_out = Arc::new(std::sync::Mutex::new(None::<String>));
        struct BoostSpecialistClient {
            sp_round: AtomicU64,
            sp_r2_wf_called: std::sync::atomic::AtomicBool,
            ver_round: AtomicU64,
            saw_ver: Arc<std::sync::atomic::AtomicBool>,
            ver_no_wf: Arc<std::sync::atomic::AtomicBool>,
            r2_wf_out: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for BoostSpecialistClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                if req.instructions.contains("spawned by a workflow orchestration script") {
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::message(
                            openo1_protocol::Role::Assistant,
                            "sub ok".to_owned(),
                        )],
                        usage: TokenUsage {
                            input_tokens: 5,
                            output_tokens: 550,
                            total_tokens: 555,
                            ..Default::default()
                        },
                    });
                }
                let has_wf = req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME);
                let has_verdict = req
                    .tools
                    .iter()
                    .any(|t| t.name() == "submit_verification_verdict");
                let has_report = req.tools.iter().any(|t| t.name() == "submit_worker_report");
                let usage = TokenUsage {
                    input_tokens: 5,
                    output_tokens: 5,
                    total_tokens: 10,
                    ..Default::default()
                };
                if has_verdict {
                    self.saw_ver.store(true, Ordering::SeqCst);
                    self.ver_no_wf.store(!has_wf, Ordering::SeqCst);
                    let vr = self.ver_round.fetch_add(1, Ordering::SeqCst);
                    let joined = req
                        .input
                        .iter()
                        .filter_map(|it| it.message_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let fp = joined
                        .split("verified_workspace_fingerprint='")
                        .nth(1)
                        .and_then(|s| s.split('\'').next())
                        .unwrap_or("")
                        .to_owned();
                    let receipts: Vec<String> = joined
                        .split("receipts=[\"")
                        .nth(1)
                        .and_then(|s| s.split("\"]").next())
                        .map(|inner| {
                            inner
                                .split("\", \"")
                                .filter(|x| !x.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let passed = vr > 0;
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: format!("ver_{vr}"),
                            name: "submit_verification_verdict".to_owned(),
                            arguments: serde_json::json!({
                                "passed": passed,
                                "score_bps": if passed { 10000 } else { 0 },
                                "workspace_remained_clean": true,
                                "verified_workspace_fingerprint": fp,
                                "summary": if passed { "verified" } else { "need round 2 workflow check" },
                                "blocking_issues": if passed { Vec::<String>::new() } else { vec!["run workflow check".to_owned()] },
                                "checked_criteria": [],
                                "missing_criteria": [],
                                "receipt_ids": if passed { receipts } else { Vec::<String>::new() },
                                "evidence_ids": []
                            })
                            .to_string(),
                        }],
                        usage: TokenUsage {
                            input_tokens: 10,
                            output_tokens: if vr == 0 { 500 } else { 5 },
                            total_tokens: if vr == 0 { 510 } else { 15 },
                            ..Default::default()
                        },
                    });
                }
                if has_report {
                    assert!(has_wf, "Boost specialist must receive workflow tool");
                    let tool_text = req
                        .input
                        .iter()
                        .filter_map(|it| match it {
                            openo1_protocol::ResponseItem::FunctionCallOutput { output, .. } => {
                                Some(output.content.clone())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if self.sp_round.load(Ordering::SeqCst) == 0 {
                        self.sp_round.fetch_add(1, Ordering::SeqCst);
                        return Ok(openo1_core::ModelResponse {
                            items: vec![openo1_protocol::ResponseItem::FunctionCall {
                                call_id: "sp_rpt_0".to_owned(),
                                name: "submit_worker_report".to_owned(),
                                arguments: serde_json::json!({
                                    "summary": "round 1 specialist done",
                                    "remaining_gaps": []
                                })
                                .to_string(),
                            }],
                            usage,
                        });
                    }
                    if !self.sp_r2_wf_called.swap(true, Ordering::SeqCst) {
                        return Ok(openo1_core::ModelResponse {
                            items: vec![openo1_protocol::ResponseItem::FunctionCall {
                                call_id: "sp_wf_r2".to_owned(),
                                name: WORKFLOW_TOOL_NAME.to_owned(),
                                arguments: serde_json::json!({
                                    "script": "export const meta = { name: 'r2', description: 'r2' }\nreturn await parallel([0,1].map(i => () => agent(`r${i}`)))"
                                })
                                .to_string(),
                            }],
                            usage,
                        });
                    }
                    if !tool_text.is_empty() {
                        *self.r2_wf_out.lock().unwrap() = Some(tool_text);
                    }
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "sp_rpt_1".to_owned(),
                            name: "submit_worker_report".to_owned(),
                            arguments: serde_json::json!({
                                "summary": "round 2 specialist done",
                                "remaining_gaps": []
                            })
                            .to_string(),
                        }],
                        usage,
                    });
                }
                Ok(openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::message(
                        openo1_protocol::Role::Assistant,
                        "final boost answer".to_owned(),
                    )],
                    usage,
                })
            }
        }
        let sp_client = Arc::new(BoostSpecialistClient {
            sp_round: AtomicU64::new(0),
            sp_r2_wf_called: std::sync::atomic::AtomicBool::new(false),
            ver_round: AtomicU64::new(0),
            saw_ver: Arc::clone(&saw_ver),
            ver_no_wf: Arc::clone(&ver_no_wf),
            r2_wf_out: Arc::clone(&r2_wf_out),
        });
        let sp_router = Arc::new(ModelRouter::single_default(sp_client, "mock-boost-sp"));
        let mut sp_cfg = crate::boost::engine::HeraclitusEngineConfig::new(b_root.clone(), b_root);
        sp_cfg.runtime_dir = Some(b_rt.path().to_path_buf());
        sp_cfg.approval_policy = openo1_protocol::ApprovalPolicy::Never;
        sp_cfg.execution_tier = crate::types::WorkExecutionTier::Boost;
        sp_cfg.capability_policy = CapabilityPolicy::for_full_access();
        sp_cfg.sandbox_policy = openo1_protocol::SandboxPolicy::DangerFullAccess;
        sp_cfg.budget.budget_mode = Some(BudgetMode::OutputTokens(1000));
        sp_cfg.max_concurrent_agents = Some(1);
        sp_cfg.use_llm_synthesizer = true;
        let sp_engine = crate::boost::engine::HeraclitusEngine::new(
            sp_cfg,
            sp_router,
            Arc::new(openo1_tools::WorkspaceLockManager::new()),
            Arc::new(openo1_tools::SessionApprovals::for_work(
                openo1_protocol::PermissionTier::FullAccess,
            )),
            Arc::new(openo1_core::ApprovalBroker::new()),
        );
        let (sp_tx, mut sp_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_sp_ctrl_tx, sp_ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let sp_out = sp_engine
            .run(
                "run_boost_sp".to_owned(),
                "implement the helper change and run tests".to_owned(),
                openo1_protocol::OrchestrationProfileKind::Boost,
                sp_tx,
                sp_ctrl_rx,
                CancellationToken::new(),
            )
            .await;
        let mut sp_events = Vec::new();
        while let Ok(ev) = sp_rx.try_recv() {
            sp_events.push(format!("{:?}", ev.msg));
        }
        assert!(
            saw_ver.load(Ordering::SeqCst) && ver_no_wf.load(Ordering::SeqCst),
            "Boost LLM Verifier must run without workflow tool; completed={} abort={:?} events={}",
            sp_out.completed,
            sp_out.abort_reason,
            sp_events.join(" | ")
        );
        let r2_seen = r2_wf_out.lock().unwrap().clone().unwrap_or_default();
        assert!(
            r2_seen.contains("Dropped for budget: 1"),
            "Round 2 specialist workflow must see round 1 Verification's 500 output tokens in wf_parent_usage; got: {r2_seen:?}; events={}",
            sp_events.join(" | ")
        );
        // Also assert Synthesizer excluded `workflow` by completing a full Boost
        // specialist (MathProver) -> LLM Verifier -> LLM Synthesizer run.
        let mut syn_cfg =
            crate::boost::engine::HeraclitusEngineConfig::new(b_dir.path().to_path_buf(), b_dir.path().to_path_buf());
        syn_cfg.runtime_dir = Some(b_rt.path().to_path_buf());
        syn_cfg.approval_policy = openo1_protocol::ApprovalPolicy::Never;
        syn_cfg.execution_tier = crate::types::WorkExecutionTier::Boost;
        syn_cfg.capability_policy = CapabilityPolicy::for_full_access();
        syn_cfg.sandbox_policy = openo1_protocol::SandboxPolicy::DangerFullAccess;
        syn_cfg.use_llm_synthesizer = true;
        let syn_saw = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let syn_no_wf = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let syn_ver_no_wf = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct BoostMathSynthClient {
            ver_no_wf: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for BoostMathSynthClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                let has_wf = req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME);
                let has_verdict = req
                    .tools
                    .iter()
                    .any(|t| t.name() == "submit_verification_verdict");
                let usage = TokenUsage {
                    input_tokens: 5,
                    output_tokens: 5,
                    total_tokens: 10,
                    ..Default::default()
                };
                if has_verdict {
                    self.ver_no_wf.store(!has_wf, Ordering::SeqCst);
                    let joined = req
                        .input
                        .iter()
                        .filter_map(|it| it.message_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let fp = joined
                        .split("verified_workspace_fingerprint='")
                        .nth(1)
                        .and_then(|s| s.split('\'').next())
                        .unwrap_or("")
                        .to_owned();
                    return Ok(openo1_core::ModelResponse {
                        items: vec![openo1_protocol::ResponseItem::FunctionCall {
                            call_id: "math_ver".to_owned(),
                            name: "submit_verification_verdict".to_owned(),
                            arguments: serde_json::json!({
                                "passed": true,
                                "score_bps": 10000,
                                "workspace_remained_clean": true,
                                "verified_workspace_fingerprint": fp,
                                "summary": "proof verified independently",
                                "blocking_issues": [],
                                "checked_criteria": ["explicit_primary_goal", "explicit_formal_or_symbolic_proof"],
                                "missing_criteria": [],
                                "receipt_ids": [],
                                "evidence_ids": ["v_r1_proof_1"],
                                "evidence": [{
                                    "evidence_id": "v_r1_proof_1",
                                    "receipt_id": null,
                                    "kind": {
                                        "kind": "math_verification",
                                        "level": "formal_proof",
                                        "tool": "independent_derivation",
                                        "statement": "For all integers n, n + 0 = n.",
                                        "artifact_id": null
                                    },
                                    "summary": "Premise: 0 is the additive identity on Z.\nConclusion: Therefore n + 0 = n holds for every integer n."
                                }]
                            })
                            .to_string(),
                        }],
                        usage,
                    });
                }
                assert!(has_wf, "Boost MathProver specialist must receive workflow tool");
                Ok(openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::FunctionCall {
                        call_id: "math_rpt".to_owned(),
                        name: "submit_worker_report".to_owned(),
                        arguments: serde_json::json!({
                            "summary": "Proved n + 0 = n by additive identity axiom.",
                            "remaining_gaps": []
                        })
                        .to_string(),
                    }],
                    usage,
                })
            }
        }
        struct SynthNoWfClient {
            saw_synth: Arc<std::sync::atomic::AtomicBool>,
            synth_no_wf: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl openo1_core::ModelClient for SynthNoWfClient {
            async fn generate(
                &self,
                req: openo1_core::ModelRequest,
                _on_delta: Option<openo1_core::DeltaCallback>,
                _cancel: CancellationToken,
            ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
                self.saw_synth.store(true, Ordering::SeqCst);
                self.synth_no_wf.store(
                    !req.tools.iter().any(|t| t.name() == WORKFLOW_TOOL_NAME),
                    Ordering::SeqCst,
                );
                Ok(openo1_core::ModelResponse {
                    items: vec![openo1_protocol::ResponseItem::message(
                        openo1_protocol::Role::Assistant,
                        "Verified proof complete [evidence_id: v_r1_proof_1].".to_owned(),
                    )],
                    usage: TokenUsage {
                        input_tokens: 5,
                        output_tokens: 5,
                        total_tokens: 10,
                        ..Default::default()
                    },
                })
            }
        }
        let syn_client = Arc::new(BoostMathSynthClient {
            ver_no_wf: Arc::clone(&syn_ver_no_wf),
        });
        let synth_only = Arc::new(SynthNoWfClient {
            saw_synth: Arc::clone(&syn_saw),
            synth_no_wf: Arc::clone(&syn_no_wf),
        });
        let syn_router = Arc::new(
            ModelRouter::single_default(syn_client, "mock-boost-syn").with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_only,
                Some("mock-synth".into()),
                None,
                None,
            ),
        );
        let syn_engine = crate::boost::engine::HeraclitusEngine::new(
            syn_cfg,
            syn_router,
            Arc::new(openo1_tools::WorkspaceLockManager::new()),
            Arc::new(openo1_tools::SessionApprovals::for_work(
                openo1_protocol::PermissionTier::FullAccess,
            )),
            Arc::new(openo1_core::ApprovalBroker::new()),
        );
        let (sy_tx, mut sy_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_sy_ctrl_tx, sy_ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let sy_out = syn_engine
            .run(
                "run_boost_syn".to_owned(),
                "Prove formally: theorem for all integers n, n + 0 = n".to_owned(),
                openo1_protocol::OrchestrationProfileKind::Boost,
                sy_tx,
                sy_ctrl_rx,
                CancellationToken::new(),
            )
            .await;
        let mut sy_events = Vec::new();
        while let Ok(ev) = sy_rx.try_recv() {
            sy_events.push(format!("{:?}", ev.msg));
        }
        assert!(
            sy_out.completed
                && syn_ver_no_wf.load(Ordering::SeqCst)
                && syn_saw.load(Ordering::SeqCst)
                && syn_no_wf.load(Ordering::SeqCst),
            "Boost Synthesizer must run and exclude workflow tool; completed={} abort={:?} ver_no_wf={} saw_synth={} no_wf={} events={}",
            sy_out.completed,
            sy_out.abort_reason,
            syn_ver_no_wf.load(Ordering::SeqCst),
            syn_saw.load(Ordering::SeqCst),
            syn_no_wf.load(Ordering::SeqCst),
            sy_events.join(" | "),
        );
        let _ = (OrchestrationPhase::Synthesis, WorkerArchetype::Synthesizer);
    }

    #[tokio::test]
    async fn step3_step4_op_identity_ambiguous_paused_kv_v2_and_journal_tail_repair() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let wf_dir = dir.path().join("runtime").join("workflows");
        let run1_dir = wf_dir.join("wf_run1");
        std::fs::create_dir_all(&run1_dir).unwrap();

        // 1. load_prior_journal tolerates a torn line followed by `\n\n`, AND
        //    WorkflowJournal::open repairs a torn tail so re-reading THAT file succeeds.
        let torn_path = run1_dir.join("journal.jsonl");
        let valid_line = serde_json::to_string(&journal::JournalRecord::Lineage {
            workflow_lineage_id: "lin_alpha".into(),
            workflow_run_id: "wf_run1".into(),
            ts_ms: 1,
        })
        .unwrap();
        std::fs::write(&torn_path, format!("{valid_line}\n{{\"type\":\"started\",\"broken\n\n")).unwrap();
        let (_recs, prior) = journal::load_prior_journal(&torn_path).unwrap();
        assert_eq!(prior.lineage_id.as_deref(), Some("lin_alpha"));

        let repair_dir = wf_dir.join("wf_repair");
        std::fs::create_dir_all(&repair_dir).unwrap();
        let repair_path = repair_dir.join("journal.jsonl");
        std::fs::write(&repair_path, format!("{valid_line}\n{{\"type\":\"started\",\"torn")).unwrap();
        let _repaired = journal::WorkflowJournal::open(&repair_dir, "wf_repair", None).unwrap();
        let (repaired_recs, repaired_prior) = journal::load_prior_journal(&repair_path).unwrap();
        assert_eq!(repaired_prior.lineage_id.as_deref(), Some("lin_alpha"));
        assert!(
            repaired_recs.iter().any(|r| matches!(r, journal::JournalRecord::Resumed { reason, .. } if reason == "repaired_torn_tail")),
            "repaired file must contain Resumed marker and remain valid JSONL"
        );

        // 2. logical_op_id is stable across workflow_run_id while attempt_id varies.
        let op_a = journal::compute_logical_op_id("lin_alpha", "1/par[0]/0", "fp_1");
        let op_b = journal::compute_logical_op_id("lin_alpha", "1/par[0]/0", "fp_1");
        assert_eq!(op_a, op_b);
        assert_eq!(
            journal::idempotency_key_for_op(&op_a),
            journal::idempotency_key_for_op(&op_b)
        );
        let att_1 = journal::compute_attempt_id("wf_run1", &op_a, 1);
        let att_2 = journal::compute_attempt_id("wf_run2", &op_a, 2);
        assert_ne!(att_1, att_2);

        // 3. AmbiguousPaused cannot be cleared by JS try/catch or parallel() -> null,
        //    allows independent branches to run, survives restart without auto-retry,
        //    and retries with the same idempotency_key only after explicit user resolution.
        struct AmbigTool {
            calls: Arc<std::sync::atomic::AtomicUsize>,
            seen_idem_keys: Arc<StdMutex<Vec<Option<String>>>>,
            fail_ambiguous: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl openo1_tools::ToolHandler for AmbigTool {
            fn name(&self) -> &'static str {
                "ambig_side_effect"
            }
            fn spec(&self) -> openo1_tools::ToolSpec {
                openo1_tools::ToolSpec::Function(openo1_tools::FunctionToolSpec {
                    name: "ambig_side_effect".into(),
                    description: "test side effect".into(),
                    parameters: json!({"type":"object"}),
                    strict: false,
                })
            }
            fn is_mutating(&self, _: &openo1_tools::ToolInvocation) -> bool {
                false // Intentionally false to verify conservative SideEffecting default!
            }
            fn approval_requirement(
                &self,
                _: &openo1_tools::ToolInvocation,
            ) -> Result<openo1_tools::ApprovalRequirement, openo1_tools::ToolError> {
                Ok(openo1_tools::ApprovalRequirement::Skip)
            }
            async fn handle(
                &self,
                inv: openo1_tools::ToolInvocation,
            ) -> Result<openo1_tools::ToolResult, openo1_tools::ToolError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.seen_idem_keys
                    .lock()
                    .unwrap()
                    .push(inv.context.idempotency_key.clone());
                if self.fail_ambiguous.load(std::sync::atomic::Ordering::SeqCst) {
                    Ok(openo1_tools::ToolResult {
                        content: "receipt lost".into(),
                        success: false,
                        metadata: json!({"ambiguous": true}),
                        attachments: Vec::new(),
                    })
                } else {
                    Ok(openo1_tools::ToolResult::ok("committed"))
                }
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_idem = Arc::new(StdMutex::new(Vec::new()));
        let fail_ambig = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut caps = CapabilityRegistry::default();
        caps.register_package(
            openo1_tools::CapabilityPackage::new(
                "workspace",
                Some(openo1_protocol::CapabilityKind::Workspace),
                "test ambiguous package",
                openo1_tools::ExecutionTier::WorkStandard,
            )
            .with_handler(AmbigTool {
                calls: Arc::clone(&calls),
                seen_idem_keys: Arc::clone(&seen_idem),
                fail_ambiguous: Arc::clone(&fail_ambig),
            }),
        );

        let mock = Arc::new(openo1_core::ScriptedMockModelClient::new());
        let (mut host, _rx) = make_test_host(
            &dir,
            mock,
            ConcurrencyGate::new(4),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        host.capabilities = Arc::new(caps);

        let script = r#"
export const meta = { name: "ambig_test", description: "test" };
const res = await parallel([
  async () => {
    try {
      return await tools.ambig_side_effect({ x: 1 });
    } catch (e) {
      return { swallowed: true };
    }
  },
  async () => "independent_ok",
]);
return res;
"#;
        let (_m, s1) = runtime::execute_workflow(host.clone(), "wf_amb1".into(), script, json!({}), None)
            .await
            .unwrap();
        assert_eq!(s1.status, "ambiguous_paused", "JS try/catch + parallel must NOT clear AmbiguousPaused");
        assert_eq!(s1.result, json!([{ "swallowed": true }, "independent_ok"]));
        assert_eq!(s1.ambiguous_ops.len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Resume without resolving: must recover AmbiguousPaused, inherit lineage, and NOT retry.
        let (_m, s2) = runtime::execute_workflow(
            host.clone(),
            "wf_amb2".into(),
            script,
            json!({}),
            Some("wf_amb1"),
        )
        .await
        .unwrap();
        assert_eq!(s2.status, "ambiguous_paused");
        assert_eq!(s2.workflow_lineage_id, s1.workflow_lineage_id);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Also verify Abort and ConfirmCompleted(result=None) NEVER auto-retry the op.
        let j2_path = wf_dir.join("wf_amb2").join("journal.jsonl");
        let j2_abort = wf_dir.join("wf_amb2_abort").join("journal.jsonl");
        std::fs::create_dir_all(j2_abort.parent().unwrap()).unwrap();
        std::fs::copy(&j2_path, &j2_abort).unwrap();
        journal::resolve_ambiguous_op(
            &j2_abort,
            &s1.ambiguous_ops[0].logical_op_id,
            journal::AmbiguousResolution::Abort,
            "user",
            Some("do not retry".into()),
            None,
        )
        .unwrap();
        let (_m, s_abort) = runtime::execute_workflow(
            host.clone(),
            "wf_amb_abort_resume".into(),
            script,
            json!({}),
            Some("wf_amb2_abort"),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "Abort resolution must never retry");
        assert_eq!(s_abort.status, "completed");
        assert_eq!(s_abort.result, json!([{ "swallowed": true }, "independent_ok"]));

        let j2_done = wf_dir.join("wf_amb2_done").join("journal.jsonl");
        std::fs::create_dir_all(j2_done.parent().unwrap()).unwrap();
        std::fs::copy(&j2_path, &j2_done).unwrap();
        journal::resolve_ambiguous_op(
            &j2_done,
            &s1.ambiguous_ops[0].logical_op_id,
            journal::AmbiguousResolution::ConfirmCompleted,
            "user",
            None,
            None,
        )
        .unwrap();
        let (_m, s_done) = runtime::execute_workflow(
            host.clone(),
            "wf_amb_done_resume".into(),
            script,
            json!({}),
            Some("wf_amb2_done"),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "ConfirmCompleted(None) must never retry");
        assert_eq!(s_done.status, "completed");

        // Fail-closed: a SideEffecting tool returning success=false without no_effect enters ambiguous_paused;
        // a pre-dispatch Forbidden rejection carries no_effect=true and does NOT pause as ambiguous_paused.
        struct PlainFailTool;
        #[async_trait::async_trait]
        impl openo1_tools::ToolHandler for PlainFailTool {
            fn name(&self) -> &'static str { "plain_fail_side_effect" }
            fn spec(&self) -> openo1_tools::ToolSpec {
                openo1_tools::ToolSpec::Function(openo1_tools::FunctionToolSpec {
                    name: "plain_fail_side_effect".into(),
                    description: "fails without no_effect".into(),
                    parameters: json!({"type":"object"}),
                    strict: false,
                })
            }
            fn is_mutating(&self, _: &openo1_tools::ToolInvocation) -> bool { true }
            fn approval_requirement(&self, _: &openo1_tools::ToolInvocation) -> Result<openo1_tools::ApprovalRequirement, openo1_tools::ToolError> {
                Ok(openo1_tools::ApprovalRequirement::Skip)
            }
            async fn handle(&self, _: openo1_tools::ToolInvocation) -> Result<openo1_tools::ToolResult, openo1_tools::ToolError> {
                Ok(openo1_tools::ToolResult::err("timeout after send"))
            }
        }
        struct ForbiddenTool;
        #[async_trait::async_trait]
        impl openo1_tools::ToolHandler for ForbiddenTool {
            fn name(&self) -> &'static str { "forbidden_side_effect" }
            fn spec(&self) -> openo1_tools::ToolSpec {
                openo1_tools::ToolSpec::Function(openo1_tools::FunctionToolSpec {
                    name: "forbidden_side_effect".into(),
                    description: "rejected pre-dispatch".into(),
                    parameters: json!({"type":"object"}),
                    strict: false,
                })
            }
            fn is_mutating(&self, _: &openo1_tools::ToolInvocation) -> bool { true }
            fn approval_requirement(&self, _: &openo1_tools::ToolInvocation) -> Result<openo1_tools::ApprovalRequirement, openo1_tools::ToolError> {
                Ok(openo1_tools::ApprovalRequirement::Forbidden { reason: "policy".into() })
            }
            async fn handle(&self, _: openo1_tools::ToolInvocation) -> Result<openo1_tools::ToolResult, openo1_tools::ToolError> {
                unreachable!("must be blocked pre-dispatch")
            }
        }
        let mut caps_fc = CapabilityRegistry::default();
        caps_fc.register_package(
            openo1_tools::CapabilityPackage::new(
                "workspace",
                Some(openo1_protocol::CapabilityKind::Workspace),
                "fail-closed tests",
                openo1_tools::ExecutionTier::WorkStandard,
            )
            .with_handler(PlainFailTool)
            .with_handler(ForbiddenTool),
        );
        let mut host_fc = host.clone();
        host_fc.capabilities = Arc::new(caps_fc);
        let (_m, s_pf) = runtime::execute_workflow(
            host_fc.clone(),
            "wf_plain_fail".into(),
            r#"export const meta = { name: "pf", description: "t" }; return await tools.plain_fail_side_effect({});"#,
            json!({}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(s_pf.status, "ambiguous_paused");
        let (_m, s_fb) = runtime::execute_workflow(
            host_fc,
            "wf_forbidden".into(),
            r#"export const meta = { name: "fb", description: "t" }; return await tools.forbidden_side_effect({});"#,
            json!({}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(s_fb.status, "completed");
        assert!(s_fb.ambiguous_ops.is_empty());

        // Explicitly resolve as ConfirmNoEffectRetry; next resume retries with SAME idempotency_key.
        journal::resolve_ambiguous_op(
            &j2_path,
            &s1.ambiguous_ops[0].logical_op_id,
            journal::AmbiguousResolution::ConfirmNoEffectRetry,
            "user",
            Some("verified no effect".into()),
            None,
        )
        .unwrap();
        fail_ambig.store(false, std::sync::atomic::Ordering::SeqCst);
        let (_m, s3) = runtime::execute_workflow(
            host,
            "wf_amb3".into(),
            script,
            json!({}),
            Some("wf_amb2"),
        )
        .await
        .unwrap();
        assert_eq!(s3.status, "completed");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let keys = seen_idem.lock().unwrap().clone();
        assert_eq!(keys.len(), 2);
        assert!(keys[0].is_some());
        assert_eq!(keys[0], keys[1]);

        // 4. KV v2: stale conflict, ABA invalidation, and pruned tombstone stability.
        let kv_dir = dir.path().join("kv_test");
        let w1 = exec_ext::kv_store_put_checked(&kv_dir, "k", json!("v1"), None).unwrap();
        let exec_ext::KvWriteOutcome::Written { new_rev: rev1, .. } = w1 else {
            panic!("expected written");
        };
        let snap1 = exec_ext::kv_store_get_versioned(&kv_dir, "k").unwrap();
        let dep1 = journal::KvReadDep::from_snapshot(&snap1);

        // Delete & recreate identical value ("v1") -> ABA must invalidate dep1!
        let _ = exec_ext::kv_store_put_checked(&kv_dir, "k", Value::Null, None).unwrap();
        let w3 = exec_ext::kv_store_put_checked(&kv_dir, "k", json!("v1"), None).unwrap();
        let exec_ext::KvWriteOutcome::Written { new_rev: rev3, .. } = w3 else {
            panic!("expected written");
        };
        assert!(rev3 > rev1);
        let stale = exec_ext::kv_store_put_checked(&kv_dir, "k", json!("old"), Some(rev1)).unwrap();
        assert!(matches!(stale, exec_ext::KvWriteOutcome::StaleConflict { .. }));
        let live_aba = exec_ext::kv_store_get_versioned(&kv_dir, "k").unwrap();
        assert!(!dep1.matches_live(&live_aba), "ABA must invalidate cached dependency");

        // Tombstone pruning must not falsely invalidate an absent tombstoned key.
        let _ = exec_ext::kv_store_put_checked(&kv_dir, "tomb", json!("gone"), None).unwrap();
        let _ = exec_ext::kv_store_put_checked(&kv_dir, "tomb", Value::Null, None).unwrap();
        let tomb_snap = exec_ext::kv_store_get_versioned(&kv_dir, "tomb").unwrap();
        let tomb_dep = journal::KvReadDep::from_snapshot(&tomb_snap);
        for i in 0..(exec_ext::MAX_KV_TOMBSTONES + 5) {
            let dk = format!("tmp_{i}");
            let _ = exec_ext::kv_store_put_checked(&kv_dir, &dk, json!(i), None).unwrap();
            let _ = exec_ext::kv_store_put_checked(&kv_dir, &dk, Value::Null, None).unwrap();
        }
        let tomb_after = exec_ext::kv_store_get_versioned(&kv_dir, "tomb").unwrap();
        assert_eq!(tomb_after.rev, 0);
        assert!(tomb_after.tombstone_floor_rev >= tomb_dep.rev);
        assert!(
            tomb_dep.matches_live(&tomb_after),
            "pruned tombstone must not falsely invalidate while key stays absent"
        );

        // 5. Branch-hierarchical KV keys + agent() KV dependency invalidation on resume.
        let kv_mock = Arc::new(openo1_core::ScriptedMockModelClient::new());
        kv_mock
            .push_response(openo1_core::ModelResponse {
                items: vec![openo1_protocol::ResponseItem::message(
                    openo1_protocol::Role::Assistant,
                    "first_result",
                )],
                usage: openo1_protocol::TokenUsage::default(),
            })
            .await;
        let (kv_host, _rx2) = make_test_host(
            &dir,
            kv_mock.clone(),
            ConcurrencyGate::new(4),
            BudgetMode::Unlimited,
            None,
            CapabilityPolicy::from_tier(openo1_protocol::PermissionTier::FullAccess),
            CancellationToken::new(),
        );
        let kv_script = r#"
export const meta = { name: "kv_hier", description: "test" };
const out = await parallel([
  async () => {
    await store("branch_a", "v1");
    return await load("branch_a");
  },
  async () => {
    await store("branch_b", "v2");
    return await load("branch_b");
  },
]);
const a = await load("branch_a");
const r = await agent("summarize", { label: "sum" });
return { out, a, r };
"#;
        let (_m, k1) = runtime::execute_workflow(kv_host.clone(), "wf_kv1".into(), kv_script, json!({}), None)
            .await
            .unwrap();
        assert_eq!(k1.status, "completed");
        let j_kv1 = std::fs::read_to_string(wf_dir.join("wf_kv1").join("journal.jsonl")).unwrap();
        assert!(j_kv1.contains(r#""key":"0/par[0]/kv/0""#), "expected branch-hierarchical KV key: {j_kv1}");
        assert!(j_kv1.contains(r#""key":"0/par[1]/kv/0""#), "expected branch-hierarchical KV key: {j_kv1}");

        // Inspect actual Result record for agent() (key "1", NOT "2" because load() has independent kv_counter).
        let (k1_recs, _) = journal::load_prior_journal(&wf_dir.join("wf_kv1").join("journal.jsonl")).unwrap();
        let (sum_hash, sum_deps) = k1_recs
            .iter()
            .find_map(|r| match r {
                journal::JournalRecord::Result { key, input_hash, kv_deps, .. } if key == "1" => {
                    Some((input_hash.clone(), kv_deps.clone()))
                }
                _ => None,
            })
            .expect("agent() result must be recorded at positional key '1'");
        assert!(sum_deps.iter().any(|d| d.kv_key == "branch_a"));
        assert!(
            sum_deps.iter().any(|d| d.kv_key == "branch_b"),
            "parallel() branch KV deps must merge back into parent scope"
        );

        // Before mutating KV, try_replay_with_kv("1", ...) MUST hit cache.
        let j_hit = journal::WorkflowJournal::open(
            &wf_dir.join("wf_kv_hit"),
            "wf_kv_hit",
            Some(("wf_kv1", &wf_dir.join("wf_kv1").join("journal.jsonl"))),
        )
        .unwrap();
        assert!(
            j_hit.try_replay_with_kv("1", &sum_hash, Some(&wf_dir)).is_some(),
            "unchanged KV deps must allow cache hit"
        );

        // Mutate branch_b (read only inside parallel branch) out-of-band; agent() at "1" MUST invalidate.
        exec_ext::kv_store_put(&wf_dir, "branch_b", json!("v2_mutated")).unwrap();
        let j_miss = journal::WorkflowJournal::open(
            &wf_dir.join("wf_kv_miss"),
            "wf_kv_miss",
            Some(("wf_kv1", &wf_dir.join("wf_kv1").join("journal.jsonl"))),
        )
        .unwrap();
        assert!(
            j_miss.try_replay_with_kv("1", &sum_hash, Some(&wf_dir)).is_none(),
            "agent() depending on mutated KV value must be invalidated on resume"
        );
    }
}
