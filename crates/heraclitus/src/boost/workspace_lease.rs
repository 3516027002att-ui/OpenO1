use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;

use openo1_apply_patch::normalize_lexical;
use openo1_apply_patch::parse_patch;
use openo1_protocol::ResponseItem;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::PatchObserver;
use openo1_tools::ResourceCoordinator;
use openo1_tools::ResourcePriority;
use openo1_tools::Sha256Hasher;
use openo1_tools::WorkspaceCleanlinessSnapshot;
use openo1_tools::WorkspaceLockManager;
use openo1_tools::sha256_file_streaming;
use openo1_tools::sha256_hex;
use serde::Deserialize;
use serde::Serialize;
use similar::ChangeTag;
use similar::TextDiff;
use thiserror::Error;
use uuid::Uuid;

use crate::store::ArtifactStore;
use crate::store::StoreError;
use crate::types::WorkspaceIsolationMode;
use crate::types::now_epoch_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Created,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeEntry {
    /// POSIX-normalized relative path from workspace_root (e.g. `src/main.rs`).
    pub rel_path: String,
    pub kind: FileChangeKind,
    /// Content-addressed artifact ID before this Work first touched the file (`None` if created).
    pub before_artifact_id: Option<String>,
    /// SHA-256 of bytes before this Work first touched the file (`None` if created).
    pub before_sha256: Option<String>,
    /// Content-addressed artifact ID after this Work's latest write (`None` if deleted).
    pub after_artifact_id: Option<String>,
    /// SHA-256 of bytes after this Work's latest write (`None` if deleted).
    pub after_sha256: Option<String>,
    pub updated_at_ms: u64,
    /// Only runtime-observed, contiguous writes may be undone. Legacy and
    /// scan-only entries have no proof that this Work performed the write.
    #[serde(default)]
    pub rollback_eligible: bool,
}

impl FileChangeEntry {
    pub(super) fn can_rollback(&self) -> bool {
        fn complete(id: &Option<String>, sha: &Option<String>) -> bool {
            match (id, sha) {
                (Some(id), Some(sha)) => {
                    sha.len() == 64
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                        && id.strip_prefix("art_") == sha.get(..16)
                }
                (None, None) => true,
                _ => false,
            }
        }
        self.rollback_eligible
            && complete(&self.before_artifact_id, &self.before_sha256)
            && complete(&self.after_artifact_id, &self.after_sha256)
            && self.before_sha256 != self.after_sha256
            && matches!(
                (self.kind, &self.before_sha256, &self.after_sha256),
                (FileChangeKind::Created, None, Some(_))
                    | (FileChangeKind::Deleted, Some(_), None)
                    | (FileChangeKind::Modified, Some(_), Some(_))
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedFileChange {
    pub rel_path: String,
    pub before: Option<(String, String)>,
    pub after: Option<(String, String)>,
}

/// Persist the actual byte slices in the blocking write thread, under the
/// tool's resource guard. Only content addresses cross into the turn state.
pub(super) struct LedgerPatchObserver<F> {
    pub workspace_root: PathBuf,
    pub artifacts: Arc<ArtifactStore>,
    pub publish: F,
}

impl<F: Fn(ObservedFileChange) + Send + Sync> PatchObserver for LedgerPatchObserver<F> {
    fn on_write(&self, path: &Path, before: Option<&[u8]>, after: Option<&[u8]>) {
        if before == after {
            return;
        }
        let capture = || -> Result<ObservedFileChange, LeaseError> {
            let raw = path.to_str().ok_or_else(|| {
                LeaseError::RollbackFailed("patch path cannot be represented in the ledger".into())
            })?;
            let rel_path = normalize_rel_path(&self.workspace_root, raw)?;
            let pair = |kind, bytes: &[u8]| {
                self.artifacts
                    .put_bytes(kind, bytes)
                    .map(|a| (a.artifact_id, a.sha256))
            };
            Ok(ObservedFileChange {
                rel_path,
                before: before.map(|b| pair("work_file_before", b)).transpose()?,
                after: after.map(|b| pair("work_file_after", b)).transpose()?,
            })
        };
        match capture() {
            Ok(change) => (self.publish)(change),
            Err(err) => tracing::warn!(%err, "patch receipt could not be archived"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackConflict {
    pub rel_path: String,
    pub expected_after_sha256: Option<String>,
    pub actual_current_sha256: Option<String>,
    pub before_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackOutcome {
    pub work_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub skipped_already_clean: Vec<String>,
    pub forced_conflicts: Vec<RollbackConflict>,
    pub new_workspace_fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackStopReason {
    Conflict,
    Io,
    Fingerprint,
}

/// Receipts for completed filesystem operations only. A later edit may have
/// changed one of these paths again. No skipped path or fingerprint is claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackPartial {
    pub work_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub forced_conflicts: Vec<RollbackConflict>,
    /// A canonical ledger path, or None if the workspace scan itself failed.
    pub failed_path: Option<String>,
    pub reason: RollbackStopReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffEntry {
    pub rel_path: String,
    pub kind: FileChangeKind,
    pub before_artifact_id: Option<String>,
    pub after_artifact_id: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    #[serde(default)]
    pub rollback_eligible: bool,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub unified_diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDiffSummary {
    pub work_id: String,
    /// Only persisted diffs can be used for reviewed rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    #[serde(default)]
    pub workspace_review_required: bool,
    pub files: Vec<FileDiffEntry>,
    pub total_additions: usize,
    pub total_deletions: usize,
}

/// Work-scoped file mutation ledger recording `(rel_path, before_artifact_id, after_artifact_id)`
/// backed by the content-addressed [`ArtifactStore`]. Enables O(touched files) diffing and
/// CAS conflict-checked rollback without ever clobbering concurrent Works or user edits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFileChangeLedger {
    pub work_id: String,
    pub entries: BTreeMap<String, FileChangeEntry>,
}

impl WorkFileChangeLedger {
    pub fn new(work_id: impl Into<String>) -> Self {
        Self {
            work_id: work_id.into(),
            entries: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn touched_paths(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// Captures pre-mutation bytes for ONLY the given relative paths into `artifacts`,
    /// returning `rel_path -> Option<(artifact_id, sha256)>`.
    pub fn capture_pre_write(
        workspace_root: &Path,
        rel_paths: &[String],
        artifacts: &ArtifactStore,
    ) -> Result<BTreeMap<String, Option<(String, String)>>, LeaseError> {
        let mut captured = BTreeMap::new();
        for raw in rel_paths {
            let rel = normalize_rel_path(workspace_root, raw)?;
            if captured.contains_key(&rel) {
                continue;
            }
            let abs = workspace_root.join(&rel);
            if check_plain_path(workspace_root, &rel)?.is_some() {
                let bytes = fs::read(&abs)?;
                let art = artifacts.put_bytes("work_file_before", &bytes)?;
                captured.insert(rel, Some((art.artifact_id, art.sha256)));
            } else {
                captured.insert(rel, None);
            }
        }
        Ok(captured)
    }

    /// Records post-mutation state for previously captured paths, preserving each file's
    /// original `before_*` across multiple edits within the same Work and collapsing net-zero edits.
    pub fn record_after_write(
        &mut self,
        workspace_root: &Path,
        pre_captured: &BTreeMap<String, Option<(String, String)>>,
        artifacts: &ArtifactStore,
    ) -> Result<(), LeaseError> {
        for (rel, before_pair) in pre_captured {
            let abs = workspace_root.join(rel);
            let after_pair = if check_plain_path(workspace_root, rel)?.is_some() {
                let bytes = fs::read(&abs)?;
                let art = artifacts.put_bytes("work_file_after", &bytes)?;
                Some((art.artifact_id, art.sha256))
            } else {
                None
            };
            self.record_change_pairs(rel, before_pair.clone(), after_pair);
        }
        Ok(())
    }

    /// Directly records a single file change given optional before/after byte slices.
    pub fn record_change(
        &mut self,
        workspace_root: &Path,
        rel_path: &str,
        before_bytes: Option<&[u8]>,
        after_bytes: Option<&[u8]>,
        artifacts: &ArtifactStore,
    ) -> Result<(), LeaseError> {
        let rel = normalize_rel_path(workspace_root, rel_path)?;
        let before_pair = match before_bytes {
            Some(b) => {
                let art = artifacts.put_bytes("work_file_before", b)?;
                Some((art.artifact_id, art.sha256))
            }
            None => None,
        };
        let after_pair = match after_bytes {
            Some(b) => {
                let art = artifacts.put_bytes("work_file_after", b)?;
                Some((art.artifact_id, art.sha256))
            }
            None => None,
        };
        self.record_change_pairs(&rel, before_pair, after_pair);
        Ok(())
    }

    /// A snapshot can show a difference, never who caused it. In particular,
    /// do not rebase the last acknowledged write on an unrelated editor save.
    pub fn record_snapshot_delta(
        &mut self,
        workspace_root: &Path,
        before_hashes: &BTreeMap<String, String>,
        before_artifacts: &BTreeMap<String, (String, String)>,
        artifacts: &ArtifactStore,
    ) -> Result<Vec<String>, LeaseError> {
        let current = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        self.record_snapshot_files(
            workspace_root,
            before_hashes,
            &current.files,
            before_artifacts,
            artifacts,
        )
    }

    pub(super) fn record_snapshot_files(
        &mut self,
        workspace_root: &Path,
        before_hashes: &BTreeMap<String, String>,
        current: &BTreeMap<String, String>,
        before_artifacts: &BTreeMap<String, (String, String)>,
        artifacts: &ArtifactStore,
    ) -> Result<Vec<String>, LeaseError> {
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        Self::reconcile_snapshot_files(
            workspace_root,
            before_hashes,
            current,
            before_artifacts,
            artifacts,
            |visit| {
                visit(self);
                Ok(())
            },
            |path, deleted| {
                if deleted {
                    removed.push(path.to_owned());
                } else {
                    changed.push(path.to_owned());
                }
            },
        )?;
        // Preserve the public result order even though reconciliation walks
        // both sorted snapshots together.
        changed.append(&mut removed);
        Ok(changed)
    }

    /// Directly records pre-computed `(artifact_id, sha256)` pairs for a normalized relative path.
    pub fn record_observed_pair(
        &mut self,
        workspace_root: &Path,
        rel_path: &str,
        before_pair: Option<(String, String)>,
        after_pair: Option<(String, String)>,
    ) -> Result<(), LeaseError> {
        let rel = normalize_rel_path(workspace_root, rel_path)?;
        self.record_change_pairs(&rel, before_pair, after_pair);
        Ok(())
    }

    pub(super) fn record_change_pairs(
        &mut self,
        rel: &str,
        before_pair: Option<(String, String)>,
        after_pair: Option<(String, String)>,
    ) {
        let (before_art, before_sha) = before_pair.unzip();
        let (after_art, after_sha) = after_pair.unzip();
        if before_sha == after_sha {
            return;
        }
        let (original_art, original_sha, eligible) = match self.entries.get(rel) {
            Some(prior) => (
                prior.before_artifact_id.clone(),
                prior.before_sha256.clone(),
                prior.can_rollback() && prior.after_sha256 == before_sha,
            ),
            None => (before_art, before_sha, true),
        };
        self.set_net_change(
            rel,
            original_art,
            original_sha,
            after_art,
            after_sha,
            eligible,
        );
    }

    fn set_net_change(
        &mut self,
        rel: &str,
        before_artifact_id: Option<String>,
        before_sha256: Option<String>,
        after_artifact_id: Option<String>,
        after_sha256: Option<String>,
        rollback_eligible: bool,
    ) {
        if before_sha256 == after_sha256 {
            self.entries.remove(rel);
            return;
        }
        let kind = if before_sha256.is_none() {
            FileChangeKind::Created
        } else if after_sha256.is_none() {
            FileChangeKind::Deleted
        } else {
            FileChangeKind::Modified
        };
        self.entries.insert(
            rel.to_owned(),
            FileChangeEntry {
                rel_path: rel.to_owned(),
                kind,
                before_artifact_id,
                before_sha256,
                after_artifact_id,
                after_sha256,
                updated_at_ms: now_epoch_ms(),
                rollback_eligible,
            },
        );
    }

    /// Builds a structured per-file unified diff for `/v1/works/:id/diff`.
    pub fn compute_structured_diff(
        &self,
        artifacts: &ArtifactStore,
    ) -> Result<WorkDiffSummary, LeaseError> {
        let mut files = Vec::with_capacity(self.entries.len());
        let mut total_additions = 0usize;
        let mut total_deletions = 0usize;

        for entry in self.entries.values() {
            let before_bytes = match &entry.before_artifact_id {
                Some(aid) => artifacts.read_bytes(aid)?,
                None => Vec::new(),
            };
            let after_bytes = match &entry.after_artifact_id {
                Some(aid) => artifacts.read_bytes(aid)?,
                None => Vec::new(),
            };
            let is_binary = before_bytes.contains(&0)
                || after_bytes.contains(&0)
                || std::str::from_utf8(&before_bytes).is_err()
                || std::str::from_utf8(&after_bytes).is_err();

            let incomplete = entry.before_sha256.is_some() != entry.before_artifact_id.is_some()
                || entry.after_sha256.is_some() != entry.after_artifact_id.is_some();
            let (additions, deletions, unified_diff) = if incomplete {
                (
                    0,
                    0,
                    format!("{} 缺少完整的前后内容，仅展示摘要。", entry.rel_path),
                )
            } else if is_binary {
                (
                    0,
                    0,
                    format!(
                        "Binary file {} differs (before={} bytes, after={} bytes)",
                        entry.rel_path,
                        before_bytes.len(),
                        after_bytes.len()
                    ),
                )
            } else {
                let before_text = std::str::from_utf8(&before_bytes).unwrap_or_default();
                let after_text = std::str::from_utf8(&after_bytes).unwrap_or_default();
                let diff = TextDiff::from_lines(before_text, after_text);
                let mut adds = 0usize;
                let mut dels = 0usize;
                for change in diff.iter_all_changes() {
                    match change.tag() {
                        ChangeTag::Insert => adds += 1,
                        ChangeTag::Delete => dels += 1,
                        ChangeTag::Equal => {}
                    }
                }
                let old_header = if entry.before_artifact_id.is_some() {
                    format!("a/{}", entry.rel_path)
                } else {
                    "/dev/null".to_string()
                };
                let new_header = if entry.after_artifact_id.is_some() {
                    format!("b/{}", entry.rel_path)
                } else {
                    "/dev/null".to_string()
                };
                let unified = diff
                    .unified_diff()
                    .context_radius(3)
                    .header(&old_header, &new_header)
                    .to_string();
                (adds, dels, unified)
            };

            total_additions = total_additions.saturating_add(additions);
            total_deletions = total_deletions.saturating_add(deletions);

            files.push(FileDiffEntry {
                rel_path: entry.rel_path.clone(),
                kind: entry.kind,
                before_artifact_id: entry.before_artifact_id.clone(),
                after_artifact_id: entry.after_artifact_id.clone(),
                before_sha256: entry.before_sha256.clone(),
                after_sha256: entry.after_sha256.clone(),
                rollback_eligible: entry.can_rollback(),
                additions,
                deletions,
                is_binary,
                unified_diff,
            });
        }

        Ok(WorkDiffSummary {
            work_id: self.work_id.clone(),
            checkpoint_seq: None,
            checkpoint_sha256: None,
            workspace_review_required: false,
            files,
            total_additions,
            total_deletions,
        })
    }

    /// Check the whole selection, then recheck each target immediately before
    /// publication. Forced rollback needs a reviewed checkpoint and conflict
    /// list, so the unreviewed entry point rejects `force = true`.
    /// Filesystem operations across multiple paths are not atomic. See
    /// [`LeaseError::RollbackPartial`] for the receipts if publication stops.
    pub fn rollback_cas(
        &self,
        workspace_root: &Path,
        artifacts: &ArtifactStore,
        target_paths: Option<&[String]>,
        force: bool,
    ) -> Result<WorkRollbackOutcome, LeaseError> {
        self.rollback_reviewed(workspace_root, artifacts, target_paths, force, None)
    }

    pub(super) fn rollback_reviewed(
        &self,
        workspace_root: &Path,
        artifacts: &ArtifactStore,
        target_paths: Option<&[String]>,
        force: bool,
        expected_conflicts: Option<&[RollbackConflict]>,
    ) -> Result<WorkRollbackOutcome, LeaseError> {
        if force
            && (target_paths.is_none_or(<[String]>::is_empty)
                || expected_conflicts.is_none_or(<[RollbackConflict]>::is_empty))
            || !force && expected_conflicts.is_some()
        {
            return Err(LeaseError::InvalidRollbackRequest(
                "force requires explicit paths and the reviewed conflicts".into(),
            ));
        }
        let selected: Vec<&FileChangeEntry> = match target_paths {
            Some(paths) => {
                if paths.is_empty() {
                    return Err(LeaseError::InvalidRollbackRequest(
                        "empty rollback path list".into(),
                    ));
                }
                let mut set = BTreeSet::new();
                for p in paths {
                    let rel = normalize_rel_path(workspace_root, p).map_err(|_| {
                        LeaseError::InvalidRollbackRequest(format!("invalid rollback path '{p}'"))
                    })?;
                    if !set.insert(rel) {
                        return Err(LeaseError::InvalidRollbackRequest(
                            "duplicate rollback path".into(),
                        ));
                    }
                }
                let mut out = Vec::new();
                for rel in set {
                    let entry = self.entries.get(&rel).ok_or_else(|| {
                        LeaseError::InvalidRollbackRequest(format!(
                            "file '{rel}' is not in Work '{}' change ledger",
                            self.work_id
                        ))
                    })?;
                    if entry.rel_path != rel {
                        return Err(LeaseError::RollbackFailed(
                            "inconsistent ledger path".into(),
                        ));
                    }
                    out.push(entry);
                }
                out
            }
            None => {
                if self
                    .entries
                    .iter()
                    .any(|(rel, entry)| rel != &entry.rel_path)
                {
                    return Err(LeaseError::RollbackFailed(
                        "inconsistent ledger path".into(),
                    ));
                }
                self.entries.values().collect()
            }
        };

        if let Some(entry) = selected.iter().find(|entry| !entry.can_rollback()) {
            return Err(LeaseError::InvalidRollbackRequest(format!(
                "file '{}' is read-only in this Work diff",
                entry.rel_path
            )));
        }
        let mut plan = rollback::Plan::prepare(
            workspace_root,
            artifacts,
            &self.work_id,
            selected,
            expected_conflicts,
        )?;
        plan.verify_all()?;
        let applied = plan.apply()?;
        applied.finish(WorkspaceCleanlinessSnapshot::capture_verified(
            workspace_root,
        ))
    }
}

/// NTFS junctions are reparse points even when is_symlink() returns false.
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Validate from the workspace outward before traversing the next component.
pub(super) fn check_plain_path(
    workspace_root: &Path,
    rel: &str,
) -> Result<Option<fs::Metadata>, LeaseError> {
    let root = fs::symlink_metadata(workspace_root)?;
    if !root.is_dir() || is_link(&root) || normalize_rel_path(workspace_root, rel)? != rel {
        return Err(LeaseError::RollbackFailed(format!(
            "invalid workspace path '{rel}'"
        )));
    }
    let mut path = workspace_root.to_path_buf();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let last = parts.peek().is_none();
        if is_link(&meta) || (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Err(LeaseError::RollbackFailed(format!(
                "unsafe file or ancestor in '{rel}'"
            )));
        }
        if last {
            return Ok(Some(meta));
        }
    }
    Err(LeaseError::RollbackFailed("empty target path".into()))
}

fn current_digest(workspace_root: &Path, rel: &str) -> Result<Option<String>, LeaseError> {
    check_plain_path(workspace_root, rel)?
        .map(|_| sha256_file_streaming(&workspace_root.join(rel)))
        .transpose()
        .map_err(Into::into)
}

pub(crate) fn normalize_rel_path(workspace_root: &Path, raw: &str) -> Result<String, LeaseError> {
    let p = Path::new(raw);
    let rel_path = if p.is_absolute() {
        p.strip_prefix(workspace_root).map_err(|_| {
            LeaseError::RollbackFailed(format!(
                "path '{}' escapes workspace root '{}'",
                raw,
                workspace_root.display()
            ))
        })?
    } else {
        p
    };
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => {
                let part = seg.to_string_lossy();
                // A drive prefix embedded in a later component can reset
                // PathBuf::push. Reject streams and Win32 aliases as well.
                #[cfg(windows)]
                if part.contains(':') || part.ends_with(['.', ' ']) {
                    return Err(LeaseError::RollbackFailed(format!(
                        "unsafe Windows path '{raw}' in file change ledger"
                    )));
                }
                parts.push(part.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(LeaseError::RollbackFailed(format!(
                    "unsafe relative path '{raw}' in file change ledger"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(LeaseError::RollbackFailed(
            "empty relative path in file change ledger".to_string(),
        ));
    }
    Ok(parts.join("/"))
}

/// Extracts candidate target paths grouped per `call_id` from `apply_patch` tool calls in a
/// model response so callers can pre-capture exact `before` artifacts BEFORE execution and
/// reconcile multi-patch steps accurately per call without leaking failed-call captures.
pub fn extract_apply_patch_paths_by_call(items: &[ResponseItem]) -> Vec<(String, Vec<String>)> {
    let mut by_call = Vec::new();
    for item in items {
        let extracted = match item {
            ResponseItem::CustomToolCall {
                call_id,
                name,
                input,
            } if name == "apply_patch" => Some((call_id.clone(), input.clone())),
            ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
            } if name == "apply_patch" => serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| {
                    v.get("patch")
                        .or_else(|| v.get("input"))
                        .and_then(serde_json::Value::as_str)
                        .map(|patch| (call_id.clone(), patch.to_string()))
                }),
            _ => None,
        };
        if let Some((call_id, patch)) = extracted
            && let Ok(parsed) = parse_patch(&patch)
        {
            let mut paths = Vec::new();
            for hunk in parsed.hunks {
                let (src, dst) = hunk.paths();
                paths.push(src.to_string_lossy().into_owned());
                if let Some(d) = dst {
                    paths.push(d.to_string_lossy().into_owned());
                }
            }
            if !paths.is_empty() {
                by_call.push((call_id, paths));
            }
        }
    }
    by_call
}

/// Extracts all candidate target paths from `apply_patch` tool calls in a model response
/// so callers can pre-capture exact `before` artifacts in O(touched files) BEFORE execution.
pub fn extract_apply_patch_paths(items: &[ResponseItem]) -> Vec<String> {
    extract_apply_patch_paths_by_call(items)
        .into_iter()
        .flat_map(|(_, paths)| paths)
        .collect()
}

mod merge_gate;
mod rollback;
mod snapshot;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflictDetails {
    pub reason: String,
    /// Proposed delta for review. No primary files were published.
    pub diff_artifact_id: Option<String>,
}

impl std::fmt::Display for MergeConflictDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)?;
        if let Some(id) = &self.diff_artifact_id {
            write!(f, " (proposed diff {id})")?;
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum LeaseError {
    #[error("workspace lease I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("artifact store error: {0}")]
    ArtifactStore(#[from] StoreError),
    #[error("git worktree operation failed: {0}")]
    GitWorktree(String),
    #[error("merge gate rejected worktree changes due to conflict: {0}")]
    MergeConflict(MergeConflictDetails),
    #[error("merge cancelled before publishing any file")]
    MergeCancelled,
    #[error("merge stopped after publishing {applied:?}: {reason}")]
    MergePartial {
        applied: Vec<String>,
        reason: String,
    },
    #[error("snapshot rollback failed: {0}")]
    RollbackFailed(String),
    #[error("invalid rollback request: {0}")]
    InvalidRollbackRequest(String),
    #[error("rollback CAS conflict on {} file(s): {}", conflicts.len(), format_conflicts(conflicts))]
    RollbackConflict { conflicts: Vec<RollbackConflict> },
    #[error("rollback conflict list has changed since review")]
    RollbackConflictsChanged,
    #[error("rollback stopped after writing files, review the workspace before continuing")]
    RollbackPartial(Box<WorkRollbackPartial>),
}

impl LeaseError {
    pub fn diff_artifact_id(&self) -> Option<&str> {
        match self {
            Self::MergeConflict(details) => details.diff_artifact_id.as_deref(),
            _ => None,
        }
    }
}

fn format_conflicts(conflicts: &[RollbackConflict]) -> String {
    conflicts
        .iter()
        .map(|c| c.rel_path.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone)]
pub struct LeaseRequest {
    pub worker_id: String,
    pub route_id: String,
    pub writable_paths: Vec<PathBuf>,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct WorkspaceLease {
    pub lease_id: String,
    pub worker_id: String,
    pub route_id: String,
    /// Effective working directory for the worker (workspace root OR isolated git worktree).
    pub effective_workdir: PathBuf,
    pub isolation_mode: WorkspaceIsolationMode,
    /// True when contending writers in a non-git directory must run serially.
    pub serialize_execution: bool,
}

#[derive(Debug, Clone)]
pub struct WorkspaceRollbackSnapshot {
    pub snapshot_id: String,
    pub root: PathBuf,
    /// Map of relative path -> original file bytes.
    pub files: BTreeMap<String, Vec<u8>>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct MergeOutcome {
    pub merged_files: Vec<String>,
    pub diff_artifact_id: Option<String>,
    pub new_workspace_fingerprint: String,
}

pub struct WorkspaceLeaseManager {
    workspace_root: PathBuf,
    scratch_root: PathBuf,
    lock_manager: Arc<WorkspaceLockManager>,
    active_worktrees: Mutex<BTreeMap<String, Arc<merge_gate::RegisteredTree>>>,
    snapshots: Mutex<BTreeMap<String, WorkspaceRollbackSnapshot>>,
}

impl WorkspaceLeaseManager {
    pub fn new(
        workspace_root: PathBuf,
        scratch_root: PathBuf,
        lock_manager: Arc<WorkspaceLockManager>,
    ) -> Self {
        Self {
            workspace_root,
            scratch_root,
            lock_manager,
            active_worktrees: Mutex::new(BTreeMap::new()),
            snapshots: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_coordinator(
        workspace_root: PathBuf,
        scratch_root: PathBuf,
        coordinator: Arc<ResourceCoordinator>,
    ) -> Self {
        Self::new(
            workspace_root,
            scratch_root,
            Arc::new(WorkspaceLockManager::from_coordinator(coordinator)),
        )
    }

    pub fn coordinator(&self) -> &Arc<ResourceCoordinator> {
        self.lock_manager.coordinator()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn lock_manager(&self) -> &Arc<WorkspaceLockManager> {
        &self.lock_manager
    }

    /// Acquires isolation leases for a concurrent batch of workers:
    /// - Read-only workers share the workspace directly (`ReadOnlyShared`).
    /// - Writers touching disjoint paths run concurrently on the workspace (`DisjointPathLeases`).
    /// - Writers touching overlapping paths in the same round:
    ///   - Inside a Git repo with a valid `HEAD`: auto-upgrade to temporary `GitWorktree`.
    ///   - Outside Git: serialize the batch using one shared identifier.
    ///     A full rollback snapshot requires an explicit capture request.
    pub fn acquire_batch_leases(
        &self,
        requests: &[LeaseRequest],
    ) -> Result<Vec<WorkspaceLease>, LeaseError> {
        self.acquire_scoped_leases(requests, true)
    }

    /// Without a host command grant, use the existing serialized path for
    /// overlapping writes. Non-overlapping workers retain direct leases.
    pub(crate) fn acquire_scoped_leases(
        &self,
        requests: &[LeaseRequest],
        allow_git: bool,
    ) -> Result<Vec<WorkspaceLease>, LeaseError> {
        let contending_workers = detect_contending_writers(&self.workspace_root, requests);
        let baseline = if !allow_git || contending_workers.is_empty() {
            None
        } else {
            merge_gate::Baseline::capture(&self.workspace_root, &self.scratch_root)?
        };
        let mut leases = Vec::with_capacity(requests.len());
        // Publish only a complete batch. Any earlier worktrees drop on error.
        let mut created = BTreeMap::new();
        let mut serialized_batch = None;
        for req in requests {
            let lease_id = format!("lease_{}", Uuid::new_v4().simple());
            if req.read_only {
                leases.push(WorkspaceLease {
                    lease_id,
                    worker_id: req.worker_id.clone(),
                    route_id: req.route_id.clone(),
                    effective_workdir: self.workspace_root.clone(),
                    isolation_mode: WorkspaceIsolationMode::ReadOnlyShared,
                    serialize_execution: false,
                });
                continue;
            }

            if !contending_workers.contains(&req.worker_id) {
                let normalized_paths: Vec<PathBuf> = req
                    .writable_paths
                    .iter()
                    .map(|p| normalize_under_root(&self.workspace_root, p))
                    .collect();
                leases.push(WorkspaceLease {
                    lease_id,
                    worker_id: req.worker_id.clone(),
                    route_id: req.route_id.clone(),
                    effective_workdir: self.workspace_root.clone(),
                    isolation_mode: WorkspaceIsolationMode::DisjointPathLeases {
                        leased_paths: normalized_paths,
                    },
                    serialize_execution: false,
                });
                continue;
            }

            if let Some(base) = &baseline {
                let tree = base.checkout(req, &lease_id)?;
                let worktree_path = tree.effective_root().to_path_buf();
                created.insert(lease_id.clone(), Arc::new(tree));
                leases.push(WorkspaceLease {
                    worker_id: req.worker_id.clone(),
                    route_id: req.route_id.clone(),
                    effective_workdir: worktree_path.clone(),
                    isolation_mode: WorkspaceIsolationMode::GitWorktree {
                        worktree_path,
                        branch_name: format!("detached-{}", &lease_id[6..14]),
                    },
                    lease_id,
                    serialize_execution: false,
                });
            } else {
                // Keep the wire shape, without manufacturing one copy of all
                // workspace bytes per worker or granting implicit undo rights.
                let snapshot_id = serialized_batch
                    .get_or_insert_with(|| format!("serial_{}", Uuid::new_v4().simple()))
                    .clone();
                leases.push(WorkspaceLease {
                    lease_id,
                    worker_id: req.worker_id.clone(),
                    route_id: req.route_id.clone(),
                    effective_workdir: self.workspace_root.clone(),
                    isolation_mode: WorkspaceIsolationMode::SnapshotSerialized { snapshot_id },
                    serialize_execution: true,
                });
            }
        }

        self.active_worktrees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(created);
        Ok(leases)
    }

    pub fn capture_rollback_snapshot(&self) -> Result<WorkspaceRollbackSnapshot, LeaseError> {
        let clean_snap = WorkspaceCleanlinessSnapshot::capture(&self.workspace_root)?;
        let mut files = BTreeMap::new();
        for rel in clean_snap.files.keys() {
            let abs = self.workspace_root.join(rel);
            if abs.is_file() {
                files.insert(rel.clone(), fs::read(&abs)?);
            }
        }
        let snapshot = WorkspaceRollbackSnapshot {
            snapshot_id: format!("snap_{}", Uuid::new_v4().simple()),
            root: self.workspace_root.clone(),
            files,
            fingerprint: clean_snap.fingerprint,
        };
        self.snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(snapshot.snapshot_id.clone(), snapshot.clone());
        Ok(snapshot)
    }

    /// Computes a human-auditable diff summary between a captured baseline snapshot
    /// and the current primary workspace, for archiving failed routes before rollback.
    pub fn compute_snapshot_diff(&self, snapshot_id: &str) -> Result<Option<String>, LeaseError> {
        let snapshot = self
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(snapshot_id)
            .cloned()
            .ok_or_else(|| {
                LeaseError::RollbackFailed(format!("unknown snapshot_id '{snapshot_id}'"))
            })?;

        let current = WorkspaceCleanlinessSnapshot::capture(&self.workspace_root)?;
        let mut sections = Vec::new();

        for rel in current.files.keys() {
            let abs = self.workspace_root.join(rel);
            let after_bytes = fs::read(&abs).unwrap_or_default();
            match snapshot.files.get(rel) {
                None => {
                    let after_text = String::from_utf8_lossy(&after_bytes);
                    sections.push(format!("+++ ADDED {rel}\n{after_text}"));
                }
                Some(before_bytes) if before_bytes != &after_bytes => {
                    let before_text = String::from_utf8_lossy(before_bytes);
                    let after_text = String::from_utf8_lossy(&after_bytes);
                    sections.push(format!(
                        "--- BEFORE {rel}\n{before_text}\n+++ AFTER {rel}\n{after_text}"
                    ));
                }
                Some(_) => {}
            }
        }
        for (rel, before_bytes) in &snapshot.files {
            if !current.files.contains_key(rel) {
                let before_text = String::from_utf8_lossy(before_bytes);
                sections.push(format!("--- DELETED {rel}\n{before_text}"));
            }
        }

        if sections.is_empty() {
            Ok(None)
        } else {
            Ok(Some(sections.join("\n\n")))
        }
    }

    pub fn rollback_to_snapshot(&self, snapshot_id: &str) -> Result<String, LeaseError> {
        let snapshot = self
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(snapshot_id)
            .cloned()
            .ok_or_else(|| {
                LeaseError::RollbackFailed(format!("unknown snapshot_id '{snapshot_id}'"))
            })?;

        let current = WorkspaceCleanlinessSnapshot::capture(&self.workspace_root)?;
        // Remove any files created after the snapshot
        for rel in current.files.keys() {
            if !snapshot.files.contains_key(rel) {
                let abs = self.workspace_root.join(rel);
                if abs.exists() {
                    let _ = fs::remove_file(&abs);
                }
            }
        }
        // Restore ONLY files whose content actually differs from the snapshot
        for (rel, bytes) in &snapshot.files {
            let expected_sha = sha256_hex(bytes);
            if current.files.get(rel).map(String::as_str) == Some(expected_sha.as_str()) {
                continue;
            }
            let abs = self.workspace_root.join(rel);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&abs, bytes)?;
        }
        let restored = WorkspaceCleanlinessSnapshot::capture(&self.workspace_root)?;
        Ok(restored.fingerprint)
    }

    /// Work-scoped CAS conflict-checked rollback using [`WorkFileChangeLedger`].
    /// Never deletes or overwrites files outside `ledger` (safe under concurrent Works / user edits).
    pub fn rollback_work_cas(
        &self,
        ledger: &WorkFileChangeLedger,
        artifacts: &ArtifactStore,
        target_paths: Option<&[String]>,
        force: bool,
    ) -> Result<WorkRollbackOutcome, LeaseError> {
        ledger.rollback_cas(&self.workspace_root, artifacts, target_paths, force)
    }

    /// Computes a structured per-file unified diff for `ledger` against `artifacts`.
    pub fn diff_work(
        &self,
        ledger: &WorkFileChangeLedger,
        artifacts: &ArtifactStore,
    ) -> Result<WorkDiffSummary, LeaseError> {
        ledger.compute_structured_diff(artifacts)
    }

    /// Compatibility entry point without a caller-provided cancellation token.
    pub async fn merge_worktree_via_gate_locked(
        &self,
        lease: &WorkspaceLease,
        artifacts: Option<&ArtifactStore>,
        ledger: Option<&mut WorkFileChangeLedger>,
    ) -> Result<MergeOutcome, LeaseError> {
        self.merge_worktree_via_gate_cancellable(
            lease,
            artifacts,
            ledger,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    /// Synchronous callers must already own the primary workspace.
    pub fn merge_worktree_via_gate(
        &self,
        lease: &WorkspaceLease,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<MergeOutcome, LeaseError> {
        self.merge_worktree_via_gate_with_ledger(lease, artifacts, None)
    }

    pub fn release_lease(&self, lease: &WorkspaceLease) {
        let Ok(Some(_registered)) = self.registered(lease) else {
            return;
        };
        let removed = self
            .active_worktrees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&lease.lease_id);
        drop(removed);
    }

    pub fn cleanup_all_worktrees(&self) {
        let trees = {
            let mut guard = self
                .active_worktrees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        drop(trees);
    }
}

impl Drop for WorkspaceLeaseManager {
    fn drop(&mut self) {
        self.cleanup_all_worktrees();
    }
}

fn detect_contending_writers(root: &Path, requests: &[LeaseRequest]) -> BTreeSet<String> {
    let writers: Vec<_> = requests.iter().filter(|r| !r.read_only).collect();
    let mut contending = BTreeSet::new();
    if writers.len() < 2 {
        return contending;
    }
    if writers.iter().any(|w| w.writable_paths.is_empty()) {
        // A broad writer overlaps every other writer, but never a reader.
        return writers.into_iter().map(|w| w.worker_id.clone()).collect();
    }

    // Normalize once per path. Appending a separator puts every descendant
    // in the same sorted interval, excluding siblings like "src-old".
    let absolute_root = std::path::absolute(root).unwrap_or_else(|_| root.to_owned());
    let mut paths = Vec::new();
    for writer in writers {
        for path in &writer.writable_paths {
            let mut key = normalize_key(&absolute_root, path);
            key.push('/');
            paths.push((key, writer.worker_id.as_str()));
        }
    }
    paths.sort_unstable();
    paths.dedup();
    // O(P log P) for P paths plus a linear sweep. Only the closest active
    // ancestor matters. More distant owners already met the next owner in
    // the chain when it was pushed, so every affected worker is marked.
    let mut stack: Vec<(&str, &str)> = Vec::new();
    let mut affected = BTreeSet::new();
    for (key, owner) in &paths {
        while stack
            .last()
            .is_some_and(|(prefix, _)| !key.starts_with(*prefix))
        {
            stack.pop();
        }
        if let Some(&(_, previous)) = stack.last()
            && previous != *owner
        {
            affected.insert(previous);
            affected.insert(*owner);
        }
        stack.push((key, *owner));
    }
    contending.extend(affected.into_iter().map(str::to_owned));
    contending
}

fn normalize_under_root(root: &Path, p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    normalize_lexical(&joined)
}

fn normalize_key(root: &Path, p: &Path) -> String {
    let normalized = normalize_under_root(root, p);
    let raw = normalized.to_string_lossy();
    #[cfg(windows)]
    let raw = raw.replace('\\', "/");
    #[cfg(windows)]
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw).to_lowercase();
    raw.trim_end_matches('/').to_owned()
}

fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(24)
        .collect()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn sorted_lease_sweep_agrees_with_component_wise_intersection() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut requests = [
            ("a", vec!["src", "src/nested", "src/nested"]),
            ("b", vec!["src-old", "src/nested/file"]),
            ("c", vec!["src/a", "src/b"]),
            ("d", vec!["srcx", "other/file"]),
            ("e", vec!["other", "src-old/file"]),
            ("f", vec!["unrelated"]),
            ("g", vec!["."]),
            ("h", vec![]),
        ]
        .map(|(id, paths)| LeaseRequest {
            worker_id: id.to_owned(),
            route_id: "route".into(),
            read_only: false,
            writable_paths: paths.into_iter().map(PathBuf::from).collect(),
        });
        requests[2].writable_paths[0] = root.join("src/a");
        for mask in 0..(1 << requests.len()) {
            for (i, req) in requests.iter_mut().enumerate() {
                req.read_only = mask & (1 << i) != 0;
            }
            let mut expected = BTreeSet::new();
            for (i, left) in requests.iter().enumerate() {
                for right in &requests[i + 1..] {
                    if left.read_only || right.read_only {
                        continue;
                    }
                    if left.writable_paths.is_empty()
                        || right.writable_paths.is_empty()
                        || left.writable_paths.iter().any(|a| {
                            let a = normalize_under_root(root, a);
                            right.writable_paths.iter().any(|b| {
                                let b = normalize_under_root(root, b);
                                a.starts_with(&b) || b.starts_with(&a)
                            })
                        })
                    {
                        expected.insert(left.worker_id.clone());
                        expected.insert(right.worker_id.clone());
                    }
                }
            }
            assert_eq!(
                detect_contending_writers(root, &requests),
                expected,
                "{mask}"
            );
        }
    }

    #[test]
    fn disjoint_paths_stay_in_disjoint_lease_mode() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let mgr = WorkspaceLeaseManager::new(
            dir.path().to_path_buf(),
            scratch.path().to_path_buf(),
            Arc::new(WorkspaceLockManager::new()),
        );

        let leases = mgr
            .acquire_batch_leases(&[
                LeaseRequest {
                    worker_id: "w1".into(),
                    route_id: "r1".into(),
                    writable_paths: vec![PathBuf::from("src/a.rs")],
                    read_only: false,
                },
                LeaseRequest {
                    worker_id: "w2".into(),
                    route_id: "r1".into(),
                    writable_paths: vec![PathBuf::from("src/b.rs")],
                    read_only: false,
                },
            ])
            .unwrap();

        assert!(matches!(
            leases[0].isolation_mode,
            WorkspaceIsolationMode::DisjointPathLeases { .. }
        ));
        assert!(matches!(
            leases[1].isolation_mode,
            WorkspaceIsolationMode::DisjointPathLeases { .. }
        ));
        assert!(!leases[0].serialize_execution);
    }

    #[test]
    fn non_git_contention_falls_back_to_snapshot_serialized_and_rolls_back_cleanly() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        fs::write(dir.path().join("shared.txt"), "original\n").unwrap();

        let mgr = WorkspaceLeaseManager::new(
            dir.path().to_path_buf(),
            scratch.path().to_path_buf(),
            Arc::new(WorkspaceLockManager::new()),
        );

        let leases = mgr
            .acquire_batch_leases(&[
                LeaseRequest {
                    worker_id: "w1".into(),
                    route_id: "r1".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
                LeaseRequest {
                    worker_id: "w2".into(),
                    route_id: "r2".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
            ])
            .unwrap();

        let batch = match &leases[0].isolation_mode {
            WorkspaceIsolationMode::SnapshotSerialized { snapshot_id } => snapshot_id.clone(),
            other => panic!("expected SnapshotSerialized, got {other:?}"),
        };
        assert!(leases.iter().all(|lease| lease.serialize_execution));
        assert!(matches!(
            &leases[1].isolation_mode,
            WorkspaceIsolationMode::SnapshotSerialized { snapshot_id } if *snapshot_id == batch
        ));
        assert!(mgr.snapshots.lock().unwrap().is_empty());
        assert!(mgr.rollback_to_snapshot(&batch).is_err());
        let snap_id = mgr.capture_rollback_snapshot().unwrap().snapshot_id;

        // Mutate existing file and add stray file, then roll back
        fs::write(dir.path().join("shared.txt"), "broken edit\n").unwrap();
        fs::write(dir.path().join("stray.txt"), "temp\n").unwrap();
        mgr.rollback_to_snapshot(&snap_id).unwrap();

        assert_eq!(
            fs::read_to_string(dir.path().join("shared.txt")).unwrap(),
            "original\n"
        );
        assert!(!dir.path().join("stray.txt").exists());
    }

    #[test]
    fn git_contention_upgrades_to_worktree_merges_and_blocks_conflicts_with_cleanup() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let repo = dir.path();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .expect("git must be installed");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@openo1.dev"]);
        run_git(&["config", "user.name", "OpenO1 Test"]);
        run_git(&["config", "core.autocrlf", "false"]);
        fs::write(repo.join("shared.txt"), "line1\nline2\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        let artifacts = ArtifactStore::new(scratch.path().join("artifacts")).unwrap();
        let mgr = WorkspaceLeaseManager::new(
            repo.to_path_buf(),
            scratch.path().to_path_buf(),
            Arc::new(WorkspaceLockManager::new()),
        );

        let leases = mgr
            .acquire_batch_leases(&[
                LeaseRequest {
                    worker_id: "w1".into(),
                    route_id: "r1".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
                LeaseRequest {
                    worker_id: "w2".into(),
                    route_id: "r2".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
            ])
            .unwrap();

        let wt1 = match &leases[0].isolation_mode {
            WorkspaceIsolationMode::GitWorktree { worktree_path, .. } => worktree_path.clone(),
            other => panic!("expected GitWorktree, got {other:?}"),
        };
        let wt2 = match &leases[1].isolation_mode {
            WorkspaceIsolationMode::GitWorktree { worktree_path, .. } => worktree_path.clone(),
            other => panic!("expected GitWorktree, got {other:?}"),
        };
        assert!(wt1.is_dir());
        assert!(wt2.is_dir());

        // Worker 1 edits shared.txt -> MergeGate succeeds!
        fs::write(wt1.join("shared.txt"), "line1_from_w1\nline2\n").unwrap();
        let outcome1 = mgr
            .merge_worktree_via_gate(&leases[0], Some(&artifacts))
            .unwrap();
        assert!(outcome1.diff_artifact_id.is_some());
        assert_eq!(
            fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "line1_from_w1\nline2\n"
        );

        // Worker 2 makes a conflicting edit on line1 -> MergeGate FAILS FAST without corrupting repo!
        fs::write(wt2.join("shared.txt"), "line1_conflict_w2\nline2\n").unwrap();
        let err = mgr
            .merge_worktree_via_gate(&leases[1], Some(&artifacts))
            .unwrap_err();
        assert!(matches!(err, LeaseError::MergeConflict(_)));
        assert_eq!(
            fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "line1_from_w1\nline2\n"
        );

        // Release cleans up temporary worktree directories completely!
        mgr.release_lease(&leases[0]);
        mgr.release_lease(&leases[1]);
        assert!(!wt1.exists());
        assert!(!wt2.exists());
    }

    #[test]
    fn git_worktree_preserves_dirty_uncommitted_edits_merges_non_conflicting_and_blocks_conflicts()
    {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let repo = dir.path();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .expect("git must be installed");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@openo1.dev"]);
        run_git(&["config", "user.name", "OpenO1 Test"]);
        run_git(&["config", "core.autocrlf", "false"]);
        fs::write(
            repo.join("shared.txt"),
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
        )
        .unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        // Simulate user's uncommitted dirty changes BEFORE Boost starts!
        fs::write(
            repo.join("shared.txt"),
            "line1_user_uncommitted\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
        )
        .unwrap();
        fs::write(repo.join("user_draft.txt"), "unsaved local note\n").unwrap();

        let artifacts = ArtifactStore::new(scratch.path().join("artifacts")).unwrap();
        let mgr = WorkspaceLeaseManager::new(
            repo.to_path_buf(),
            scratch.path().to_path_buf(),
            Arc::new(WorkspaceLockManager::new()),
        );

        let leases = mgr
            .acquire_batch_leases(&[
                LeaseRequest {
                    worker_id: "w1".into(),
                    route_id: "r1".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
                LeaseRequest {
                    worker_id: "w2".into(),
                    route_id: "r2".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
                LeaseRequest {
                    worker_id: "w3".into(),
                    route_id: "r3".into(),
                    writable_paths: vec![PathBuf::from("shared.txt")],
                    read_only: false,
                },
            ])
            .unwrap();

        let wt1 = leases[0].effective_workdir.clone();
        let wt2 = leases[1].effective_workdir.clone();
        let wt3 = leases[2].effective_workdir.clone();

        // Workers MUST see the user's uncommitted edit and untracked draft!
        assert!(
            fs::read_to_string(wt1.join("shared.txt"))
                .unwrap()
                .starts_with("line1_user_uncommitted\n")
        );
        assert_eq!(
            fs::read_to_string(wt1.join("user_draft.txt")).unwrap(),
            "unsaved local note\n"
        );

        // Worker 1 edits line 8 (far from user's dirty line 1) -> merges cleanly!
        fs::write(
            wt1.join("shared.txt"),
            "line1_user_uncommitted\nline2\nline3\nline4\nline5\nline6\nline7\nline8_from_w1\n",
        )
        .unwrap();
        let out1 = mgr
            .merge_worktree_via_gate(&leases[0], Some(&artifacts))
            .unwrap();
        assert!(out1.diff_artifact_id.is_some());

        // Worker 2 edits line 4 (non-conflicting with both user dirty line 1 & w1 line 8) -> merges cleanly!
        fs::write(
            wt2.join("shared.txt"),
            "line1_user_uncommitted\nline2\nline3\nline4_from_w2\nline5\nline6\nline7\nline8\n",
        )
        .unwrap();
        mgr.merge_worktree_via_gate(&leases[1], Some(&artifacts))
            .unwrap();

        let merged_content = fs::read_to_string(repo.join("shared.txt")).unwrap();
        assert_eq!(
            merged_content,
            "line1_user_uncommitted\nline2\nline3\nline4_from_w2\nline5\nline6\nline7\nline8_from_w1\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("user_draft.txt")).unwrap(),
            "unsaved local note\n"
        );

        // Worker 3 makes a conflicting edit on line 8 -> MergeGate rejects without corrupting primary!
        fs::write(
            wt3.join("shared.txt"),
            "line1_user_uncommitted\nline2\nline3\nline4\nline5\nline6\nline7\nline8_conflict_w3\n",
        )
        .unwrap();
        let err = mgr
            .merge_worktree_via_gate(&leases[2], Some(&artifacts))
            .unwrap_err();
        assert!(matches!(err, LeaseError::MergeConflict(_)));
        assert_eq!(
            fs::read_to_string(repo.join("shared.txt")).unwrap(),
            merged_content
        );

        mgr.cleanup_all_worktrees();
        assert!(!wt1.exists());
        assert!(!wt2.exists());
        assert!(!wt3.exists());
    }
}
