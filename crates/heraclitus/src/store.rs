mod evidence;
mod standard;
pub use evidence::{WorkEvidence, WorkToolReceipt};
pub(crate) use standard::{StandardAppend, StandardDelta};
use std::fs;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use async_trait::async_trait;
use openo1_core::CompactionView;
use openo1_core::ContextManager;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::BudgetMode;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ResponseItem;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::TurnAbortReason;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::RawOutputRecorder;
use openo1_tools::Sha256Hasher;
use openo1_tools::StoredBinaryArtifact;
use openo1_tools::sha256_file_streaming;
use openo1_tools::sha256_hex;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use thiserror::Error;
use uuid::Uuid;

use crate::boost::workspace_lease::WorkFileChangeLedger;
use crate::state::SharedState;
use crate::types::ExecutionReceipt;
use crate::types::WorkExecutionTier;
use crate::types::now_epoch_ms;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("checkpoint integrity mismatch: expected sha256 {expected}, found {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("no checkpoint found for run '{0}'")]
    NotFound(String),
    #[error("checkpoint identity does not match run '{0}'")]
    WrongWork(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub sha256: String,
    pub byte_len: usize,
    pub kind: String,
    pub path: PathBuf,
    pub created_at_ms: u64,
}

/// Content-addressed (SHA-256) atomic artifact store.
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root_dir: PathBuf,
}

impl ArtifactStore {
    pub fn new(root_dir: PathBuf) -> Result<Self, StoreError> {
        fs::create_dir_all(&root_dir)?;
        Ok(Self { root_dir })
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn put_bytes(&self, kind: &str, bytes: &[u8]) -> Result<ArtifactRef, StoreError> {
        self.publish_blob(kind, sha256_hex(bytes), bytes.len(), || {
            let mut temp = tempfile::NamedTempFile::new_in(&self.root_dir)?;
            temp.write_all(bytes)?;
            Ok(temp.into_temp_path())
        })
    }

    /// Hash the exact bytes copied to the store, even if the source changes mid-copy.
    pub(crate) fn put_file(&self, kind: &str, source: &Path) -> Result<ArtifactRef, StoreError> {
        if !fs::symlink_metadata(source)?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "artifact source must be a regular file",
            )
            .into());
        }
        self.put_reader(kind, fs::File::open(source)?, None)
    }

    /// Check measured content before publication. Framed readers must report
    /// premature EOF as an error, including a missing stream terminator.
    pub(crate) fn put_reader(
        &self,
        kind: &str,
        mut source: impl Read,
        expected_sha: Option<&str>,
    ) -> Result<ArtifactRef, StoreError> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root_dir)?;
        let mut hash = Sha256Hasher::new();
        let mut byte_len = 0usize;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = match source.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            byte_len = byte_len.checked_add(n).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::FileTooLarge, "artifact length overflow")
            })?;
            temp.write_all(&chunk[..n])?;
            hash.update(&chunk[..n]);
        }
        let digest = hash.finalize_hex();
        if let Some(expected) = expected_sha
            && digest != expected
        {
            return Err(StoreError::IntegrityMismatch {
                expected: expected.to_owned(),
                actual: digest,
            });
        }
        self.publish_blob(kind, digest, byte_len, || {
            temp.as_file().sync_all()?;
            Ok(temp.into_temp_path())
        })
    }

    fn publish_blob(
        &self,
        kind: &str,
        digest: String,
        byte_len: usize,
        stage: impl FnOnce() -> std::io::Result<tempfile::TempPath>,
    ) -> Result<ArtifactRef, StoreError> {
        let artifact_id = format!("art_{}", &digest[..16]);
        let target = self.root_dir.join(format!("{artifact_id}.blob"));
        // Skip staging a known duplicate. A concurrent writer can still win
        // publication after the check, so never replace an existing blob.
        let existing = if target.try_exists()? {
            true
        } else {
            match stage()?.persist_noclobber(&target) {
                Ok(()) => false,
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => true,
                Err(e) => return Err(e.error.into()),
            }
        };
        if existing {
            // IDs contain only a digest prefix. A length match cannot prove identity.
            let actual = sha256_file_streaming(&self.blob_path(&artifact_id)?)?;
            if actual != digest {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("artifact {artifact_id} expected sha256 {digest}, found {actual}"),
                )
                .into());
            }
        }
        Ok(ArtifactRef {
            artifact_id,
            sha256: digest,
            byte_len,
            kind: kind.to_string(),
            path: target,
            created_at_ms: now_epoch_ms(),
        })
    }

    pub fn put_text(&self, kind: &str, text: &str) -> Result<ArtifactRef, StoreError> {
        self.put_bytes(kind, text.as_bytes())
    }

    pub(crate) fn blob_path(&self, artifact_id: &str) -> Result<PathBuf, StoreError> {
        let valid = artifact_id.strip_prefix("art_").is_some_and(|digest| {
            digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit())
        });
        if !valid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid content-addressed artifact ID",
            )
            .into());
        }
        let target = self.root_dir.join(format!("{artifact_id}.blob"));
        if !fs::symlink_metadata(&target)?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "artifact must be a regular file",
            )
            .into());
        }
        Ok(target)
    }

    pub fn read_bytes(&self, artifact_id: &str) -> Result<Vec<u8>, StoreError> {
        Ok(fs::read(self.blob_path(artifact_id)?)?)
    }

    pub fn read_text(&self, artifact_id: &str) -> Result<String, StoreError> {
        let bytes = self.read_bytes(artifact_id)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[async_trait]
impl RawOutputRecorder for ArtifactStore {
    async fn record_raw_output(
        &self,
        call_id: &str,
        tool_name: &str,
        raw_content: &str,
        metadata: &serde_json::Value,
    ) -> Option<String> {
        let bytes = openo1_tools::ArchivedToolOutput::encode(
            call_id, tool_name, raw_content, metadata,
        )?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.put_bytes("raw_tool_output", &bytes))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|r| r.artifact_id)
    }
}

#[async_trait]
impl BinaryArtifactWriter for ArtifactStore {
    async fn write_binary_artifact(
        &self,
        bytes: &[u8],
        mime_type: &str,
        _filename_hint: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<StoredBinaryArtifact, String> {
        let store = self.clone();
        let payload = bytes.to_vec();
        let kind = mime_type.to_string();
        let saved = tokio::task::spawn_blocking(move || store.put_bytes(&kind, &payload))
            .await
            .map_err(|e| format!("artifact store write task panicked: {e}"))?
            .map_err(|e| format!("artifact store write failed: {e}"))?;
        Ok(StoredBinaryArtifact {
            artifact_id: saved.artifact_id,
            mime_type: mime_type.to_string(),
            byte_len: saved.byte_len as u64,
            sha256: saved.sha256,
            width,
            height,
            local_path: Some(saved.path),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointEnvelope<T> {
    pub run_id: String,
    pub seq: u64,
    pub saved_at_ms: u64,
    pub payload_sha256: String,
    pub payload: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub run_id: String,
    pub seq: u64,
    pub path: PathBuf,
    pub payload_sha256: String,
}

/// A verified projection for diff/rollback. Drop the raw file and all
/// unrelated context before loading any before/after blobs.
#[derive(Debug)]
pub struct WorkLedgerSnapshot {
    pub meta: CheckpointMeta,
    pub workspace_review_required: bool,
    pub ledger: WorkFileChangeLedger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionViewSnapshot {
    pub compacted_through_idx: usize,
    pub summary_item: ResponseItem,
    pub compacted_token_estimate: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_byte_cap: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "StoredContext")]
pub struct ContextSnapshot {
    pub items: Vec<ResponseItem>,
    pub compaction: Option<CompactionViewSnapshot>,
}

// CheckpointStore verifies the exact raw payload before deserializing it. Old
// summaries could contain private reasoning excerpts, so only read the split.
#[derive(Deserialize)]
struct StoredContext {
    items: Vec<ResponseItem>,
    compaction: Option<StoredBoundary>,
}

#[derive(Deserialize)]
struct StoredBoundary {
    compacted_through_idx: usize,
    #[serde(default)]
    summary_byte_cap: Option<usize>,
}

impl From<StoredContext> for ContextSnapshot {
    fn from(stored: StoredContext) -> Self {
        let (idx, cap) = match stored.compaction {
            Some(v) => (Some(v.compacted_through_idx), v.summary_byte_cap),
            None => (None, None),
        };
        Self::from_owned(stored.items, idx, cap)
    }
}

fn is_visible(item: &ResponseItem) -> bool {
    !matches!(item, ResponseItem::Reasoning { .. })
}

fn visible_compaction(
    items: &[ResponseItem],
    split: Option<usize>,
    summary_byte_cap: Option<usize>,
) -> Option<CompactionView> {
    let prefix = items.get(..split?)?;
    if prefix.is_empty() {
        return None;
    }
    let cap = summary_byte_cap
        .unwrap_or(openo1_core::MAX_HANDOFF_LEDGER_BYTES)
        .min(openo1_core::MAX_SUMMARY_BYTES);
    Some(CompactionView::from_prefix_with_budget(prefix, cap))
}

impl Serialize for ContextSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct SnapshotRef<'a> {
            items: &'a [ResponseItem],
            compaction: Option<CompactionView>,
        }
        // Public fields also allow callers to construct a snapshot directly.
        // Never serialize an unchecked summary or copy a normal item log twice.
        let (split, cap) = match self.compaction.as_ref() {
            Some(v) => (Some(v.compacted_through_idx), v.summary_byte_cap),
            None => (None, None),
        };
        let filtered;
        let (items, boundary) = if self.items.iter().all(is_visible) {
            (self.items.as_slice(), split)
        } else {
            let (visible, end) = Self::copy_visible(&self.items, split);
            filtered = visible;
            (filtered.as_slice(), end)
        };
        SnapshotRef {
            items,
            compaction: visible_compaction(items, boundary, cap),
        }
        .serialize(serializer)
    }
}

impl ContextSnapshot {
    pub fn from_manager(manager: &ContextManager) -> Self {
        let (split, cap) = match manager.compaction_view() {
            Some(v) => (Some(v.compacted_through_idx), v.summary_byte_cap),
            None => (None, None),
        };
        let (items, boundary) = Self::copy_visible(manager.items(), split);
        Self::from_visible(items, boundary, cap)
    }

    fn copy_visible(
        items: &[ResponseItem],
        split: Option<usize>,
    ) -> (Vec<ResponseItem>, Option<usize>) {
        let mut visible = Vec::with_capacity(items.len());
        let split = split.filter(|&end| end <= items.len());
        let (prefix, suffix) = items.split_at(split.unwrap_or(0));
        visible.extend(prefix.iter().filter(|item| is_visible(item)).cloned());
        let boundary = split.map(|_| visible.len());
        visible.extend(suffix.iter().filter(|item| is_visible(item)).cloned());
        (visible, boundary)
    }

    fn from_owned(
        mut items: Vec<ResponseItem>,
        split: Option<usize>,
        summary_byte_cap: Option<usize>,
    ) -> Self {
        let boundary = split
            .and_then(|end| items.get(..end))
            .map(|prefix| prefix.iter().filter(|item| is_visible(item)).count());
        items.retain(is_visible);
        Self::from_visible(items, boundary, summary_byte_cap)
    }

    fn from_visible(
        items: Vec<ResponseItem>,
        boundary: Option<usize>,
        summary_byte_cap: Option<usize>,
    ) -> Self {
        let compaction =
            visible_compaction(&items, boundary, summary_byte_cap).map(|v| CompactionViewSnapshot {
                compacted_through_idx: v.compacted_through_idx,
                summary_item: v.summary_item,
                compacted_token_estimate: v.compacted_token_estimate,
                summary_byte_cap: v.summary_byte_cap,
            });
        Self { items, compaction }
    }

    pub fn into_manager(self) -> ContextManager {
        let (idx, cap) = match self.compaction {
            Some(v) => (Some(v.compacted_through_idx), v.summary_byte_cap),
            None => (None, None),
        };
        let visible = Self::from_owned(self.items, idx, cap);
        let mut manager = visible.into_verified_turn_history();
        manager.ensure_call_outputs_paired();
        manager
    }

    /// Only for snapshots just sanitized by the checkpoint reader. The turn
    /// loop repairs any interrupted call batch once before its first request.
    pub(crate) fn into_verified_turn_history(self) -> ContextManager {
        let compaction = self.compaction.map(|v| CompactionView {
            compacted_through_idx: v.compacted_through_idx,
            summary_item: v.summary_item,
            compacted_token_estimate: v.compacted_token_estimate,
            summary_byte_cap: v.summary_byte_cap,
        });
        ContextManager::from_parts(self.items, compaction)
    }
}

fn default_standard_checkpoint_kind() -> String {
    "standard".to_string()
}

/// A single-agent Work keeps its original ceiling across restarts. The
/// checkpoint step is cumulative, so a resume never grants a fresh allowance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandardConstraints {
    pub max_turns: Option<usize>,
    pub budget_mode: BudgetMode,
    pub capabilities: CapabilityPolicy,
    pub sandbox: SandboxPolicy,
    pub approval: ApprovalPolicy,
    /// Retain the audit trail, but do not expose previously unseen raw bytes
    /// from a prior, more permissive execution environment on later resumes.
    #[serde(default)]
    pub output_access_start: usize,
}

/// Full atomic step checkpoint persisted for `Standard` (`FastPathSingleAgent`) single-loop Work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandardRunCheckpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_plan: Option<openo1_protocol::UpdatePlanArgs>,
    #[serde(default = "default_standard_checkpoint_kind")]
    pub checkpoint_kind: String,
    pub run_id: String,
    pub prompt: String,
    pub profile_kind: OrchestrationProfileKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<StandardConstraints>,
    pub step: usize,
    pub seq: u64,
    pub workspace_fingerprint: String,
    pub context: ContextSnapshot,
    pub usage: TokenUsage,
    pub tool_calls_count: usize,
    #[serde(default)]
    pub receipts: Vec<ExecutionReceipt>,
    #[serde(default)]
    pub consumed_injection_ids: Vec<String>,
    #[serde(default)]
    pub file_change_ledger: WorkFileChangeLedger,
    pub completed: bool,
    #[serde(default)]
    pub abort_reason: Option<TurnAbortReason>,
    #[serde(default)]
    pub final_message: Option<String>,
    pub saved_at_ms: u64,
}

impl StandardRunCheckpoint {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: impl Into<String>,
        prompt: impl Into<String>,
        profile_kind: OrchestrationProfileKind,
        step: usize,
        seq: u64,
        workspace_fingerprint: impl Into<String>,
        context: ContextSnapshot,
        usage: TokenUsage,
        tool_calls_count: usize,
        receipts: Vec<ExecutionReceipt>,
        file_change_ledger: WorkFileChangeLedger,
    ) -> Self {
        Self {
            checkpoint_kind: default_standard_checkpoint_kind(),
            goal_plan: None,
            run_id: run_id.into(),
            prompt: prompt.into(),
            profile_kind,
            constraints: None,
            step,
            seq,
            workspace_fingerprint: workspace_fingerprint.into(),
            context,
            usage,
            tool_calls_count,
            receipts,
            consumed_injection_ids: Vec::new(),
            file_change_ledger,
            completed: false,
            abort_reason: None,
            final_message: None,
            saved_at_ms: now_epoch_ms(),
        }
    }
}

/// Unified loaded Work checkpoint supporting both `Standard` single-loop and `Boost`/`Workflow` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkCheckpoint {
    Standard(Box<StandardRunCheckpoint>),
    Orchestrated(Box<SharedState>),
}

impl WorkCheckpoint {
    /// The daemon derives the tier from the migrated Work row. An old
    /// `boost` checkpoint by itself is indistinguishable from a new Boost.
    /// Preserve the saved budget, limits, current route and other progress.
    pub(crate) fn prepare_resume(&mut self, tier: WorkExecutionTier) {
        let (run_id, profile, ledger) = match self {
            Self::Standard(c) => (&c.run_id, &mut c.profile_kind, &mut c.file_change_ledger),
            Self::Orchestrated(c) => (&c.run_id, &mut c.profile.kind, &mut c.file_change_ledger),
        };
        if tier == WorkExecutionTier::Pro && *profile == OrchestrationProfileKind::Boost {
            *profile = OrchestrationProfileKind::Pro;
        }
        if ledger.work_id.is_empty() && ledger.is_empty() {
            ledger.work_id.clone_from(run_id);
        }
    }

    pub fn run_id(&self) -> &str {
        match self {
            Self::Standard(ckpt) => &ckpt.run_id,
            Self::Orchestrated(state) => &state.run_id,
        }
    }

    pub fn is_completed(&self) -> bool {
        match self {
            Self::Standard(ckpt) => ckpt.completed,
            Self::Orchestrated(state) => state.phase == crate::types::OrchestrationPhase::Completed,
        }
    }

    pub fn workspace_fingerprint(&self) -> Option<&str> {
        match self {
            Self::Standard(ckpt) => Some(ckpt.workspace_fingerprint.as_str()),
            Self::Orchestrated(state) => state
                .active_route()
                .map(|r| r.latest_workspace_fingerprint.as_str()),
        }
    }

    pub fn file_change_ledger(&self) -> &WorkFileChangeLedger {
        match self {
            Self::Standard(ckpt) => &ckpt.file_change_ledger,
            Self::Orchestrated(state) => &state.file_change_ledger,
        }
    }
}

/// Atomic checkpoint persistence with SHA-256 tamper/corruption verification.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    root_dir: PathBuf,
}

impl CheckpointStore {
    /// Read-only probes for historical Works must not create missing folders.
    pub(crate) fn for_read(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn new(root_dir: PathBuf) -> Result<Self, StoreError> {
        fs::create_dir_all(&root_dir)?;
        Ok(Self { root_dir })
    }

    pub fn save<T: Serialize>(
        &self,
        run_id: &str,
        seq: u64,
        state: &T,
    ) -> Result<CheckpointMeta, StoreError> {
        let run_dir = self.root_dir.join(sanitize_run_id(run_id));
        fs::create_dir_all(&run_dir)?;

        // Hash the exact compact bytes that will be stored. In particular, a
        // second serialization could change aliases or the order of map keys.
        let payload = serde_json::value::to_raw_value(state)?;
        let payload_sha256 = sha256_hex(payload.get().as_bytes());

        let envelope = CheckpointEnvelope {
            run_id: run_id.to_string(),
            seq,
            saved_at_ms: now_epoch_ms(),
            payload_sha256: payload_sha256.clone(),
            payload,
        };
        let ckpt_path = run_dir.join(format!("checkpoint-{seq:06}.json"));
        atomic_write_with(&ckpt_path, |file| {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, &envelope)?;
            writer.flush()
        })?;

        let latest_ptr = run_dir.join("latest.json");
        let meta = CheckpointMeta {
            run_id: run_id.to_string(),
            seq,
            path: ckpt_path,
            payload_sha256,
        };
        let meta_bytes = serde_json::to_vec_pretty(&meta)?;
        atomic_write(&latest_ptr, &meta_bytes)?;

        Ok(meta)
    }

    pub fn load_latest<T: DeserializeOwned>(&self, run_id: &str) -> Result<(u64, T), StoreError> {
        let meta = self.latest_meta(run_id)?;
        let bytes = fs::read(&meta.path)?;
        let envelope = verified_envelope(&bytes, Some(&meta))?;
        Ok((
            envelope.seq,
            standard::decode(&meta, envelope.payload.get())?,
        ))
    }

    pub fn latest_meta(&self, run_id: &str) -> Result<CheckpointMeta, StoreError> {
        let run_dir = self.root_dir.join(sanitize_run_id(run_id));
        let latest_ptr = run_dir.join("latest.json");
        let bytes = match fs::read(&latest_ptr) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(run_id.to_owned()));
            }
            result => result?,
        };
        let mut meta: CheckpointMeta = serde_json::from_slice(&bytes)?;
        let expected = run_dir.join(format!("checkpoint-{:06}.json", meta.seq));
        if meta.run_id != run_id || meta.path.file_name() != expected.file_name() {
            return Err(StoreError::WrongWork(run_id.to_owned()));
        }
        // A relocated runtime must use its own files, never the stale absolute
        // path recorded before the move.
        meta.path = expected;
        Ok(meta)
    }

    pub fn save_standard(
        &self,
        ckpt: &StandardRunCheckpoint,
    ) -> Result<CheckpointMeta, StoreError> {
        self.save(&ckpt.run_id, ckpt.seq, ckpt)
    }

    pub fn load_work_ledger(&self, run_id: &str) -> Result<WorkLedgerSnapshot, StoreError> {
        #[derive(Deserialize)]
        struct ReviewProjection {
            review_root: Option<String>,
        }
        #[derive(Deserialize)]
        struct Projection {
            #[serde(default)]
            workspace_review_required: bool,
            workflow_checkpoint: Option<ReviewProjection>,
            run_id: String,
            checkpoint_kind: Option<String>,
            seq: Option<u64>,
            checkpoint_seq: Option<u64>,
            #[serde(default)]
            file_change_ledger: WorkFileChangeLedger,
        }
        let meta = self.latest_meta(run_id)?;
        let bytes = fs::read(&meta.path)?;
        let envelope = verified_envelope(&bytes, Some(&meta))?;
        let mut projected: Projection = serde_json::from_str(envelope.payload.get())?;
        if projected.checkpoint_kind.as_deref() == Some("standard_delta") {
            let mut deltas = Vec::new();
            let (base, projection) = StandardDelta::<serde::de::IgnoredAny>::read_chain(
                &meta,
                envelope.payload.get(),
                |delta| deltas.push(delta),
                |raw| serde_json::from_str::<Projection>(raw),
            )?;
            projected = projection;
            check_work_identity(
                &base,
                &projected.run_id,
                projected
                    .seq
                    .ok_or_else(|| StoreError::WrongWork(run_id.to_owned()))?,
                &projected.file_change_ledger,
            )?;
            for delta in deltas.into_iter().rev() {
                projected.seq = Some(delta.seq);
                delta.apply_ledger(&mut projected.file_change_ledger);
            }
        }
        let seq = match (
            projected.checkpoint_kind.as_deref(),
            projected.seq,
            projected.checkpoint_seq,
        ) {
            (Some("standard"), Some(seq), None) | (None, None, Some(seq)) => seq,
            _ => return Err(StoreError::WrongWork(run_id.to_owned())),
        };
        let ledger = projected.file_change_ledger;
        check_work_identity(&meta, &projected.run_id, seq, &ledger)?;
        let workspace_review_required = projected.workspace_review_required
            || projected
                .workflow_checkpoint
                .is_some_and(|wf| wf.review_root.is_some());
        Ok(WorkLedgerSnapshot {
            meta,
            ledger,
            workspace_review_required,
        })
    }

    /// Load all execution state only for callers that need to resume a Work.
    pub fn load_latest_work_checkpoint(
        &self,
        run_id: &str,
    ) -> Result<(u64, WorkCheckpoint), StoreError> {
        self.load_verified_work_checkpoint(run_id)
            .map(|(meta, state)| (meta.seq, state))
    }

    /// Return the exact metadata verified against the same payload. Reading
    /// latest.json in a separate pass can bind a receipt to a different save.
    pub fn load_verified_work_checkpoint(
        &self,
        run_id: &str,
    ) -> Result<(CheckpointMeta, WorkCheckpoint), StoreError> {
        let meta = self.latest_meta(run_id)?;
        let bytes = fs::read(&meta.path)?;
        let envelope = verified_envelope(&bytes, Some(&meta))?;
        let payload = envelope.payload.get();
        // Ignore the rest of the payload during dispatch. Do not materialize
        // a second tree containing the full history and every artifact.
        let kind: standard::Kind<'_> = serde_json::from_str(payload)?;
        let (seq, checkpoint) = match kind.checkpoint_kind {
            Some("standard_delta") => {
                let ckpt = standard::restore(&meta, payload)?;
                (ckpt.seq, WorkCheckpoint::Standard(ckpt))
            }
            Some("standard") => {
                let ckpt: Box<StandardRunCheckpoint> = serde_json::from_str(payload)?;
                (ckpt.seq, WorkCheckpoint::Standard(ckpt))
            }
            None => {
                let state: Box<SharedState> = serde_json::from_str(payload)?;
                (state.checkpoint_seq, WorkCheckpoint::Orchestrated(state))
            }
            Some(_) => return Err(StoreError::WrongWork(run_id.to_owned())),
        };
        check_work_identity(
            &meta,
            checkpoint.run_id(),
            seq,
            checkpoint.file_change_ledger(),
        )?;
        Ok((meta, checkpoint))
    }

    /// Recheck the envelope without decoding the entire context a second time.
    pub(crate) fn verify_current(&self, expected: &CheckpointMeta) -> Result<bool, StoreError> {
        if self.latest_meta(&expected.run_id)? != *expected {
            return Ok(false);
        }
        let bytes = fs::read(&expected.path)?;
        let envelope = verified_envelope(&bytes, Some(expected))?;
        if serde_json::from_str::<standard::Kind<'_>>(envelope.payload.get())?.checkpoint_kind
            == Some("standard_delta")
        {
            StandardDelta::<serde::de::IgnoredAny>::read_chain(
                expected,
                envelope.payload.get(),
                |_| {},
                |_| Ok(()),
            )?;
        }
        Ok(self.latest_meta(&expected.run_id)? == *expected)
    }

    /// Lists all sanitized run IDs that have a `latest.json` checkpoint on disk.
    pub fn list_run_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut ids = Vec::new();
        if !self.root_dir.exists() {
            return Ok(ids);
        }
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("latest.json").is_file() {
                if let Some(meta) = fs::read(path.join("latest.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<CheckpointMeta>(&b).ok())
                {
                    ids.push(meta.run_id);
                } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    ids.push(name.to_string());
                }
            }
        }
        ids.sort();
        Ok(ids)
    }

    pub fn load_path<T: DeserializeOwned>(&self, path: &Path) -> Result<(u64, T), StoreError> {
        let bytes = fs::read(path)?;
        let envelope = verified_envelope(&bytes, None)?;
        let meta = CheckpointMeta {
            run_id: envelope.run_id,
            seq: envelope.seq,
            path: path.to_owned(),
            payload_sha256: envelope.payload_sha256,
        };
        Ok((meta.seq, standard::decode(&meta, envelope.payload.get())?))
    }
}

fn check_work_identity(
    meta: &CheckpointMeta,
    run_id: &str,
    seq: u64,
    ledger: &WorkFileChangeLedger,
) -> Result<(), StoreError> {
    if seq != meta.seq
        || run_id != meta.run_id
        || (ledger.work_id != run_id && !(ledger.work_id.is_empty() && ledger.is_empty()))
        || ledger
            .entries
            .iter()
            .any(|(key, entry)| key != &entry.rel_path)
    {
        return Err(StoreError::WrongWork(meta.run_id.clone()));
    }
    Ok(())
}

fn verified_envelope<'a>(
    bytes: &'a [u8],
    meta: Option<&CheckpointMeta>,
) -> Result<CheckpointEnvelope<&'a RawValue>, StoreError> {
    let envelope: CheckpointEnvelope<&RawValue> = serde_json::from_slice(bytes)?;
    if let Some(meta) = meta {
        if meta.run_id != envelope.run_id || meta.seq != envelope.seq {
            return Err(StoreError::WrongWork(meta.run_id.clone()));
        }
        if meta.payload_sha256 != envelope.payload_sha256 {
            return Err(StoreError::IntegrityMismatch {
                expected: meta.payload_sha256.clone(),
                actual: envelope.payload_sha256,
            });
        }
    }
    // Legacy envelopes used serde_json's pretty formatter while hashing the
    // compact representation. RawValue is already validated JSON. Preserve
    // original key order, quoted whitespace, escapes and historical tier names.
    let raw = envelope.payload.get().as_bytes();
    let actual = if raw.contains(&b'\n') {
        legacy_compact_digest(raw)
    } else {
        sha256_hex(raw)
    };
    if actual != envelope.payload_sha256 {
        return Err(StoreError::IntegrityMismatch {
            expected: envelope.payload_sha256,
            actual,
        });
    }
    Ok(envelope)
}

fn legacy_compact_digest(raw: &[u8]) -> String {
    let mut hash = Sha256Hasher::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, &byte) in raw.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && byte.is_ascii_whitespace() {
            if start < i {
                hash.update(&raw[start..i]);
            }
            start = i + 1;
        }
    }
    hash.update(&raw[start..]);
    hash.finalize_hex()
}

fn sanitize_run_id(run_id: &str) -> String {
    run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    atomic_write_with(target, |mut file| file.write_all(bytes))
}

fn atomic_write_with(
    target: &Path,
    write: impl FnOnce(fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        Uuid::new_v4().simple()
    );
    let tmp_path = target.with_file_name(tmp_name);
    let file = fs::File::create_new(&tmp_path)?;
    // Same-directory rename replaces an existing ordinary file on Windows
    // and Unix. Removing it first would lose the last good copy on failure.
    if let Err(err) = write(file).and_then(|()| fs::rename(&tmp_path, target)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn standard_checkpoints_verify_before_filtering_and_remap_the_visible_tool_exchange() {
        use openo1_protocol::{Role, ToolOutputPayload};
        let items = vec![
            ResponseItem::message(Role::User, "question"),
            ResponseItem::reasoning("private prefix"),
            ResponseItem::message(Role::Assistant, "answer"),
            ResponseItem::reasoning("private tool step"),
            ResponseItem::FunctionCall {
                call_id: "done".into(),
                name: "read".into(),
                arguments: "{}".into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "done".into(),
                output: ToolOutputPayload::with_success("result", true),
            },
            ResponseItem::CustomToolCall {
                call_id: "pending".into(),
                name: "apply_patch".into(),
                input: "patch".into(),
            },
        ];
        let legacy = CompactionView {
            compacted_through_idx: 3,
            summary_item: ResponseItem::message(Role::User, "reasoning: private prefix"),
            compacted_token_estimate: 100,
            summary_byte_cap: None,
        };
        let manager = ContextManager::from_parts(items.clone(), Some(legacy.clone()));
        let clean = ContextSnapshot::from_manager(&manager);
        assert_eq!(clean.items.len(), 5);
        assert_eq!(clean.compaction.as_ref().unwrap().compacted_through_idx, 2);
        assert_eq!(manager.items(), items);
        let dir = tempdir().unwrap();
        let store = CheckpointStore::new(dir.path().to_owned()).unwrap();
        let checkpoint = StandardRunCheckpoint::new(
            "run",
            "question",
            OrchestrationProfileKind::Standard,
            1,
            1,
            "fp",
            clean.clone(),
            TokenUsage::default(),
            2,
            vec![],
            WorkFileChangeLedger::new("run"),
        );
        let fresh = store.save_standard(&checkpoint).unwrap();
        assert!(!fs::read_to_string(fresh.path).unwrap().contains("private"));

        // Reproduce a legacy payload without passing through today's serializer.
        let mut raw = serde_json::to_value(checkpoint).unwrap();
        raw["seq"] = 2.into();
        raw["context"] = serde_json::json!({ "items": items, "compaction": legacy });
        let meta = store.save("run", 2, &raw).unwrap();
        let original = fs::read_to_string(&meta.path).unwrap();
        let (verified, WorkCheckpoint::Standard(restored)) =
            store.load_verified_work_checkpoint("run").unwrap()
        else {
            panic!("expected a Standard checkpoint");
        };
        assert_eq!(verified, meta);
        assert_eq!(fs::read_to_string(&meta.path).unwrap(), original);
        assert_eq!(restored.context, clean);
        let prompt = restored.context.into_manager().for_prompt();
        assert_eq!(prompt.len(), 5);
        assert_eq!(prompt[1..4], items[4..7]);
        assert!(
            matches!(&prompt[4], ResponseItem::CustomToolCallOutput { call_id, .. }
            if call_id == "pending")
        );
        fs::write(&meta.path, original.replace("private tool step", "changed")).unwrap();
        assert!(matches!(
            store.load_verified_work_checkpoint("run"),
            Err(StoreError::IntegrityMismatch { .. })
        ));
    }

    #[test]
    fn legacy_checkpoints_verify_original_payload_before_tier_mapping() {
        use crate::{EffectiveBudget, IntakeTriage, OrchestrationProfile};
        let dir = tempdir().unwrap();
        let store = CheckpointStore::new(dir.path().to_owned()).unwrap();
        let profile = OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro);
        let goal = IntakeTriage::triage("legacy 中文  \"quoted\" \\ path\nnext", &profile).goal;
        let mut state = SharedState::new("run", goal, profile, EffectiveBudget::default(), "fp");
        state.checkpoint_seq = 7;
        let mut meta = store.save("run", 7, &state).unwrap();
        let pointer = meta.path.with_file_name("latest.json");
        for name in ["deep_research", "deep-research", "boost"] {
            let compact = serde_json::to_string(&state).unwrap().replacen(
                "\"kind\":\"pro\"",
                &format!("\"kind\":\"{name}\""),
                1,
            );
            assert!(compact.contains(name));
            meta.payload_sha256 = sha256_hex(compact.as_bytes());
            let legacy = CheckpointEnvelope {
                run_id: "run".into(),
                seq: 7,
                saved_at_ms: 1,
                payload_sha256: meta.payload_sha256.clone(),
                payload: &state,
            };
            let pretty = serde_json::to_string_pretty(&legacy).unwrap().replacen(
                "\"kind\": \"pro\"",
                &format!("\"kind\": \"{name}\""),
                1,
            );
            fs::write(&meta.path, &pretty).unwrap();
            fs::write(&pointer, serde_json::to_vec(&meta).unwrap()).unwrap();
            let (_, mut loaded) = store.load_latest_work_checkpoint("run").unwrap();
            if name == "boost" {
                loaded.prepare_resume(WorkExecutionTier::Boost);
                assert!(matches!(&loaded, WorkCheckpoint::Orchestrated(s)
                    if s.profile.kind == OrchestrationProfileKind::Boost));
            }
            loaded.prepare_resume(WorkExecutionTier::Pro);
            assert_eq!(
                loaded,
                WorkCheckpoint::Orchestrated(Box::new(state.clone()))
            );
            fs::write(&meta.path, pretty.replace("legacy 中文  ", "legacy 中文 ")).unwrap();
            assert!(matches!(
                store.load_latest_work_checkpoint("run"),
                Err(StoreError::IntegrityMismatch { .. })
            ));
        }
        store.save("run", 8, &state).unwrap();
        assert!(matches!(
            store.load_latest_work_checkpoint("run"),
            Err(StoreError::WrongWork(_))
        ));
        state.run_id = "another".into();
        store.save("run", 7, &state).unwrap();
        assert!(matches!(
            store.load_latest_work_checkpoint("run"),
            Err(StoreError::WrongWork(_))
        ));
    }

    #[test]
    fn failed_replacement_keeps_last_good_pointer_and_cleans_temporary_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("latest.json");
        atomic_write(&target, b"good").unwrap();
        let result = atomic_write_with(&target, |mut file| {
            file.write_all(b"partial")?;
            Err(std::io::Error::other("simulated interrupted write"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"good");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        atomic_write(&target, b"next").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"next");
    }

    #[test]
    fn put_file_matches_put_bytes_for_empty_and_multichunk_binary_data() {
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().join("artifacts")).unwrap();
        let source = dir.path().join("source.bin");
        let binary = (0..(2 * 64 * 1024 + 37))
            .map(|n| n as u8)
            .collect::<Vec<_>>();
        for bytes in [&[][..], binary.as_slice()] {
            fs::write(&source, bytes).unwrap();
            let file = artifacts.put_file("before", &source).unwrap();
            let memory = artifacts.put_bytes("after", bytes).unwrap();
            let expected = sha256_hex(bytes);
            assert_eq!(file.artifact_id, format!("art_{}", &expected[..16]));
            assert_eq!(file.sha256, expected);
            assert_eq!(file.path, memory.path);
            assert_eq!(file.byte_len, bytes.len());
            assert_eq!(file.kind, "before");
            assert_eq!(memory.kind, "after");
            assert_eq!(artifacts.read_bytes(&file.artifact_id).unwrap(), bytes);
            let duplicate = artifacts.put_file("again", &source).unwrap();
            assert_eq!(duplicate.path, file.path);
        }
        assert_eq!(fs::read_dir(artifacts.root_dir()).unwrap().count(), 2);
    }

    #[test]
    fn reader_failure_or_digest_mismatch_never_publishes_a_partial_artifact() {
        struct BrokenReader;
        impl Read for BrokenReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("interrupted stream"))
            }
        }
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().to_owned()).unwrap();
        let bytes = b"partial".as_slice();
        let expected = sha256_hex(bytes);
        assert!(matches!(
            artifacts.put_reader("broken", bytes.chain(BrokenReader), Some(&expected)),
            Err(StoreError::Io(_))
        ));
        assert!(matches!(
            artifacts.put_reader("truncated", bytes, Some(&sha256_hex(b"partial data"))),
            Err(StoreError::IntegrityMismatch { actual, .. }) if actual == expected
        ));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let saved = artifacts.put_reader("ok", bytes, Some(&expected)).unwrap();
        assert_eq!(artifacts.read_bytes(&saved.artifact_id).unwrap(), bytes);
    }

    #[test]
    fn artifact_dedup_rejects_same_length_corruption_without_replacing_it() {
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().join("artifacts")).unwrap();
        let source = dir.path().join("source.bin");
        fs::write(&source, b"good").unwrap();
        let original = artifacts.put_bytes("before", b"good").unwrap();
        fs::write(&original.path, b"bad!").unwrap();
        for result in [
            artifacts.put_file("before", &source),
            artifacts.put_bytes("before", b"good"),
        ] {
            assert!(
                matches!(result, Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData)
            );
        }
        assert_eq!(fs::read(&original.path).unwrap(), b"bad!");
        assert_eq!(fs::read_dir(artifacts.root_dir()).unwrap().count(), 1);
    }

    #[test]
    fn artifact_publication_verifies_the_winner_of_a_creation_race() {
        for winner in [b"good", b"bad!"] {
            let dir = tempdir().unwrap();
            let artifacts = ArtifactStore::new(dir.path().to_owned()).unwrap();
            let digest = sha256_hex(b"good");
            let target = dir.path().join(format!("art_{}.blob", &digest[..16]));
            let result = artifacts.publish_blob("before", digest, 4, || {
                let mut temp = tempfile::NamedTempFile::new_in(dir.path())?;
                temp.write_all(b"good")?;
                // Simulate publication by a second writer after the existence check.
                fs::write(&target, winner)?;
                Ok(temp.into_temp_path())
            });
            assert_eq!(result.is_ok(), winner == b"good");
            assert_eq!(fs::read(&target).unwrap(), winner);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn artifact_store_and_checkpoint_store_roundtrip_and_detect_corruption() {
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().join("artifacts")).unwrap();
        let a1 = artifacts.put_text("diff", "+added line\n").unwrap();
        let a2 = artifacts.put_text("diff", "+added line\n").unwrap();
        assert_eq!(a1.artifact_id, a2.artifact_id);
        assert_eq!(
            artifacts.read_text(&a1.artifact_id).unwrap(),
            "+added line\n"
        );

        let ckpts = CheckpointStore::new(dir.path().join("checkpoints")).unwrap();
        let state = serde_json::json!({"step": 3, "status": "active"});
        let meta = ckpts.save("run-42", 1, &state).unwrap();
        let (seq, loaded): (u64, serde_json::Value) = ckpts.load_latest("run-42").unwrap();
        assert_eq!(seq, 1);
        assert_eq!(loaded, state);

        // Tamper with payload without updating payload_sha256 -> fail-fast IntegrityMismatch!
        let mut raw = fs::read_to_string(&meta.path).unwrap();
        raw = raw.replace("\"step\":3", "\"step\":999");
        fs::write(&meta.path, raw).unwrap();
        let err = ckpts
            .load_latest::<serde_json::Value>("run-42")
            .unwrap_err();
        assert!(matches!(err, StoreError::IntegrityMismatch { .. }));
    }
}
