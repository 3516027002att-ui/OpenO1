//! Append-only positional resume cache (`journal.jsonl`) for dynamic workflows.
//!
//! Uses deterministic hierarchical call keys (e.g. `0`, `1/par[0]/0`,
//! `2/pipe[1]/s[0]/0`) so concurrent `parallel()`/`pipeline()` completions never
//! swap cache positions across runs. Rejects symlinked journal paths and
//! repairs torn trailing lines with a `resumed` marker.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;

use openo1_tools::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalRecord {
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
        ts_ms: u64,
    },
    Failed {
        key: String,
        input_hash: String,
        label: String,
        error: String,
        ts_ms: u64,
    },
}

#[derive(Debug, Clone)]
pub struct CachedAgentResult {
    pub input_hash: String,
    pub label: String,
    pub value: Value,
    pub usage_tokens: u64,
    pub tool_calls: usize,
    pub duration_ms: u64,
    pub order_index: usize,
}

#[derive(Debug, Default)]
pub struct PriorJournal {
    pub order: Vec<String>,
    pub results: HashMap<String, CachedAgentResult>,
    pub failed_keys: Vec<String>,
    pub first_invalid_index: Option<usize>,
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
        let len = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("failed seeking workflow journal: {e}"))?;
        if len > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))
                .and_then(|_| file.read_exact(&mut last))
                .map_err(|e| format!("failed checking workflow journal tail: {e}"))?;
            if last[0] != b'\n' {
                file.write_all(b"\n")
                    .map_err(|e| format!("failed repairing torn workflow journal line: {e}"))?;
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

        let mut replayed_records = Vec::new();
        let prior_journal = if let Some((from_id, (_records, pj))) = prior {
            write_record(
                &mut file,
                &JournalRecord::Restoring {
                    run_id: run_id.to_owned(),
                    from_run_id: from_id,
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
                        ts_ms: crate::types::now_epoch_ms(),
                    };
                    write_record(&mut file, &rec)?;
                    replayed_records.push(key.clone());
                }
            }
            write_record(
                &mut file,
                &JournalRecord::Restored {
                    run_id: run_id.to_owned(),
                    replayed: replayed_records.len(),
                    ts_ms: crate::types::now_epoch_ms(),
                },
            )?;
            Some(pj)
        } else {
            None
        };

        let diverged_at = prior_journal.as_ref().and_then(|p| p.first_invalid_index);
        let diverged_key = prior_journal.as_ref().and_then(|p| {
            p.first_invalid_index
                .and_then(|idx| p.order.get(idx).cloned())
        });
        Ok(Self {
            path,
            run_id: run_id.to_owned(),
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
                    Lookup::Hit(cached.value.clone())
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
        self.append(JournalRecord::Started {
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
        self.append(JournalRecord::Result {
            key: key.to_owned(),
            input_hash: input_hash.to_owned(),
            label: label.to_owned(),
            value: value.clone(),
            usage_tokens: metrics.usage_tokens,
            tool_calls: metrics.tool_calls,
            duration_ms: metrics.duration_ms,
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    pub fn append_failed(&self, key: &str, input_hash: &str, label: &str, error: &str) {
        self.append(JournalRecord::Failed {
            key: key.to_owned(),
            input_hash: input_hash.to_owned(),
            label: label.to_owned(),
            error: error.to_owned(),
            ts_ms: crate::types::now_epoch_ms(),
        });
    }

    fn append(&self, rec: JournalRecord) {
        let mut inner = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(err) = write_record(&mut inner.file, &rec) {
            tracing::warn!(path = %self.path.display(), %err, "failed appending workflow journal record");
        }
    }
}

fn write_record(file: &mut std::fs::File, rec: &JournalRecord) -> Result<(), String> {
    let mut line = serde_json::to_string(rec).map_err(|e| e.to_string())?;
    line.push('\n');
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed writing workflow journal: {e}"))?;
    let _ = file.flush();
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
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalRecord>(trimmed) {
            Ok(rec) => records.push(rec),
            Err(err) => {
                // Tolerate a corrupted trailing line (matches crash recovery).
                if idx + 1 == lines.len() {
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
