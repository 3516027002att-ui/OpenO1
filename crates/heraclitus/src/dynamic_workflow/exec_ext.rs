//! P3 extensions for the pure-Rust dynamic workflow engine:
//! - Leading `// @exec: { "yield_time_ms": ..., "max_output_tokens": ... }` pragma parser
//! - Work-scoped, secret-rejecting atomic JSON KV store for `store(key, value)` / `load(key)`
//! - Incremental `WorkflowCellManager` powering cooperative early yield and `wait(cell_id)`

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use openo1_tools::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::journal::{check_not_symlink, check_single_link, ensure_safe_dir};
use super::runtime::WorkflowRunSummary;

pub const MIN_YIELD_TIME_MS: u64 = 100;
pub const MAX_YIELD_TIME_MS: u64 = 300_000;
pub const MIN_EXEC_OUTPUT_TOKENS: usize = 64;
pub const MAX_EXEC_OUTPUT_TOKENS: usize = 32_768;
pub const MAX_KV_KEY_BYTES: usize = 128;
pub const MAX_KV_STORE_BYTES: usize = 1_048_576;
pub const KV_SCHEMA_VERSION: u32 = 2;
pub const MAX_KV_TOMBSTONES: usize = 256;
const KV_RENAME_RETRIES: usize = 5;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvEntryV2 {
    pub rev: u64,
    #[serde(default)]
    pub deleted: bool,
    pub value_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvStoreV2 {
    pub schema_version: u32,
    pub next_rev: u64,
    #[serde(default)]
    pub tombstone_floor_rev: u64,
    #[serde(default)]
    pub entries: BTreeMap<String, KvEntryV2>,
}

impl Default for KvStoreV2 {
    fn default() -> Self {
        Self {
            schema_version: KV_SCHEMA_VERSION,
            next_rev: 1,
            tombstone_floor_rev: 0,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvReadSnapshot {
    pub kv_key: String,
    pub existed: bool,
    pub rev: u64,
    pub value_hash: String,
    pub tombstone_floor_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvWriteOutcome {
    Written {
        new_rev: u64,
        deleted: bool,
        value_hash: String,
        tombstone_floor_rev: u64,
    },
    StaleConflict {
        current_rev: u64,
        value_hash: String,
    },
}

fn kv_value_hash(value: &Value) -> String {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    sha256_hex(&encoded)
}

fn absent_value_hash() -> String {
    sha256_hex(b"<absent>")
}

fn open_kv_process_lock(workflow_dir: &Path) -> Result<std::fs::File, String> {
    ensure_safe_dir(workflow_dir)?;
    let lock_path = workflow_dir.join(".kv_store.lock");
    check_not_symlink(&lock_path)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("failed opening workflow kv lock {}: {e}", lock_path.display()))?;
    check_single_link(&file, &lock_path)?;
    file.lock()
        .map_err(|e| format!("failed locking workflow kv lock {}: {e}", lock_path.display()))?;
    Ok(file)
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..KV_RENAME_RETRIES {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err)
                if attempt + 1 < KV_RENAME_RETRIES
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
                    ) =>
            {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(10 * (attempt as u64 + 1)));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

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

fn read_kv_store(workflow_dir: &Path) -> Result<KvStoreV2, String> {
    let path = workflow_dir.join("kv_store.json");
    check_not_symlink(&path)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(KvStoreV2::default()),
        Err(e) => return Err(format!("failed inspecting workflow kv_store: {e}")),
    }
    let mut file = std::fs::File::open(&path)
        .map_err(|e| format!("failed opening workflow kv_store: {e}"))?;
    check_single_link(&file, &path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed inspecting workflow kv_store: {e}"))?;
    if meta.len() > MAX_KV_STORE_BYTES as u64 {
        return Err("workflow kv_store exceeds size cap".to_owned());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading workflow kv_store: {e}"))?;
    if bytes.len() > MAX_KV_STORE_BYTES {
        return Err("workflow kv_store exceeds size cap".to_owned());
    }
    let raw: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed parsing workflow kv_store: {e}"))?;
    if raw.get("schema_version").and_then(Value::as_u64) == Some(u64::from(KV_SCHEMA_VERSION)) {
        serde_json::from_value(raw)
            .map_err(|e| format!("failed parsing workflow kv_store v2: {e}"))
    } else {
        // Backward-compatible upgrade from legacy flat `{ key: value }` JSON.
        let legacy: BTreeMap<String, Value> = serde_json::from_value(raw)
            .map_err(|e| format!("failed parsing legacy workflow kv_store: {e}"))?;
        let mut store = KvStoreV2::default();
        for (k, v) in legacy {
            let rev = store.next_rev;
            store.next_rev = store.next_rev.saturating_add(1);
            let value_hash = kv_value_hash(&v);
            store.entries.insert(
                k,
                KvEntryV2 {
                    rev,
                    deleted: false,
                    value_hash,
                    value: Some(v),
                },
            );
        }
        Ok(store)
    }
}

fn prune_tombstones(store: &mut KvStoreV2) {
    let mut tombstones: Vec<(u64, String)> = store
        .entries
        .iter()
        .filter(|(_, e)| e.deleted)
        .map(|(k, e)| (e.rev, k.clone()))
        .collect();
    if tombstones.len() <= MAX_KV_TOMBSTONES {
        return;
    }
    tombstones.sort_by_key(|(rev, _)| *rev);
    let excess = tombstones.len() - MAX_KV_TOMBSTONES;
    for (rev, key) in tombstones.into_iter().take(excess) {
        store.entries.remove(&key);
        if rev > store.tombstone_floor_rev {
            store.tombstone_floor_rev = rev;
        }
    }
}

pub fn kv_store_put(workflow_dir: &Path, key: &str, value: Value) -> Result<(), String> {
    match kv_store_put_checked(workflow_dir, key, value, None)? {
        KvWriteOutcome::Written { .. } => Ok(()),
        KvWriteOutcome::StaleConflict { current_rev, .. } => {
            Err(format!("kv write conflict on '{key}' at rev {current_rev}"))
        }
    }
}

pub fn kv_store_put_checked(
    workflow_dir: &Path,
    key: &str,
    value: Value,
    expected_rev: Option<u64>,
) -> Result<KvWriteOutcome, String> {
    let clean_key = validate_kv_key(key)?;
    let _guard = KV_WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _proc_lock = open_kv_process_lock(workflow_dir)?;
    let path = workflow_dir.join("kv_store.json");
    check_not_symlink(&path)?;
    let mut store = read_kv_store(workflow_dir)?;
    let current_rev = store.entries.get(&clean_key).map_or(0, |e| e.rev);
    if let Some(exp) = expected_rev
        && current_rev > exp
    {
        let value_hash = store
            .entries
            .get(&clean_key)
            .map_or_else(absent_value_hash, |e| e.value_hash.clone());
        return Ok(KvWriteOutcome::StaleConflict {
            current_rev,
            value_hash,
        });
    }
    let new_rev = store.next_rev.max(1);
    store.next_rev = new_rev.saturating_add(1);
    let (deleted, value_hash, stored_value) = if value.is_null() {
        (true, kv_value_hash(&Value::Null), None)
    } else {
        (false, kv_value_hash(&value), Some(value))
    };
    store.entries.insert(
        clean_key,
        KvEntryV2 {
            rev: new_rev,
            deleted,
            value_hash: value_hash.clone(),
            value: stored_value,
        },
    );
    prune_tombstones(&mut store);
    let bytes = serde_json::to_vec(&store)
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
    if let Err(e) = rename_with_retry(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed replacing workflow kv_store: {e}"));
    }
    Ok(KvWriteOutcome::Written {
        new_rev,
        deleted,
        value_hash,
        tombstone_floor_rev: store.tombstone_floor_rev,
    })
}

pub fn kv_store_get(workflow_dir: &Path, key: &str) -> Result<Option<Value>, String> {
    Ok(kv_store_get_versioned(workflow_dir, key)?.value)
}

pub fn kv_store_get_versioned(workflow_dir: &Path, key: &str) -> Result<KvReadSnapshot, String> {
    let clean_key = validate_kv_key(key)?;
    let _guard = KV_WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _proc_lock = open_kv_process_lock(workflow_dir)?;
    let store = read_kv_store(workflow_dir)?;
    Ok(match store.entries.get(&clean_key) {
        Some(entry) if !entry.deleted => KvReadSnapshot {
            kv_key: clean_key,
            existed: true,
            rev: entry.rev,
            value_hash: entry.value_hash.clone(),
            tombstone_floor_rev: store.tombstone_floor_rev,
            value: entry.value.clone(),
        },
        Some(entry) => KvReadSnapshot {
            kv_key: clean_key,
            existed: false,
            rev: entry.rev,
            value_hash: entry.value_hash.clone(),
            tombstone_floor_rev: store.tombstone_floor_rev,
            value: None,
        },
        None => KvReadSnapshot {
            kv_key: clean_key,
            existed: false,
            rev: 0,
            value_hash: absent_value_hash(),
            tombstone_floor_rev: store.tombstone_floor_rev,
            value: None,
        },
    })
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
