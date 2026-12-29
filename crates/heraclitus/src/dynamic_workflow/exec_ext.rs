//! P3 extensions for the pure-Rust dynamic workflow engine:
//! - Leading `// @exec: { "yield_time_ms": ..., "max_output_tokens": ... }` pragma parser
//! - Work-scoped, secret-rejecting atomic JSON KV store for `store(key, value)` / `load(key)`
//! - Incremental `WorkflowCellManager` powering cooperative early yield and `wait(cell_id)`

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::journal::check_not_symlink;
use super::runtime::WorkflowRunSummary;

pub const MIN_YIELD_TIME_MS: u64 = 100;
pub const MAX_YIELD_TIME_MS: u64 = 300_000;
pub const MIN_EXEC_OUTPUT_TOKENS: usize = 64;
pub const MAX_EXEC_OUTPUT_TOKENS: usize = 32_768;
pub const MAX_KV_KEY_BYTES: usize = 128;
pub const MAX_KV_STORE_BYTES: usize = 1_048_576;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15_000;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TRACKED_CELLS: usize = 32;

/// Optional leading execution pragma declared as `// @exec: { ... }` on the first non-blank line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecPragma {
    #[serde(default)]
    pub yield_time_ms: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
}

/// Strictly parses an optional leading `// @exec: { ... }` directive from the first non-empty line.
pub fn parse_exec_pragma(script: &str) -> Result<ExecPragma, String> {
    let text = script.strip_prefix('\u{feff}').unwrap_or(script);
    let Some(first_line) = text.lines().find(|l| !l.trim().is_empty()) else {
        return Ok(ExecPragma::default());
    };
    let trimmed = first_line.trim();
    let Some(rest) = trimmed.strip_prefix("//") else {
        return Ok(ExecPragma::default());
    };
    let Some(json_part) = rest.trim_start().strip_prefix("@exec:") else {
        return Ok(ExecPragma::default());
    };
    let pragma: ExecPragma = serde_json::from_str(json_part.trim())
        .map_err(|e| format!("invalid // @exec: pragma JSON: {e}"))?;
    if let Some(ms) = pragma.yield_time_ms
        && !(MIN_YIELD_TIME_MS..=MAX_YIELD_TIME_MS).contains(&ms)
    {
        return Err(format!(
            "@exec yield_time_ms must be between {MIN_YIELD_TIME_MS} and {MAX_YIELD_TIME_MS}"
        ));
    }
    if let Some(tokens) = pragma.max_output_tokens
        && !(MIN_EXEC_OUTPUT_TOKENS..=MAX_EXEC_OUTPUT_TOKENS).contains(&tokens)
    {
        return Err(format!(
            "@exec max_output_tokens must be between {MIN_EXEC_OUTPUT_TOKENS} and {MAX_EXEC_OUTPUT_TOKENS}"
        ));
    }
    Ok(pragma)
}

// ---------------------------------------------------------------------------
// Work-scoped atomic KV store (`store(key, value)` / `load(key)`)
// ---------------------------------------------------------------------------

static KV_WRITE_LOCK: StdMutex<()> = StdMutex::new(());

fn is_forbidden_kv_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "token"
            | "tokens"
            | "apikey"
            | "api_key"
            | "secret"
            | "password"
            | "passwd"
            | "authorization"
            | "cookie"
            | "cookies"
            | "credential"
            | "credentials"
            | "bearer"
            | "jwt"
            | "private_key"
            | "access_token"
            | "refresh_token"
            | "auth_token"
            | "id_token"
            | "session_token"
    ) {
        return true;
    }
    // Split on separators and check exact sensitive segments so non-secret metrics
    // such as `max_tokens`, `output_tokens`, `token_count`, or `tokenizer` stay allowed.
    let segs: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    for (idx, seg) in segs.iter().enumerate() {
        if matches!(
            *seg,
            "apikey"
                | "secret"
                | "secrets"
                | "password"
                | "passwd"
                | "authorization"
                | "cookie"
                | "cookies"
                | "credential"
                | "credentials"
                | "bearer"
                | "jwt"
        ) {
            return true;
        }
        if *seg == "key" && idx > 0 && matches!(segs[idx - 1], "api" | "private" | "secret" | "ssh" | "auth") {
            return true;
        }
        if *seg == "token" && idx > 0 && matches!(segs[idx - 1], "access" | "refresh" | "auth" | "id" | "session" | "bearer" | "api" | "csrf" | "oauth") {
            return true;
        }
    }
    false
}

fn validate_kv_key(key: &str) -> Result<String, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_KV_KEY_BYTES {
        return Err(format!(
            "store/load key must be 1..={MAX_KV_KEY_BYTES} UTF-8 bytes"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("store/load key cannot contain control characters".to_owned());
    }
    if is_forbidden_kv_key(trimmed) {
        return Err(format!(
            "store/load refused sensitive key '{trimmed}'; secrets are forbidden in workflow state"
        ));
    }
    Ok(trimmed.to_owned())
}

fn read_kv_map(workflow_dir: &Path) -> Result<BTreeMap<String, Value>, String> {
    let path = workflow_dir.join("kv_store.json");
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    check_not_symlink(&path)?;
    let bytes = fs::read(&path)
        .map_err(|e| format!("failed reading workflow kv_store: {e}"))?;
    if bytes.len() > MAX_KV_STORE_BYTES {
        return Err("workflow kv_store exceeds size cap".to_owned());
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed parsing workflow kv_store: {e}"))
}

pub fn kv_store_put(workflow_dir: &Path, key: &str, value: Value) -> Result<(), String> {
    let clean_key = validate_kv_key(key)?;
    let _guard = KV_WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    fs::create_dir_all(workflow_dir)
        .map_err(|e| format!("failed creating workflow dir: {e}"))?;
    let path = workflow_dir.join("kv_store.json");
    check_not_symlink(&path)?;
    let mut map = read_kv_map(workflow_dir)?;
    if value.is_null() {
        map.remove(&clean_key);
    } else {
        map.insert(clean_key, value);
    }
    let bytes = serde_json::to_vec(&map)
        .map_err(|e| format!("failed serializing workflow kv_store: {e}"))?;
    if bytes.len() > MAX_KV_STORE_BYTES {
        return Err(format!(
            "workflow kv_store exceeded {MAX_KV_STORE_BYTES} byte limit ({} bytes)",
            bytes.len()
        ));
    }
    let temp = workflow_dir.join(format!("kv_store.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("failed creating temp kv_store: {e}"))?;
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed writing temp kv_store: {e}"));
    }
    if let Err(e) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed replacing workflow kv_store: {e}"));
    }
    Ok(())
}

pub fn kv_store_get(workflow_dir: &Path, key: &str) -> Result<Option<Value>, String> {
    let clean_key = validate_kv_key(key)?;
    let _guard = KV_WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let map = read_kv_map(workflow_dir)?;
    Ok(map.get(&clean_key).cloned())
}

// ---------------------------------------------------------------------------
// Cooperative yield / incremental `wait(cell_id)` manager
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellOutcome {
    pub status: String,
    pub cell_id: String,
    pub run_id: String,
    pub logs_delta: Vec<String>,
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct CellState {
    finished: Option<Result<WorkflowRunSummary, String>>,
    read_log_cursor: usize,
}

pub struct WorkflowCell {
    pub cell_id: String,
    pub run_id: String,
    logs: Arc<StdMutex<Vec<String>>>,
    cancel: CancellationToken,
    state: StdMutex<CellState>,
    notify: Notify,
}

impl WorkflowCell {
    pub fn new(
        cell_id: String,
        run_id: String,
        logs: Arc<StdMutex<Vec<String>>>,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            cell_id,
            run_id,
            logs,
            cancel,
            state: StdMutex::new(CellState {
                finished: None,
                read_log_cursor: 0,
            }),
            notify: Notify::new(),
        })
    }

    pub fn complete(&self, outcome: Result<WorkflowRunSummary, String>) {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.finished = Some(outcome);
        }
        self.notify.notify_waiters();
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_finished(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished
            .is_some()
    }

    pub fn snapshot_summary(&self) -> Result<WorkflowRunSummary, String> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &st.finished {
            Some(Ok(summary)) => Ok(summary.clone()),
            Some(Err(err)) => Err(err.clone()),
            None => Err("workflow cell is still running".to_owned()),
        }
    }

    pub fn drain_logs_delta(&self) -> Vec<String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        if st.read_log_cursor >= logs.len() {
            return Vec::new();
        }
        let delta = logs[st.read_log_cursor..].to_vec();
        st.read_log_cursor = logs.len();
        delta
    }

    pub fn snapshot(&self) -> CellOutcome {
        let (status, result, error, logs_delta) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
            let delta = if st.read_log_cursor < logs.len() {
                let d = logs[st.read_log_cursor..].to_vec();
                st.read_log_cursor = logs.len();
                d
            } else {
                Vec::new()
            };
            match &st.finished {
                None => ("running".to_owned(), Value::Null, None, delta),
                Some(Ok(summary)) => (
                    summary.status.clone(),
                    summary.result.clone(),
                    summary.error.clone(),
                    delta,
                ),
                Some(Err(err)) => ("failed".to_owned(), Value::Null, Some(err.clone()), delta),
            }
        };
        CellOutcome {
            status,
            cell_id: self.cell_id.clone(),
            run_id: self.run_id.clone(),
            logs_delta,
            result,
            error,
        }
    }

    pub async fn wait_timeout(&self, timeout_ms: u64) -> CellOutcome {
        let limit = Duration::from_millis(timeout_ms.clamp(MIN_YIELD_TIME_MS, MAX_WAIT_TIMEOUT_MS));
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.is_finished() {
            let _ = tokio::time::timeout(limit, &mut notified).await;
        }
        self.snapshot()
    }
}

/// Work-scoped registry of yielded async workflow cells enabling incremental `wait(cell_id)`.
#[derive(Default)]
pub struct WorkflowCellManager {
    cells: StdMutex<HashMap<String, Arc<WorkflowCell>>>,
    order: StdMutex<Vec<String>>,
}

impl WorkflowCellManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn insert(&self, cell: Arc<WorkflowCell>) -> Result<(), String> {
        let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
        let mut order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        // Evict oldest finished cells when above cap; refuse unbounded growth if all are active.
        while order.len() >= MAX_TRACKED_CELLS {
            if let Some(pos) = order
                .iter()
                .position(|id| cells.get(id).is_some_and(|c| c.is_finished()))
            {
                let evicted = order.remove(pos);
                cells.remove(&evicted);
            } else {
                return Err(format!(
                    "too many concurrent yielded workflow cells (limit: {MAX_TRACKED_CELLS}); wait for an active cell before yielding another"
                ));
            }
        }
        order.push(cell.cell_id.clone());
        cells.insert(cell.cell_id.clone(), cell);
        Ok(())
    }

    pub fn get(&self, cell_id: &str) -> Option<Arc<WorkflowCell>> {
        self.cells
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(cell_id)
            .cloned()
    }

    pub async fn wait_json(&self, cell_id: &str, timeout_ms: Option<u64>) -> Result<Value, String> {
        let cell = self
            .get(cell_id.trim())
            .ok_or_else(|| format!("unknown workflow cell_id '{cell_id}'"))?;
        let outcome = cell
            .wait_timeout(timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS))
            .await;
        Ok(json!(outcome))
    }
}
