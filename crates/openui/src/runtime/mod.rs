//! Pure synchronous OpenUI runtime state machine (zero `tokio`, zero DB, zero UI).
//!
//! Provides:
//! - [`Profile`]: static host safety policy (defaults to `read_only`).
//! - [`StateStore`]: reactive `$state` values with JSON snapshot/hydration.
//! - [`QueryManager`]: canonicalized, LRU-bounded query cache + pending request queue.
//! - [`validate_open_url`]: strict `http:`/`https:` scheme + daemon loopback SSRF guard.
//! - [`OpenUiRuntimeDoc`]: unified document facade pairing `StreamParser`, `DagEvaluator`,
//!   `StateStore`, `QueryManager`, and deduplicated diagnostics.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::eval::builtins::{CollationHook, DefaultCollator};
use crate::eval::dag::{DagEvaluator, PatchSet};
use crate::eval::validate::validate_program;
use crate::eval::validators::is_safe_http_url;
use crate::eval::value::{to_string_js, ActionVal, Val};
use crate::library::builtin::builtin_library;
use crate::library::LibrarySpec;
use crate::syntax::stream::{ParseMode, StreamParser};
use crate::{Diagnostic, ErrorCode, OpenUiError, MAX_QUERY_CACHE};

pub use crate::eval::value::RuntimeActionEffect;

/// Static security policy enforced before executing any OpenUI program.
#[derive(Debug, Clone)]
pub struct Profile {
    pub allow_mutations: bool,
    pub allow_run_action: bool,
    pub require_literal_tool_name: bool,
    /// When `Some`, only listed tool names are permitted in `Query(...)`.
    pub allowed_tools: Option<BTreeSet<String>>,
    /// Optional daemon loopback port blocked in `@OpenUrl` to prevent self-SSRF.
    pub blocked_loopback_port: Option<u16>,
}

impl Profile {
    /// Default hardened policy: forbids `Mutation` and `@Run`, requires literal
    /// `Query` tool names, and permits only explicitly allowlisted read-only tools.
    pub fn read_only() -> Self {
        Self {
            allow_mutations: false,
            allow_run_action: false,
            require_literal_tool_name: true,
            allowed_tools: None,
            blocked_loopback_port: None,
        }
    }

    pub fn with_allowed_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.allowed_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_blocked_loopback_port(mut self, port: Option<u16>) -> Self {
        self.blocked_loopback_port = port;
        self
    }

    pub fn is_tool_allowed(&self, tool: &str) -> bool {
        if matches!(
            tool,
            "shell" | "exec_command" | "shell_command" | "apply_patch" | "browser" | "computer_use"
        ) {
            return false;
        }
        match &self.allowed_tools {
            Some(set) => set.contains(tool),
            None => true,
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::read_only()
    }
}

/// Validates an `@OpenUrl` target: enforces `http:`/`https:` scheme whitelist
/// and blocks loopback calls targeting `openo1d`'s own port.
pub fn validate_open_url(url: &str, blocked_loopback_port: Option<u16>) -> Result<(), OpenUiError> {
    if !is_safe_http_url(url) {
        return Err(OpenUiError::BlockedUrl(format!(
            "only http:// and https:// URLs are allowed (got '{url}')"
        )));
    }
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']').unwrap_or((after_bracket, ""));
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (ipv6, port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        (h, p.parse::<u16>().ok())
    } else {
        (host_port, None)
    };
    if let Some(blocked) = blocked_loopback_port
        && is_loopback_or_unspecified_host(host)
        && port == Some(blocked)
    {
        return Err(OpenUiError::BlockedUrl(format!(
            "refusing loopback navigation to daemon port {blocked}"
        )));
    }
    Ok(())
}

fn is_loopback_or_unspecified_host(raw_host: &str) -> bool {
    let host = raw_host.trim_end_matches('.');
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") || host == "::1" || host == "::" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
            }
        };
    }
    // Catch non-canonical IPv4 spellings accepted by browsers/OS resolvers:
    // decimal (`2130706433`), hex (`0x7f000001`), octal (`0177.0.0.1`), shorthand (`127.1`).
    if let Some(v4) = parse_noncanonical_ipv4(host) {
        return v4.is_loopback() || v4.is_unspecified();
    }
    false
}

fn parse_noncanonical_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in &parts {
        let val = if let Some(hex) = part
            .strip_prefix("0x")
            .or_else(|| part.strip_prefix("0X"))
        {
            u32::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            u32::from_str_radix(part, 8).ok()?
        } else {
            part.parse::<u32>().ok()?
        };
        nums.push(val);
    }
    let addr = match nums.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0xff_ffff => (a << 24) | b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (a << 24) | (b << 16) | c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => {
            (a << 24) | (b << 16) | (c << 8) | d
        }
        _ => return None,
    };
    Some(std::net::Ipv4Addr::from(addr))
}

/// Holds reactive `$state` variable bindings with initial snapshot support for `@Reset`.
#[derive(Debug, Default, Clone)]
pub struct StateStore {
    initial: BTreeMap<String, Val>,
    current: BTreeMap<String, Val>,
}

impl StateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.current.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&Val> {
        self.current.get(name)
    }

    /// Records a DSL-declared initial value even if `current` was already hydrated
    /// from persisted `state_json`, so `@Reset` restores the default rather than deleting it.
    pub fn record_initial(&mut self, name: &str, val: Val) {
        self.initial.insert(name.to_owned(), val.clone());
        self.current.entry(name.to_owned()).or_insert(val);
    }

    pub fn set_initial(&mut self, name: &str, val: Val) {
        self.initial.entry(name.to_owned()).or_insert_with(|| val.clone());
        self.current.entry(name.to_owned()).or_insert(val);
    }

    pub fn set(&mut self, name: &str, val: Val) {
        self.current.insert(name.to_owned(), val);
    }

    pub fn reset(&mut self, vars: &[String]) -> Vec<String> {
        let mut changed = Vec::new();
        if vars.is_empty() {
            for (k, init) in &self.initial {
                self.current.insert(k.clone(), init.clone());
                changed.push(k.clone());
            }
        } else {
            for var in vars {
                if let Some(init) = self.initial.get(var) {
                    self.current.insert(var.clone(), init.clone());
                    changed.push(var.clone());
                } else {
                    self.current.remove(var);
                    changed.push(var.clone());
                }
            }
        }
        changed
    }

    pub fn to_json_string(&self) -> String {
        let mut map = JsonMap::new();
        for (k, v) in &self.current {
            map.insert(k.clone(), v.to_json());
        }
        serde_json::to_string(&JsonValue::Object(map)).unwrap_or_else(|_| "{}".into())
    }

    pub fn load_json_str(&mut self, json: &str) -> Vec<String> {
        let Ok(JsonValue::Object(map)) = serde_json::from_str::<JsonValue>(json) else {
            return Vec::new();
        };
        let mut changed = Vec::new();
        for (k, v) in map {
            self.current.insert(k.clone(), Val::from_json(&v));
            changed.push(k);
        }
        changed
    }

    pub fn entries(&self) -> &BTreeMap<String, Val> {
        &self.current
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryStatus {
    Idle,
    Loading,
    Ready,
    Error,
}

#[derive(Debug, Clone)]
pub struct QueryEntry {
    pub status: QueryStatus,
    pub value: Option<Val>,
    pub error: Option<String>,
    pub query_name: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryRequest {
    pub cache_key: String,
    pub query_name: String,
    pub tool_name: String,
    pub args: JsonValue,
}

/// Pure synchronous query cache & pending RPC queue (LRU-bounded at `MAX_QUERY_CACHE`).
#[derive(Debug, Default)]
pub struct QueryManager {
    cache: HashMap<String, QueryEntry>,
    lru: VecDeque<String>,
    pending: VecDeque<QueryRequest>,
}

impl QueryManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_enqueue(
        &mut self,
        cache_key: &str,
        query_name: &str,
        tool_name: &str,
        args: JsonValue,
    ) -> Option<Val> {
        if let Some(entry) = self.cache.get(cache_key) {
            let val = entry.value.clone();
            if let Some(pos) = self.lru.iter().position(|k| k == cache_key) {
                let k = self.lru.remove(pos).unwrap();
                self.lru.push_back(k);
            }
            return val;
        }
        if self.lru.len() >= MAX_QUERY_CACHE
            && let Some(oldest) = self.lru.pop_front()
        {
            self.cache.remove(&oldest);
        }
        self.lru.push_back(cache_key.to_owned());
        self.cache.insert(
            cache_key.to_owned(),
            QueryEntry {
                status: QueryStatus::Loading,
                value: None,
                error: None,
                query_name: query_name.to_owned(),
                tool_name: tool_name.to_owned(),
            },
        );
        self.pending.push_back(QueryRequest {
            cache_key: cache_key.to_owned(),
            query_name: query_name.to_owned(),
            tool_name: tool_name.to_owned(),
            args,
        });
        None
    }

    pub fn drain_pending(&mut self) -> Vec<QueryRequest> {
        self.pending.drain(..).collect()
    }

    pub fn resolve_ok(&mut self, cache_key: &str, value: JsonValue) -> Option<String> {
        let entry = self.cache.get_mut(cache_key)?;
        entry.status = QueryStatus::Ready;
        entry.value = Some(Val::from_json(&value));
        entry.error = None;
        Some(entry.query_name.clone())
    }

    pub fn resolve_err(&mut self, cache_key: &str, err: String) -> Option<String> {
        let entry = self.cache.get_mut(cache_key)?;
        entry.status = QueryStatus::Error;
        entry.error = Some(err);
        Some(entry.query_name.clone())
    }

    pub fn status_of(&self, cache_key: &str) -> Option<&QueryEntry> {
        self.cache.get(cache_key)
    }

    pub fn saved_queries_json(&self) -> String {
        let mut map = JsonMap::new();
        for (k, entry) in &self.cache {
            if entry.status == QueryStatus::Ready
                && let Some(val) = &entry.value
            {
                map.insert(k.clone(), val.to_json());
            }
        }
        serde_json::to_string(&JsonValue::Object(map)).unwrap_or_else(|_| "{}".into())
    }

    pub fn hydrate_saved_queries(&mut self, json: &str) {
        let Ok(JsonValue::Object(map)) = serde_json::from_str::<JsonValue>(json) else {
            return;
        };
        for (k, v) in map {
            if self.lru.len() >= MAX_QUERY_CACHE
                && let Some(oldest) = self.lru.pop_front()
            {
                self.cache.remove(&oldest);
            }
            if !self.cache.contains_key(&k) {
                self.lru.push_back(k.clone());
            }
            let tool_name = k.split_once("::").map(|(t, _)| t).unwrap_or("").to_owned();
            self.cache.insert(
                k,
                QueryEntry {
                    status: QueryStatus::Ready,
                    value: Some(Val::from_json(&v)),
                    error: None,
                    query_name: String::new(),
                    tool_name,
                },
            );
        }
    }
}

/// Cohesive pure-Rust runtime container for a single OpenUI document.
pub struct OpenUiRuntimeDoc {
    pub parser: StreamParser,
    pub evaluator: DagEvaluator,
    pub state: StateStore,
    pub queries: QueryManager,
    pub library: LibrarySpec,
    pub profile: Profile,
    pub root_name: String,
    pub diagnostics: Vec<Diagnostic>,
    pub collator: Arc<dyn CollationHook>,
}

impl OpenUiRuntimeDoc {
    pub fn new(mode: ParseMode) -> Self {
        Self {
            parser: StreamParser::new(mode),
            evaluator: DagEvaluator::new(),
            state: StateStore::new(),
            queries: QueryManager::new(),
            library: builtin_library(),
            profile: Profile::read_only(),
            root_name: "root".into(),
            diagnostics: Vec::new(),
            collator: Arc::new(DefaultCollator),
        }
    }

    pub fn with_library(mut self, library: LibrarySpec) -> Self {
        self.library = library;
        self
    }

    pub fn with_profile(mut self, profile: Profile) -> Self {
        self.profile = profile;
        self
    }

    pub fn set_source(&mut self, source: &str) -> PatchSet {
        self.parser.set_source(source);
        self.rebuild_and_eval()
    }

    pub fn push_chunk(&mut self, chunk: &str) -> PatchSet {
        self.parser.push(chunk);
        self.rebuild_and_eval()
    }

    pub fn finish(&mut self) -> PatchSet {
        self.parser.finish();
        self.rebuild_and_eval()
    }

    pub fn set_state_value(&mut self, var: &str, value: Val) -> PatchSet {
        self.state.set(var, value);
        self.evaluator.mark_state_dirty(var);
        self.evaluator
            .eval_dirty(&self.state, &mut self.queries, &self.library, self.collator.as_ref())
    }

    pub fn reset_state(&mut self, vars: &[String]) -> PatchSet {
        let changed = self.state.reset(vars);
        for v in changed {
            self.evaluator.mark_state_dirty(&v);
        }
        self.evaluator
            .eval_dirty(&self.state, &mut self.queries, &self.library, self.collator.as_ref())
    }

    pub fn apply_query_result(&mut self, cache_key: &str, value: JsonValue) -> PatchSet {
        if let Some(qname) = self.queries.resolve_ok(cache_key, value) {
            self.evaluator.mark_query_dirty(&qname);
        }
        self.evaluator
            .eval_dirty(&self.state, &mut self.queries, &self.library, self.collator.as_ref())
    }

    pub fn apply_query_error(&mut self, cache_key: &str, error: String) {
        self.queries.resolve_err(cache_key, error);
    }

    pub fn root_value(&self) -> Option<&Val> {
        let val = self.evaluator.root_value()?;
        matches!(val, Val::Component(_)).then_some(val)
    }

    /// Read-only inspection of evaluated arguments for every step in an `ActionVal`
    /// without mutating `$state` or emitting side effects.
    pub fn eval_action_args(&self, action: &ActionVal) -> Vec<(String, Vec<Val>)> {
        let mut tmp_diags = Vec::new();
        let mut out = Vec::with_capacity(action.steps.len());
        for step in &action.steps {
            let args = self.resolve_action_step_args(step, action.env.as_ref(), &mut tmp_diags);
            out.push((step.kind.clone(), args));
        }
        out
    }

    fn resolve_action_step_args(
        &self,
        step: &crate::eval::value::ActionCall,
        env: Option<&Arc<crate::eval::builtins::EnvFrame>>,
        diags: &mut Vec<Diagnostic>,
    ) -> Vec<Val> {
        if let Some((stmt, arg_ids)) = &step.deferred {
            let mut out = Vec::with_capacity(arg_ids.len());
            for (i, &aid) in arg_ids.iter().enumerate() {
                if i == 0
                    && matches!(step.kind.as_str(), "@Set" | "@Reset")
                    && let crate::syntax::ast::ExprKind::Ident(s)
                        | crate::syntax::ast::ExprKind::Str(s) = &stmt.arena.get(aid).kind
                {
                    out.push(Val::str(s.clone()));
                    continue;
                }
                if i == 0
                    && step.kind == "@Run"
                    && let crate::syntax::ast::ExprKind::Ident(s)
                        | crate::syntax::ast::ExprKind::Str(s) = &stmt.arena.get(aid).kind
                {
                    out.push(Val::QueryRef(s.clone()));
                    continue;
                }
                out.push(self.evaluator.eval_expr_live(
                    stmt,
                    aid,
                    env,
                    &self.state,
                    &self.library,
                    self.collator.as_ref(),
                    diags,
                ));
            }
            out
        } else {
            step.args.clone()
        }
    }

    /// Executes an evaluated `ActionVal` sequentially, evaluating deferred step
    /// expressions against live `$state` + frozen `@Each` `EnvFrame` so chained
    /// `@Set` / `@Reset` / `@ToAssistant` steps observe immediately updated state.
    pub fn invoke_action(&mut self, action: &ActionVal) -> (Vec<RuntimeActionEffect>, PatchSet) {
        let mut effects = Vec::new();
        let mut action_diags = Vec::new();

        for step in &action.steps {
            let resolved_args =
                self.resolve_action_step_args(step, action.env.as_ref(), &mut action_diags);

            match step.kind.as_str() {
                "@Set" => {
                    if let Some(var) = resolved_args.first().and_then(Val::as_str) {
                        let val = resolved_args.get(1).cloned().unwrap_or(Val::Null);
                        let key = if var.starts_with('$') {
                            var.to_owned()
                        } else {
                            format!("${var}")
                        };
                        effects.push(RuntimeActionEffect::SetState {
                            var: key.clone(),
                            value: val.to_json(),
                        });
                        self.state.set(&key, val);
                        self.evaluator.mark_state_dirty(&key);
                    }
                }
                "@Reset" => {
                    let vars: Vec<String> = resolved_args
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| {
                            if s.starts_with('$') {
                                s.to_owned()
                            } else {
                                format!("${s}")
                            }
                        })
                        .collect();
                    effects.push(RuntimeActionEffect::ResetState { vars: vars.clone() });
                    for v in self.state.reset(&vars) {
                        self.evaluator.mark_state_dirty(&v);
                    }
                }
                "@ToAssistant" => {
                    let msg = resolved_args.first().map(to_string_js).unwrap_or_default();
                    let ctx = resolved_args.get(1).map(Val::to_json);
                    if !msg.trim().is_empty() {
                        effects.push(RuntimeActionEffect::ToAssistant {
                            message: msg,
                            context: ctx,
                        });
                    }
                }
                "@OpenUrl" => {
                    let url = resolved_args.first().map(to_string_js).unwrap_or_default();
                    match validate_open_url(&url, self.profile.blocked_loopback_port) {
                        Ok(()) => effects.push(RuntimeActionEffect::OpenUrl { url }),
                        Err(e) => self.diagnostics.push(Diagnostic::error(
                            ErrorCode::NotAllowed,
                            e.to_string(),
                        )),
                    }
                }
                "@Run" => {
                    if self.profile.allow_run_action {
                        if let Some(Val::QueryRef(name)) = resolved_args.first() {
                            let valid_target = match self.evaluator.stmt_kind(name) {
                                Some(crate::syntax::ast::StmtKind::Query) => self
                                    .evaluator
                                    .stmt_query_tool(name)
                                    .is_some_and(|t| self.profile.is_tool_allowed(t)),
                                Some(crate::syntax::ast::StmtKind::Mutation) => {
                                    self.profile.allow_mutations
                                        && self
                                            .evaluator
                                            .stmt_query_tool(name)
                                            .is_some_and(|t| self.profile.is_tool_allowed(t))
                                }
                                _ => false,
                            };
                            if valid_target {
                                effects.push(RuntimeActionEffect::RunQuery {
                                    query_name: name.clone(),
                                });
                            } else {
                                self.diagnostics.push(Diagnostic::error(
                                    ErrorCode::ToolNotFound,
                                    format!("@Run target '{name}' is missing or unavailable"),
                                ));
                                break;
                            }
                        }
                    } else {
                        self.diagnostics.push(Diagnostic::error(
                            ErrorCode::NotAllowed,
                            "@Run is disabled in read_only profile",
                        ));
                    }
                }
                other => {
                    self.diagnostics.push(Diagnostic::error(
                        ErrorCode::UnknownFunction,
                        format!("unknown action '{other}'"),
                    ));
                }
            }
        }

        if !action_diags.is_empty() {
            self.diagnostics.extend(action_diags);
        }
        let patch = self.evaluator.eval_dirty(
            &self.state,
            &mut self.queries,
            &self.library,
            self.collator.as_ref(),
        );
        (effects, patch)
    }

    fn rebuild_and_eval(&mut self) -> PatchSet {
        let mut stmts: Vec<Arc<crate::syntax::ast::Stmt>> = self.parser.statements().to_vec();
        if let Some(pending) = self.parser.pending() {
            if let Some(existing) = stmts.iter_mut().find(|s| s.name == pending.name) {
                *existing = Arc::clone(pending);
            } else {
                stmts.push(Arc::clone(pending));
            }
        }

        let (resolved_root, mut diags) =
            validate_program(&stmts, &self.library, &self.profile, &self.root_name);
        let cycle_diags = self.evaluator.load_program_with_profile(
            stmts,
            resolved_root,
            &mut self.state,
            &self.profile,
        );
        let mut patch = self.evaluator.eval_dirty(
            &self.state,
            &mut self.queries,
            &self.library,
            self.collator.as_ref(),
        );

        let mut combined = self.parser.diagnostics().to_vec();
        combined.append(&mut diags);
        combined.extend(cycle_diags);
        combined.append(&mut patch.diagnostics);
        if self.evaluator.root_value().is_some_and(|v| !matches!(v, Val::Component(_)))
            && !combined.iter().any(|d| d.code == ErrorCode::NoRoot)
        {
            combined.push(Diagnostic::error(
                ErrorCode::NoRoot,
                format!("entry `{}` did not evaluate to a component", self.root_name),
            ));
        }

        // Deduplicate while preserving deterministic order; recovers to empty Vec when fixed.
        let mut seen = BTreeSet::new();
        combined.retain(|d| {
            let key = (
                d.code,
                d.severity,
                d.statement.clone(),
                d.component_id.clone(),
                d.message.clone(),
            );
            seen.insert(key)
        });
        self.diagnostics = combined.clone();
        patch.diagnostics = combined;
        patch
    }
}
