//! Append-only positional resume cache (`journal.jsonl`) for dynamic workflows.
//!
//! Uses deterministic hierarchical call keys (e.g. `0`, `1/par[0]/0`,
//! `2/pipe[1]/s[0]/0`) so concurrent `parallel()`/`pipeline()` completions never
//! swap cache positions across runs. Rejects symlinked journal paths and
//! repairs torn trailing lines with a `resumed` marker.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;

use openo1_tools::ReplayClass;
use openo1_tools::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::exec_ext::{KvReadSnapshot, kv_store_get_versioned};

/// 5-state durability & recovery lifecycle for workflow host-tool operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpStatus {
    Pending,
    IntentPersisted,
    CompletedSynced,
    ConfirmedFailedNoEffect,
    AmbiguousPaused,
}

/// Explicit user resolution for an `AmbiguousPaused` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbiguousResolution {
    /// Confirm the external side effect succeeded (optionally supplying its result payload).
    ConfirmCompleted,
    /// Confirm no side effect occurred; future resumes may retry under the same `logical_op_id`.
    ConfirmNoEffectRetry,
    /// Permanently abort this operation without retrying.
    Abort,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbiguousOpRecord {
    pub logical_op_id: String,
    pub attempt_id: String,
    pub idempotency_key: String,
    pub call_key: String,
    pub tool_name: String,
    pub reason: String,
}

/// Versioned KV dependency stamp attached to a cached `agent()` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvReadDep {
    pub kv_key: String,
    pub existed: bool,
    pub rev: u64,
    pub value_hash: String,
    pub tombstone_floor_rev: u64,
}

impl KvReadDep {
    pub fn from_snapshot(snap: &KvReadSnapshot) -> Self {
        Self {
            kv_key: snap.kv_key.clone(),
            existed: snap.existed,
            rev: snap.rev,
            value_hash: snap.value_hash.clone(),
            tombstone_floor_rev: snap.tombstone_floor_rev,
        }
    }

    pub fn matches_live(&self, live: &KvReadSnapshot) -> bool {
        if self.existed {
            // Strict rev + content hash match prevents ABA on delete + recreate.
            live.existed && live.rev == self.rev && live.value_hash == self.value_hash
        } else if live.existed {
            false
        } else if live.rev == self.rev {
            true
        } else if self.rev > 0 && live.rev == 0 && live.tombstone_floor_rev >= self.rev {
            // This absent key's tombstone aged out while the key stayed absent.
            true
        } else {
            false
        }
    }
}

/// Computes cross-resume stable logical operation identity:
/// `logical_op_id = H(workflow_lineage_id, call_key, input_fingerprint)`.
pub fn compute_logical_op_id(
    workflow_lineage_id: &str,
    call_key: &str,
    input_fingerprint: &str,
) -> String {
    let mut buf = Vec::with_capacity(
        workflow_lineage_id.len() + call_key.len() + input_fingerprint.len() + 2,
    );
    buf.extend_from_slice(workflow_lineage_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(call_key.as_bytes());
    buf.push(0);
    buf.extend_from_slice(input_fingerprint.as_bytes());
    sha256_hex(&buf)
}

/// Computes per-attempt execution identity:
/// `attempt_id = H(workflow_run_id, logical_op_id, attempt)`.
pub fn compute_attempt_id(workflow_run_id: &str, logical_op_id: &str, attempt: u32) -> String {
    let attempt_s = attempt.to_string();
    let mut buf = Vec::with_capacity(workflow_run_id.len() + logical_op_id.len() + attempt_s.len() + 2);
    buf.extend_from_slice(workflow_run_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(logical_op_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(attempt_s.as_bytes());
    sha256_hex(&buf)
}

/// Stable idempotency key derived exclusively from `logical_op_id`, reused across retries.
pub fn idempotency_key_for_op(logical_op_id: &str) -> String {
    format!("idem_{}", &logical_op_id[..logical_op_id.len().min(32)])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalRecord {
    Lineage {
        workflow_lineage_id: String,
        workflow_run_id: String,
        ts_ms: u64,
    },
    Restoring {
        run_id: String,
        from_run_id: String,
        ts_ms: u64,
    },
    Restored {
        run_id: String,
        replayed: usize,
        ts_ms: u64,
    },
    Resumed {
        run_id: String,
        reason: String,
        ts_ms: u64,
    },
    Started {
        key: String,
        input_hash: String,
        label: String,
        ts_ms: u64,
    },
    Result {
        key: String,
        input_hash: String,
        label: String,
        value: Value,
        usage_tokens: u64,
        tool_calls: usize,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kv_deps: Vec<KvReadDep>,
        ts_ms: u64,
    },
    Failed {
        key: String,
        input_hash: String,
        label: String,
        error: String,
        ts_ms: u64,
    },
    OpIntent {
        logical_op_id: String,
        attempt_id: String,
        attempt: u32,
        idempotency_key: String,
        call_key: String,
        tool_name: String,
        input_fingerprint: String,
        replay_class: ReplayClass,
        ts_ms: u64,
    },
    OpOutcome {
        logical_op_id: String,
        attempt_id: String,
        attempt: u32,
        status: OpStatus,
        call_key: String,
        tool_name: String,
        input_fingerprint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        ts_ms: u64,
    },
    OpResolved {
        logical_op_id: String,
        resolution: AmbiguousResolution,
        resolved_by: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        ts_ms: u64,
    },
    KvRead {
        key: String,
        kv_key: String,
        existed: bool,
        rev: u64,
        value_hash: String,
        tombstone_floor_rev: u64,
        ts_ms: u64,
    },
    KvWrite {
        key: String,
        kv_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_rev: Option<u64>,
        new_rev: u64,
        deleted: bool,
        value_hash: String,
        ts_ms: u64,
    },
}

impl JournalRecord {
    fn requires_sync(&self) -> bool {
        matches!(
            self,
            Self::Lineage { .. }
                | Self::Restoring { .. }
                | Self::Restored { .. }
                | Self::Resumed { .. }
                | Self::OpIntent { .. }
                | Self::OpOutcome { .. }
                | Self::OpResolved { .. }
                | Self::KvWrite { .. }
        )
    }
}

#[derive(Debug, Clone)]
pub struct CachedAgentResult {
    pub input_hash: String,
    pub label: String,
    pub value: Value,
    pub usage_tokens: u64,
    pub tool_calls: usize,
    pub duration_ms: u64,
    pub kv_deps: Vec<KvReadDep>,
    pub order_index: usize,
}

#[derive(Debug, Clone)]
pub struct PriorOpState {
    pub logical_op_id: String,
    pub attempt_id: String,
    pub last_attempt: u32,
    pub idempotency_key: String,
    pub call_key: String,
    pub tool_name: String,
    pub input_fingerprint: String,
    pub replay_class: ReplayClass,
    pub status: OpStatus,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub resolved: Option<AmbiguousResolution>,
}

#[derive(Debug, Clone)]
pub struct PriorKvWrite {
    pub kv_key: String,
    pub expected_rev: Option<u64>,
    pub new_rev: u64,
    pub deleted: bool,
    pub value_hash: String,
}

#[derive(Debug, Default)]
pub struct PriorJournal {
    pub lineage_id: Option<String>,
    pub order: Vec<String>,
    pub results: HashMap<String, CachedAgentResult>,
    pub failed_keys: Vec<String>,
    pub first_invalid_index: Option<usize>,
    pub op_states: BTreeMap<String, PriorOpState>,
    pub kv_writes: HashMap<String, PriorKvWrite>,
    pub carried_records: Vec<JournalRecord>,
}

/// Compares deterministic workflow call keys (e.g. `0`, `1/par[0]/0`, `1/par[10]/0`, `2`)
/// in canonical script order rather than arrival or raw lexicographical order.
pub fn canonical_key_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut sa = a.split('/');
    let mut sb = b.split('/');
    loop {
        match (sa.next(), sb.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(pa), Some(pb)) => {
                if pa == pb {
                    continue;
                }
                if let (Ok(na), Ok(nb)) = (pa.parse::<usize>(), pb.parse::<usize>()) {
                    let ord = na.cmp(&nb);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                    continue;
                }
                if let (Some((ka, ia)), Some((kb, ib))) =
                    (split_bracket_index(pa), split_bracket_index(pb))
                {
                    let ord = ka.cmp(kb).then_with(|| ia.cmp(&ib));
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                    continue;
                }
                return pa.cmp(pb);
            }
        }
    }
}

fn split_bracket_index(seg: &str) -> Option<(&str, usize)> {
    let open = seg.find('[')?;
    let rest = seg.get(open + 1..)?;
    let close = rest.strip_suffix(']')?;
    let idx = close.parse::<usize>().ok()?;
    Some((&seg[..open], idx))
}

impl PriorJournal {
    pub fn from_records(records: &[JournalRecord]) -> Self {
        let mut prior = Self::default();
        let mut seen = std::collections::HashSet::new();
        let mut failed_set = std::collections::HashSet::new();
        for rec in records {
            match rec {
                JournalRecord::Lineage {
                    workflow_lineage_id, ..
                } => {
                    if prior.lineage_id.is_none() {
                        prior.lineage_id = Some(workflow_lineage_id.clone());
                    }
                }
                JournalRecord::Started { key, .. } => {
                    if seen.insert(key.clone()) {
                        prior.order.push(key.clone());
                    }
                }
                JournalRecord::Result {
                    key,
                    input_hash,
                    label,
                    value,
                    usage_tokens,
                    tool_calls,
                    duration_ms,
                    kv_deps,
                    ..
                } => {
                    if seen.insert(key.clone()) {
                        prior.order.push(key.clone());
                    }
                    prior.results.insert(
                        key.clone(),
                        CachedAgentResult {
                            input_hash: input_hash.clone(),
                            label: label.clone(),
                            value: value.clone(),
                            usage_tokens: *usage_tokens,
                            tool_calls: *tool_calls,
                            duration_ms: *duration_ms,
                            kv_deps: kv_deps.clone(),
                            order_index: 0,
                        },
                    );
                }
                JournalRecord::Failed { key, .. } => {
                    if seen.insert(key.clone()) {
                        prior.order.push(key.clone());
                    }
                    prior.results.remove(key);
                    if failed_set.insert(key.clone()) {
                        prior.failed_keys.push(key.clone());
                    }
                }
                JournalRecord::OpIntent {
                    logical_op_id,
                    attempt_id,
                    attempt,
                    idempotency_key,
                    call_key,
                    tool_name,
                    input_fingerprint,
                    replay_class,
                    ..
                } => {
                    prior.carried_records.push(rec.clone());
                    prior.op_states.insert(
                        logical_op_id.clone(),
                        PriorOpState {
                            logical_op_id: logical_op_id.clone(),
                            attempt_id: attempt_id.clone(),
                            last_attempt: *attempt,
                            idempotency_key: idempotency_key.clone(),
                            call_key: call_key.clone(),
                            tool_name: tool_name.clone(),
                            input_fingerprint: input_fingerprint.clone(),
                            replay_class: *replay_class,
                            status: OpStatus::IntentPersisted,
                            result: None,
                            error: None,
                            resolved: None,
                        },
                    );
                }
                JournalRecord::OpOutcome {
                    logical_op_id,
                    attempt_id,
                    attempt,
                    status,
                    call_key,
                    tool_name,
                    input_fingerprint,
                    result,
                    error,
                    ..
                } => {
                    prior.carried_records.push(rec.clone());
                    let entry = prior
                        .op_states
                        .entry(logical_op_id.clone())
                        .or_insert_with(|| PriorOpState {
                            logical_op_id: logical_op_id.clone(),
                            attempt_id: attempt_id.clone(),
                            last_attempt: *attempt,
                            idempotency_key: idempotency_key_for_op(logical_op_id),
                            call_key: call_key.clone(),
                            tool_name: tool_name.clone(),
                            input_fingerprint: input_fingerprint.clone(),
                            replay_class: ReplayClass::SideEffecting,
                            status: *status,
                            result: None,
                            error: None,
                            resolved: None,
                        });
                    entry.attempt_id = attempt_id.clone();
                    entry.last_attempt = entry.last_attempt.max(*attempt);
                    entry.status = *status;
                    entry.result = result.clone();
                    entry.error = error.clone();
                    entry.resolved = None;
                }
                JournalRecord::OpResolved {
                    logical_op_id,
                    resolution,
                    note,
                    result,
                    ..
                } => {
                    prior.carried_records.push(rec.clone());
                    if let Some(entry) = prior.op_states.get_mut(logical_op_id) {
                        entry.resolved = Some(*resolution);
                        match resolution {
                            AmbiguousResolution::ConfirmCompleted => {
                                entry.status = OpStatus::CompletedSynced;
                                if result.is_some() {
                                    entry.result = result.clone();
                                }
                                entry.error = None;
                            }
                            AmbiguousResolution::ConfirmNoEffectRetry => {
                                entry.status = OpStatus::ConfirmedFailedNoEffect;
                                entry.error = note.clone();
                            }
                            AmbiguousResolution::Abort => {
                                entry.status = OpStatus::ConfirmedFailedNoEffect;
                                entry.error = note.clone().or_else(|| Some("aborted by user".to_owned()));
                            }
                        }
                    }
                }
                JournalRecord::KvWrite {
                    key,
                    kv_key,
                    expected_rev,
                    new_rev,
                    deleted,
                    value_hash,
                    ..
                } => {
                    prior.carried_records.push(rec.clone());
                    prior.kv_writes.insert(
                        key.clone(),
                        PriorKvWrite {
                            kv_key: kv_key.clone(),
                            expected_rev: *expected_rev,
                            new_rev: *new_rev,
                            deleted: *deleted,
                            value_hash: value_hash.clone(),
                        },
                    );
                }
                JournalRecord::KvRead { .. } => {
                    prior.carried_records.push(rec.clone());
                }
                JournalRecord::Restoring { .. }
                | JournalRecord::Restored { .. }
                | JournalRecord::Resumed { .. } => {}
            }
        }
        prior.order.sort_by(|a, b| canonical_key_cmp(a, b));
        for (idx, key) in prior.order.iter().enumerate() {
            if let Some(entry) = prior.results.get_mut(key) {
                entry.order_index = idx;
            } else if prior.first_invalid_index.is_none() {
                prior.first_invalid_index = Some(idx);
            }
        }
        prior
    }

    pub fn unresolved_ambiguous_ops(&self) -> Vec<AmbiguousOpRecord> {
        self.op_states
            .values()
            .filter(|op| {
                op.status == OpStatus::AmbiguousPaused
                    || (op.status == OpStatus::IntentPersisted
                        && op.replay_class == ReplayClass::SideEffecting)
            })
            .map(|op| AmbiguousOpRecord {
                logical_op_id: op.logical_op_id.clone(),
                attempt_id: op.attempt_id.clone(),
                idempotency_key: op.idempotency_key.clone(),
                call_key: op.call_key.clone(),
                tool_name: op.tool_name.clone(),
                reason: op.error.clone().unwrap_or_else(|| {
                    "prior side-effecting op left in IntentPersisted/AmbiguousPaused".to_owned()
                }),
            })
            .collect()
    }

    pub fn lookup(&self, key: &str, input_hash: &str) -> Option<Value> {
        let entry = self.results.get(key)?;
        if entry.input_hash != input_hash {
            return None;
        }
        if let Some(limit) = self.first_invalid_index
            && entry.order_index >= limit
        {
            return None;
        }
        Some(entry.value.clone())
    }
}

pub fn check_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if openo1_tools::project_file::linked(&meta) {
                return Err(format!(
                    "refusing to use symlinked workflow path: {}",
                    path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "failed inspecting workflow path {}: {e}",
                path.display()
            ));
        }
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && !parent.as_os_str().is_empty()
        && let (Ok(canon_path), Ok(canon_parent)) = (fs::canonicalize(path), fs::canonicalize(parent))
        && canon_path != canon_parent.join(name)
    {
        return Err(format!(
            "refusing to use redirected workflow path: {}",
            path.display()
        ));
    }
    Ok(())
}

pub fn check_single_link(file: &std::fs::File, path: &Path) -> Result<(), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("failed inspecting workflow file {}: {e}", path.display()))?;
    if !meta.is_file() || openo1_tools::project_file::linked(&meta) {
        return Err(format!(
            "refusing to use non-regular or redirected workflow file: {}",
            path.display()
        ));
    }
    match openo1_tools::project_file::single_link(file) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "refusing to use hard-linked workflow path: {}",
            path.display()
        )),
        Err(e) => Err(format!(
            "failed verifying link count for workflow file {}: {e}",
            path.display()
        )),
    }
}

/// Validates existing path components from `path` upward through missing segments
/// before creating any directory, refusing symlinks and Windows junctions.
pub fn ensure_safe_dir(path: &Path) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut cur = path;
    while !cur.as_os_str().is_empty() {
        match fs::symlink_metadata(cur) {
            Ok(meta) => {
                if openo1_tools::project_file::linked(&meta) {
                    return Err(format!(
                        "refusing to use symlinked workflow path: {}",
                        cur.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "workflow directory path is not a directory: {}",
                        cur.display()
                    ));
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur);
                match cur.parent() {
                    Some(p) if p != cur => cur = p,
                    _ => break,
                }
            }
            Err(e) => {
                return Err(format!(
                    "failed inspecting workflow dir {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    for dir in missing.into_iter().rev() {
        check_not_symlink(dir)?;
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "failed creating workflow dir {}: {e}",
                    dir.display()
                ));
            }
        }
        check_not_symlink(dir)?;
        let meta = fs::symlink_metadata(dir)
            .map_err(|e| format!("failed inspecting workflow dir {}: {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!(
                "workflow directory path is not a directory: {}",
                dir.display()
            ));
        }
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        check_not_symlink(parent)?;
    }
    check_not_symlink(path)
}

/// Safely creates and validates `base/<subdirs...>` one component at a time.
pub fn ensure_safe_dir_chain(base: &Path, subdirs: &[&str]) -> Result<PathBuf, String> {
    ensure_safe_dir(base)?;
    let mut cur = base.to_path_buf();
    for seg in subdirs {
        if !openo1_tools::project_file::valid_path_component(seg) {
            return Err(format!("invalid workflow directory segment: {seg}"));
        }
        cur.push(seg);
        check_not_symlink(&cur)?;
        match fs::create_dir(&cur) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "failed creating workflow dir {}: {e}",
                    cur.display()
                ));
            }
        }
        check_not_symlink(&cur)?;
        let meta = fs::symlink_metadata(&cur)
            .map_err(|e| format!("failed inspecting workflow dir {}: {e}", cur.display()))?;
        if !meta.is_dir() {
            return Err(format!(
                "workflow directory path is not a directory: {}",
                cur.display()
            ));
        }
    }
    Ok(cur)
}

pub fn hash_agent_input(prompt: &str, canonical_opts: &Value) -> String {
    let payload = serde_json::json!({
        "prompt": prompt,
        "opts": canonical_opts,
    });
    sha256_hex(payload.to_string().as_bytes())
}

struct ResumeState {
    prior: Option<PriorJournal>,
    diverged_at: Option<usize>,
    diverged_key: Option<String>,
    replayed_count: usize,
}

/// Thread-safe append-only journal writer and positional replay gate.
#[derive(Clone)]
pub struct WorkflowJournal {
    path: PathBuf,
    run_id: String,
    lineage_id: String,
    writer: Arc<StdMutex<JournalInner>>,
}

struct JournalInner {
    file: std::fs::File,
    resume: ResumeState,
}

#[derive(Debug, Clone, Copy)]
pub struct ResultMetrics {
    pub usage_tokens: u64,
    pub tool_calls: usize,
    pub duration_ms: u64,
}

impl WorkflowJournal {
    pub fn open(
        run_dir: &Path,
        run_id: &str,
        resume_from_path: Option<(&str, &Path)>,
    ) -> Result<Self, String> {
        if let Some(parent) = run_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            if let Some(grandparent) = parent.parent()
                && !grandparent.as_os_str().is_empty()
            {
                check_not_symlink(grandparent)?;
            }
            check_not_symlink(parent)?;
        }
        ensure_safe_dir(run_dir)?;
        let path = run_dir.join("journal.jsonl");
        check_not_symlink(&path)?;
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.is_file()
        {
            return Err(format!(
                "workflow journal path is not a regular file: {}",
                path.display()
            ));
        }

        let prior = match resume_from_path {
            Some((from_id, prior_path)) => Some((from_id.to_owned(), load_prior_journal(prior_path)?)),
            None => None,
        };

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("could not open workflow journal {}: {e}", path.display()))?;
        check_single_link(&file, &path)?;

        // Detect and repair torn trailing line if file already existed with content.
        // Truncate the unparseable tail bytes before appending `Resumed` so the
        // repaired file remains valid JSONL on subsequent `load_prior_journal` reads.
        let len = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("failed seeking workflow journal: {e}"))?;
        if len > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))
                .and_then(|_| file.read_exact(&mut last))
                .map_err(|e| format!("failed checking workflow journal tail: {e}"))?;
            if last[0] != b'\n' {
                let mut scan_end = len;
                let mut line_start = 0u64;
                while scan_end > 0 {
                    let step = scan_end.min(4096);
                    let start = scan_end - step;
                    let mut chunk = vec![0u8; step as usize];
                    file.seek(SeekFrom::Start(start))
                        .and_then(|_| file.read_exact(&mut chunk))
                        .map_err(|e| format!("failed scanning workflow journal tail: {e}"))?;
                    if let Some(pos) = chunk.iter().rposition(|&b| b == b'\n') {
                        line_start = start + pos as u64 + 1;
                        break;
                    }
                    scan_end = start;
                }
                let tail_len = (len - line_start) as usize;
                let mut tail = vec![0u8; tail_len];
                file.seek(SeekFrom::Start(line_start))
                    .and_then(|_| file.read_exact(&mut tail))
                    .map_err(|e| format!("failed reading workflow journal tail: {e}"))?;
                let tail_valid = std::str::from_utf8(&tail)
                    .ok()
                    .map(str::trim)
                    .is_some_and(|s| s.is_empty() || serde_json::from_str::<JournalRecord>(s).is_ok());
                if tail_valid {
                    file.seek(SeekFrom::End(0))
                        .and_then(|_| file.write_all(b"\n"))
                        .map_err(|e| format!("failed terminating workflow journal line: {e}"))?;
                } else {
                    // On Windows, handles opened with `append(true)` lack `FILE_WRITE_DATA`
                    // so `set_len` fails with os error 5. Truncate via a separate write handle
                    // (guarded by symlink/link checks), then append `Resumed` on the append handle.
                    check_not_symlink(&path)?;
                    let trunc_file = OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .map_err(|e| {
                            format!("failed opening workflow journal for truncation: {e}")
                        })?;
                    check_single_link(&trunc_file, &path)?;
                    trunc_file
                        .set_len(line_start)
                        .and_then(|()| trunc_file.sync_data())
                        .map_err(|e| {
                            format!("failed truncating torn workflow journal line: {e}")
                        })?;
                    drop(trunc_file);
                    file.seek(SeekFrom::End(0))
                        .map_err(|e| format!("failed seeking repaired workflow journal: {e}"))?;
                    write_record(
                        &mut file,
                        &JournalRecord::Resumed {
                            run_id: run_id.to_owned(),
                            reason: "repaired_torn_tail".to_owned(),
                            ts_ms: crate::types::now_epoch_ms(),
                        },
                    )?;
                }
            }
        }

        let mut replayed_records = Vec::new();
        let (prior_journal, lineage_id) = if let Some((from_id, (_records, pj))) = prior {
            let lin_id = pj
                .lineage_id
                .clone()
                .unwrap_or_else(|| format!("lin_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
            write_record(
                &mut file,
                &JournalRecord::Restoring {
                    run_id: run_id.to_owned(),
                    from_run_id: from_id,
                    ts_ms: crate::types::now_epoch_ms(),
                },
            )?;
            write_record(
                &mut file,
                &JournalRecord::Lineage {
                    workflow_lineage_id: lin_id.clone(),
                    workflow_run_id: run_id.to_owned(),
                    ts_ms: crate::types::now_epoch_ms(),
                },
            )?;
            // Copy intact prefix records verbatim so this run's journal is self-contained.
            let stop = pj.first_invalid_index.unwrap_or(pj.order.len());
            for key in pj.order.iter().take(stop) {
                if let Some(res) = pj.results.get(key) {
                    let rec = JournalRecord::Result {
                        key: key.clone(),
                        input_hash: res.input_hash.clone(),
                        label: res.label.clone(),
                        value: res.value.clone(),
                        usage_tokens: res.usage_tokens,
                        tool_calls: res.tool_calls,
                        duration_ms: res.duration_ms,
                        kv_deps: res.kv_deps.clone(),
                        ts_ms: crate::types::now_epoch_ms(),
                    };
                    write_record(&mut file, &rec)?;
                    replayed_records.push(key.clone());
                }
            }
            // Carry forward durable op states and KV journal history across resumes.
            for carried in &pj.carried_records {
                write_record(&mut file, carried)?;
            }
            write_record(
                &mut file,
                &JournalRecord::Restored {
                    run_id: run_id.to_owned(),
                    replayed: replayed_records.len(),
                    ts_ms: crate::types::now_epoch_ms(),
                },
            )?;
            (Some(pj), lin_id)
        } else {
            let lin_id = format!("lin_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            write_record(
                &mut file,
                &JournalRecord::Lineage {
                    workflow_lineage_id: lin_id.clone(),
                    workflow_run_id: run_id.to_owned(),
                    ts_ms: crate::types::now_epoch_ms(),
                },
            )?;
            (None, lin_id)
        };

        let diverged_at = prior_journal.as_ref().and_then(|p| p.first_invalid_index);
        let diverged_key = prior_journal.as_ref().and_then(|p| {
            p.first_invalid_index
                .and_then(|idx| p.order.get(idx).cloned())
        });
        Ok(Self {
            path,
            run_id: run_id.to_owned(),
            lineage_id,
            writer: Arc::new(StdMutex::new(JournalInner {
                file,
                resume: ResumeState {
                    prior: prior_journal,
                    diverged_at,
                    diverged_key,
                    replayed_count: 0,
                },
            })),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn lineage_id(&self) -> &str {
        &self.lineage_id
    }

    pub fn prior_op_state(&self, logical_op_id: &str) -> Option<PriorOpState> {
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resume
            .prior
            .as_ref()
            .and_then(|p| p.op_states.get(logical_op_id).cloned())
    }

    pub fn prior_unresolved_ambiguous(&self) -> Vec<AmbiguousOpRecord> {
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resume
            .prior
            .as_ref()
            .map(PriorJournal::unresolved_ambiguous_ops)
            .unwrap_or_default()
    }

    pub fn prior_kv_write(&self, key: &str) -> Option<PriorKvWrite> {
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resume
            .prior
            .as_ref()
            .and_then(|p| p.kv_writes.get(key).cloned())
    }

    pub fn replayed_count(&self) -> usize {
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resume
            .replayed_count
    }

    /// Checks positional cache for `(key, input_hash)`. On the first mismatch
    /// or newly inserted call in canonical order, latches `diverged_at` and
    /// `diverged_key` so all subsequent calls run live.
    pub fn try_replay(&self, key: &str, input_hash: &str) -> Option<Value> {
        self.try_replay_with_kv(key, input_hash, None)
    }

    /// Positional cache lookup that also validates all recorded KV dependency
    /// versions against the live Work-scoped `kv_store.json`.
    pub fn try_replay_with_kv(
        &self,
        key: &str,
        input_hash: &str,
        workflow_dir: Option<&Path>,
    ) -> Option<Value> {
        let mut inner = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let diverged_at = inner.resume.diverged_at;
        let diverged_key = inner.resume.diverged_key.clone();
        if let Some(ref dk) = diverged_key
            && canonical_key_cmp(key, dk) != std::cmp::Ordering::Less
        {
            return None;
        }
        enum Lookup {
            Hit(Value),
            Mismatch(usize),
            Missing(usize),
        }
        let outcome = {
            let prior = inner.resume.prior.as_ref()?;
            match prior.results.get(key) {
                Some(cached) if cached.input_hash == input_hash => {
                    if let Some(div) = diverged_at
                        && cached.order_index >= div
                    {
                        return None;
                    }
                    let kv_valid = if cached.kv_deps.is_empty() {
                        true
                    } else if let Some(dir) = workflow_dir {
                        cached.kv_deps.iter().all(|dep| {
                            kv_store_get_versioned(dir, &dep.kv_key)
                                .map(|live| dep.matches_live(&live))
                                .unwrap_or(false)
                        })
                    } else {
                        false
                    };
                    if kv_valid {
                        Lookup::Hit(cached.value.clone())
                    } else {
                        Lookup::Mismatch(cached.order_index)
                    }
                }
                Some(cached) => Lookup::Mismatch(cached.order_index),
                None => {
                    let insert_idx = prior
                        .order
                        .iter()
                        .position(|k| canonical_key_cmp(k, key) != std::cmp::Ordering::Less)
                        .unwrap_or(prior.order.len());
                    Lookup::Missing(insert_idx)
                }
            }
        };
        match outcome {
            Lookup::Hit(val) => {
                inner.resume.replayed_count += 1;
                Some(val)
            }
            Lookup::Mismatch(idx) | Lookup::Missing(idx) => {
                inner.resume.diverged_at = Some(
                    inner
                        .resume
                        .diverged_at
                        .map_or(idx, |prev| prev.min(idx)),
                );
                let replace_key = inner
                    .resume
                    .diverged_key
                    .as_deref()
                    .is_none_or(|prev| canonical_key_cmp(key, prev) == std::cmp::Ordering::Less);
                if replace_key {
                    inner.resume.diverged_key = Some(key.to_owned());
                }
                None
            }
        }
    }

    pub fn append_started(&self, key: &str, input_hash: &str, label: &str) {
        let _ = self.append_checked(JournalRecord::Started {
            key: key.to_owned(),
            input_hash: input_hash.to_owned(),
            label: label.to_owned(),
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    pub fn append_result(
        &self,
        key: &str,
        input_hash: &str,
        label: &str,
        value: &Value,
        metrics: ResultMetrics,
    ) {
        self.append_result_with_kv_deps(key, input_hash, label, value, metrics, Vec::new());
    }

    pub fn append_result_with_kv_deps(
        &self,
        key: &str,
        input_hash: &str,
        label: &str,
        value: &Value,
        metrics: ResultMetrics,
        kv_deps: Vec<KvReadDep>,
    ) {
        let _ = self.append_checked(JournalRecord::Result {
            key: key.to_owned(),
            input_hash: input_hash.to_owned(),
            label: label.to_owned(),
            value: value.clone(),
            usage_tokens: metrics.usage_tokens,
            tool_calls: metrics.tool_calls,
            duration_ms: metrics.duration_ms,
            kv_deps,
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    pub fn append_failed(&self, key: &str, input_hash: &str, label: &str, error: &str) {
        let _ = self.append_checked(JournalRecord::Failed {
            key: key.to_owned(),
            input_hash: input_hash.to_owned(),
            label: label.to_owned(),
            error: error.to_owned(),
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_op_intent(
        &self,
        logical_op_id: &str,
        attempt_id: &str,
        attempt: u32,
        idempotency_key: &str,
        call_key: &str,
        tool_name: &str,
        input_fingerprint: &str,
        replay_class: ReplayClass,
    ) -> Result<(), String> {
        self.append_checked(JournalRecord::OpIntent {
            logical_op_id: logical_op_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            attempt,
            idempotency_key: idempotency_key.to_owned(),
            call_key: call_key.to_owned(),
            tool_name: tool_name.to_owned(),
            input_fingerprint: input_fingerprint.to_owned(),
            replay_class,
            ts_ms: crate::types::now_epoch_ms(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_op_outcome(
        &self,
        logical_op_id: &str,
        attempt_id: &str,
        attempt: u32,
        status: OpStatus,
        call_key: &str,
        tool_name: &str,
        input_fingerprint: &str,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<(), String> {
        self.append_checked(JournalRecord::OpOutcome {
            logical_op_id: logical_op_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            attempt,
            status,
            call_key: call_key.to_owned(),
            tool_name: tool_name.to_owned(),
            input_fingerprint: input_fingerprint.to_owned(),
            result,
            error,
            ts_ms: crate::types::now_epoch_ms(),
        })
    }

    pub fn append_kv_read(&self, key: &str, snap: &KvReadSnapshot) {
        let _ = self.append_checked(JournalRecord::KvRead {
            key: key.to_owned(),
            kv_key: snap.kv_key.clone(),
            existed: snap.existed,
            rev: snap.rev,
            value_hash: snap.value_hash.clone(),
            tombstone_floor_rev: snap.tombstone_floor_rev,
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    pub fn append_kv_write(
        &self,
        key: &str,
        kv_key: &str,
        expected_rev: Option<u64>,
        new_rev: u64,
        deleted: bool,
        value_hash: &str,
    ) -> Result<(), String> {
        self.append_checked(JournalRecord::KvWrite {
            key: key.to_owned(),
            kv_key: kv_key.to_owned(),
            expected_rev,
            new_rev,
            deleted,
            value_hash: value_hash.to_owned(),
            ts_ms: crate::types::now_epoch_ms(),
        })
    }

    fn append_checked(&self, rec: JournalRecord) -> Result<(), String> {
        let mut inner = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let res = write_record(&mut inner.file, &rec);
        if let Err(ref err) = res {
            tracing::warn!(path = %self.path.display(), %err, "failed appending workflow journal record");
        }
        res
    }
}

/// Persists an explicit user adjudication for an `AmbiguousPaused` operation with `sync_data()`.
pub fn resolve_ambiguous_op(
    journal_path: &Path,
    logical_op_id: &str,
    resolution: AmbiguousResolution,
    resolved_by: &str,
    note: Option<String>,
    result: Option<Value>,
) -> Result<(), String> {
    check_not_symlink(journal_path)?;
    let mut file = OpenOptions::new()
        .append(true)
        .open(journal_path)
        .map_err(|e| format!("failed opening workflow journal {}: {e}", journal_path.display()))?;
    check_single_link(&file, journal_path)?;
    write_record(
        &mut file,
        &JournalRecord::OpResolved {
            logical_op_id: logical_op_id.to_owned(),
            resolution,
            resolved_by: resolved_by.to_owned(),
            note,
            result,
            ts_ms: crate::types::now_epoch_ms(),
        },
    )
}

fn write_record(file: &mut std::fs::File, rec: &JournalRecord) -> Result<(), String> {
    let mut line = serde_json::to_string(rec).map_err(|e| e.to_string())?;
    line.push('\n');
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed writing workflow journal: {e}"))?;
    file.flush()
        .map_err(|e| format!("failed flushing workflow journal: {e}"))?;
    if rec.requires_sync() {
        file.sync_data()
            .map_err(|e| format!("failed syncing workflow journal: {e}"))?;
    }
    Ok(())
}

pub fn load_prior_journal(path: &Path) -> Result<(Vec<JournalRecord>, PriorJournal), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        if let Some(grandparent) = parent.parent()
            && !grandparent.as_os_str().is_empty()
        {
            check_not_symlink(grandparent)?;
        }
        check_not_symlink(parent)?;
    }
    check_not_symlink(path)?;
    let mut file = std::fs::File::open(path).map_err(|e| {
        format!(
            "Could not restore the journal for workflow run ({}): {e}",
            path.display()
        )
    })?;
    check_single_link(&file, path)?;
    let mut content = String::new();
    file.read_to_string(&mut content).map_err(|e| {
        format!(
            "Could not restore the journal for workflow run ({}): {e}",
            path.display()
        )
    })?;
    let mut records = Vec::new();
    let lines: Vec<&str> = content.lines().collect();
    // Ignore trailing blank/whitespace lines (e.g. `\n\n` left after repairing a torn tail)
    // so a torn final record is still recognized as the last non-empty line.
    let last_non_empty = lines.iter().rposition(|l| !l.trim().is_empty());
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalRecord>(trimmed) {
            Ok(rec) => records.push(rec),
            Err(err) => {
                // Tolerate a corrupted final non-empty line (matches crash recovery).
                if last_non_empty == Some(idx) {
                    tracing::warn!(path = %path.display(), %err, "ignoring torn final journal line");
                    break;
                }
                return Err(format!(
                    "corrupted workflow journal at line {}: {err}",
                    idx + 1
                ));
            }
        }
    }
    let mut restoring_open = false;
    for rec in &records {
        match rec {
            JournalRecord::Restoring { .. } => restoring_open = true,
            JournalRecord::Restored { .. } => restoring_open = false,
            _ => {}
        }
    }
    if restoring_open {
        return Err(format!(
            "Could not restore the journal ({}): previous restore did not complete",
            path.display()
        ));
    }
    let prior = PriorJournal::from_records(&records);
    Ok((records, prior))
}
