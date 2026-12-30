use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use openo1_apply_patch::PatchObserver;
use openo1_apply_patch::is_within_allowed_roots;
use openo1_apply_patch::resolve_target_path;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::BlockerSource;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::EventMsg;
use openo1_protocol::ReviewDecision;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::UpdatePlanArgs;
use openo1_protocol::WorkIntent;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::locks::ResourceCoordinator;
use crate::locks::ResourcePriority;
use crate::locks::WorkspaceLockManager;
use crate::spec::ToolPayload;
use crate::verification_policy::VerificationShellPolicy;
use crate::verification_policy::sha256_hex;

mod permissions;
pub(crate) use permissions::changed as permissions_changed;
use permissions::Grant;
pub use permissions::SessionApprovals;

static FALLBACK_APPROVAL_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("{0}")]
    RespondToModel(String),
    #[error("[blocker_source={}] {message}", blocker_source.as_str())]
    Blocked {
        blocker_source: BlockerSource,
        message: String,
    },
    #[error("aborted: {0}")]
    Aborted(String),
    #[error("fatal tool error: {0}")]
    Fatal(String),
}

impl ToolError {
    pub fn blocked(blocker_source: BlockerSource, message: impl Into<String>) -> Self {
        Self::Blocked {
            blocker_source,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub call_id: String,
    pub tool_name: String,
    pub reason: String,
    pub summary: String,
}

/// Handle returned synchronously by [`ApprovalRequester::register`] before
/// `EventMsg::ApprovalRequested` is emitted. Dropping this value triggers the
/// embedded RAII guard to clean up any pending approval entry.
pub struct PendingApproval {
    pub approval_id: String,
    pub receiver: oneshot::Receiver<ReviewDecision>,
    _guard: Box<dyn Send + Sync>,
}

impl PendingApproval {
    pub fn new<G: Send + Sync + 'static>(
        approval_id: String,
        receiver: oneshot::Receiver<ReviewDecision>,
        guard: G,
    ) -> Self {
        Self {
            approval_id,
            receiver,
            _guard: Box::new(guard),
        }
    }

    pub fn immediate(decision: ReviewDecision) -> Self {
        let id = format!(
            "appr-imm-{}",
            FALLBACK_APPROVAL_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(decision);
        Self::new(id, rx, ())
    }
}

pub trait ApprovalRequester: Send + Sync {
    /// Synchronously registers the approval request before emitting any event.
    fn register(&self, scope_id: &str, req: ApprovalRequest) -> PendingApproval;
}

#[async_trait]
pub trait EventEmitter: Send + Sync {
    async fn emit(&self, msg: EventMsg);
}

/// Optional Work-side observer notified whenever `emit_milestone` records a milestone,
/// enabling `WorkCallbackPolicy::ReportOnMilestone` callbacks to the parent Chat.
#[async_trait]
pub trait MilestoneObserver: Send + Sync {
    async fn on_milestone(
        &self,
        phase: &str,
        summary: &str,
        status: &str,
        evidence_refs: &[String],
        blocker_source: Option<BlockerSource>,
    );
}

/// Optional policy enforced BEFORE [`SessionApprovals`] and handler approval checks.
pub trait ToolAccessPolicy: Send + Sync {
    fn check_access(
        &self,
        tool_name: &str,
        domain: &MutationDomain,
        workdir: &Path,
    ) -> Result<(), String>;

    fn check_concurrency_access(
        &self,
        tool_name: &str,
        domain: &ConcurrencyDomain,
        is_mutating: bool,
        workdir: &Path,
    ) -> Result<(), String> {
        let legacy = domain.to_legacy_mutation_domain(is_mutating);
        self.check_access(tool_name, &legacy, workdir)
    }
}

/// Optional hook called BEFORE single truncation in [`crate::ToolOrchestrator`].
#[async_trait]
pub trait RawOutputRecorder: Send + Sync {
    async fn record_raw_output(
        &self,
        call_id: &str,
        tool_name: &str,
        raw_content: &str,
        metadata: &serde_json::Value,
    ) -> Option<String>;
}

/// The common text portion of both Chat and Work archives. Each store
/// authenticates its own blob and receipt before exposing a page.
#[derive(Deserialize)]
pub struct ArchivedToolOutput {
    pub call_id: String,
    pub tool_name: String,
    pub raw_content: String,
}

impl ArchivedToolOutput {
    /// Encode straight from borrowed text. Building a JSON value first would
    /// retain another complete string while serializing a large file page.
    pub fn encode(
        call_id: &str,
        tool_name: &str,
        raw_content: &str,
        metadata: &serde_json::Value,
    ) -> Option<Vec<u8>> {
        #[derive(Serialize)]
        struct Envelope<'a> {
            call_id: &'a str,
            metadata: &'a serde_json::Value,
            raw_content: &'a str,
            tool_name: &'a str,
        }
        let mut bytes = Vec::new();
        bytes.try_reserve(raw_content.len().saturating_add(128)).ok()?;
        serde_json::to_writer(
            &mut bytes,
            &Envelope { call_id, metadata, raw_content, tool_name },
        ).ok()?;
        Some(bytes)
    }

    pub fn page(
        &self,
        start_byte: usize,
        policy: TruncationPolicy,
    ) -> Result<(String, bool), ToolError> {
        let rest = self.raw_content.get(start_byte..).ok_or_else(|| {
            ToolError::RespondToModel(
                "Invalid UTF-8 start_byte. Use the previous next_byte.".into(),
            )
        })?;
        if rest.len() <= policy.byte_budget() {
            return Ok((rest.to_owned(), false));
        }
        // Reserve room for the largest possible decimal cursor so the
        // orchestrator's single truncation pass never cuts off a page.
        let part = openo1_protocol::take_bytes_at_char_boundary(
            rest,
            policy.byte_budget().saturating_sub(48),
        );
        if part.is_empty() {
            return Err(ToolError::RespondToModel(
                "Output window too small for a continuation.".into(),
            ));
        }
        Ok((
            format!("{part}\n[partial, next_byte={}]", start_byte + part.len()),
            true,
        ))
    }
}

/// Metadata returned when a binary artifact (such as a screenshot PNG or fetched HTML blob)
/// is persisted into a content-addressed store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredBinaryArtifact {
    pub artifact_id: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
}

/// Pluggable binary artifact sink backed by daemon `ArtifactStore` or local scratch directory.
#[async_trait]
pub trait BinaryArtifactWriter: Send + Sync {
    async fn write_binary_artifact(
        &self,
        bytes: &[u8],
        mime_type: &str,
        filename_hint: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<StoredBinaryArtifact, String>;
}

/// Default local content-addressed binary artifact writer used when no external
/// daemon `ArtifactStore` is attached.
pub struct LocalScratchArtifactWriter {
    root_dir: PathBuf,
}

impl LocalScratchArtifactWriter {
    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }
}

#[async_trait]
impl BinaryArtifactWriter for LocalScratchArtifactWriter {
    async fn write_binary_artifact(
        &self,
        bytes: &[u8],
        mime_type: &str,
        _filename_hint: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<StoredBinaryArtifact, String> {
        let sha = sha256_hex(bytes);
        let artifact_id = format!("art_{}", &sha[..24]);
        let shard = &sha[..2];
        let ext = match mime_type {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "text/html" => "html",
            "text/plain" => "txt",
            "application/json" => "json",
            _ => "blob",
        };
        let dir = self.root_dir.join(shard);
        let path = dir.join(format!("{artifact_id}.{ext}"));
        let payload = bytes.to_vec();
        let path_for_write = path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            if !path_for_write.exists() {
                std::fs::write(&path_for_write, &payload)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("artifact write task panicked: {e}"))?
        .map_err(|e| format!("failed to persist local artifact: {e}"))?;

        Ok(StoredBinaryArtifact {
            artifact_id,
            mime_type: mime_type.to_string(),
            byte_len: bytes.len() as u64,
            sha256: sha,
            width,
            height,
            local_path: Some(path),
        })
    }
}

#[derive(Default)]
pub struct NoopApprovalRequester {
    pub default_decision: Option<ReviewDecision>,
}

impl ApprovalRequester for NoopApprovalRequester {
    fn register(&self, _scope_id: &str, _req: ApprovalRequest) -> PendingApproval {
        PendingApproval::immediate(self.default_decision.unwrap_or(ReviewDecision::Denied))
    }
}

#[derive(Default)]
pub struct NoopEventEmitter;

#[async_trait]
impl EventEmitter for NoopEventEmitter {
    async fn emit(&self, _msg: EventMsg) {}
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub role_tag: String,
    pub scope_id: String,
    pub work_id: Option<String>,
    /// Host-only grant allowing a read-only worker (`sandbox_policy = ReadOnly`)
    /// to retain its parent `FullAccess` Work's host read scope while remaining
    /// strictly unable to write. Re-checked against live `approvals`.
    pub allow_host_read: bool,
    /// Set only by the host after admission against a concrete Work project.
    pub work_project: bool,
    /// Set by the host for this turn only. Never inferred from model text.
    pub work_intent: Option<WorkIntent>,
    pub chat_id: Option<String>,
    pub approval_policy: ApprovalPolicy,
    pub sandbox_policy: SandboxPolicy,
    pub capability_policy: CapabilityPolicy,
    pub truncation_policy: TruncationPolicy,
    pub resource_priority: ResourcePriority,
    pub approvals: Arc<SessionApprovals>,
    // Pinned for a single model response and its full tool batch.
    grant: Option<Arc<Grant>>,
    pub approval_requester: Arc<dyn ApprovalRequester>,
    /// Per worker, not per Work. Each start has a matching end even if the
    /// tool future is dropped while several calls await the user.
    pub user_wait_observer: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub event_emitter: Arc<dyn EventEmitter>,
    pub plan_state: Arc<Mutex<Option<UpdatePlanArgs>>>,
    pub workspace_locks: Arc<WorkspaceLockManager>,
    pub access_policy: Option<Arc<dyn ToolAccessPolicy>>,
    pub verification_shell_policy: Option<Arc<VerificationShellPolicy>>,
    pub raw_output_recorder: Option<Arc<dyn RawOutputRecorder>>,
    /// Host-only, synchronous file receipts. Never serialize these into tool output.
    pub patch_observer: Option<Arc<dyn PatchObserver>>,
    pub binary_artifact_writer: Option<Arc<dyn BinaryArtifactWriter>>,
    pub daemon_loopback_port: Option<u16>,
    /// Authentic receipt/call/artifact IDs observed so far in this turn or run,
    /// used by `emit_milestone` for O(1) verification of `evidence_refs`.
    pub valid_receipt_ids: Option<Arc<std::sync::RwLock<std::collections::HashSet<String>>>>,
    /// Optional Work-side observer forwarding `emit_milestone` to `WorkCompletionObserver`.
    pub milestone_observer: Option<Arc<dyn MilestoneObserver>>,
    /// Optional hot-reloadable `SkillRegistry` scoped to trusted user + workspace roots.
    pub skill_registry: Option<crate::skills::SkillRegistry>,
    /// Optional stable idempotency key derived from `logical_op_id` for retrying external ops.
    pub idempotency_key: Option<String>,
    pub cancel_token: CancellationToken,
}

impl ToolContext {
    pub fn new(cwd: PathBuf, workspace_root: PathBuf) -> Self {
        Self {
            cwd,
            workspace_root,
            role_tag: "default".to_string(),
            scope_id: "root".to_string(),
            work_id: None,
            allow_host_read: false,
            work_project: false,
            work_intent: None,
            chat_id: None,
            approval_policy: ApprovalPolicy::default(),
            sandbox_policy: SandboxPolicy::default(),
            capability_policy: CapabilityPolicy::default(),
            truncation_policy: TruncationPolicy::default(),
            resource_priority: ResourcePriority::Background,
            approvals: Arc::new(SessionApprovals::new()),
            grant: None,
            approval_requester: Arc::new(NoopApprovalRequester::default()),
            user_wait_observer: None,
            event_emitter: Arc::new(NoopEventEmitter),
            plan_state: Arc::new(Mutex::new(None)),
            workspace_locks: Arc::new(WorkspaceLockManager::new()),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            patch_observer: None,
            binary_artifact_writer: None,
            daemon_loopback_port: None,
            valid_receipt_ids: None,
            milestone_observer: None,
            skill_registry: None,
            idempotency_key: None,
            cancel_token: CancellationToken::new(),
        }
    }

    pub fn with_coordinator(mut self, coordinator: Arc<ResourceCoordinator>) -> Self {
        self.workspace_locks = Arc::new(WorkspaceLockManager::from_coordinator(coordinator));
        self
    }

    pub fn begin_user_wait(&self) -> impl Drop + '_ {
        struct Wait<'a>(&'a ToolContext);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                if let Some(observer) = &self.0.user_wait_observer {
                    observer(false);
                }
            }
        }
        if let Some(observer) = &self.user_wait_observer {
            observer(true);
        }
        Wait(self)
    }

    pub fn with_capability_policy(mut self, policy: CapabilityPolicy) -> Self {
        self.capability_policy = policy;
        self
    }

    pub fn with_priority(mut self, priority: ResourcePriority) -> Self {
        self.resource_priority = priority;
        self
    }

    pub fn with_daemon_loopback_port(mut self, port: Option<u16>) -> Self {
        self.daemon_loopback_port = port;
        self
    }

    pub fn with_binary_artifact_writer(mut self, writer: Arc<dyn BinaryArtifactWriter>) -> Self {
        self.binary_artifact_writer = Some(writer);
        self
    }

    pub fn resource_coordinator(&self) -> &Arc<ResourceCoordinator> {
        self.workspace_locks.coordinator()
    }

    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        resolve_target_path(&self.cwd, Path::new(raw))
    }

    pub fn allowed_read_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.workspace_root.clone()];
        if let SandboxPolicy::WorkspaceWrite { writable_roots, .. } = &self.sandbox_policy {
            roots.extend(writable_roots.iter().cloned());
        }
        roots
    }

    pub fn allowed_write_roots(&self) -> Vec<PathBuf> {
        match &self.sandbox_policy {
            SandboxPolicy::ReadOnly => Vec::new(),
            SandboxPolicy::WorkspaceWrite { writable_roots, .. } => {
                let mut roots = vec![self.workspace_root.clone()];
                roots.extend(writable_roots.iter().cloned());
                roots
            }
            SandboxPolicy::DangerFullAccess => Vec::new(),
        }
    }

    fn live_full_access_read(&self) -> bool {
        self.allow_host_read
            && self.capability_policy.allow_workspace_read
            && self
                .approvals
                .permission_tier()
                .is_none_or(|t| t == openo1_protocol::PermissionTier::FullAccess)
    }

    pub fn is_read_allowed(&self, path: &Path) -> bool {
        if self.work_project && !self.capability_policy.allow_workspace_read {
            return false;
        }
        if self.live_full_access_read() {
            return true;
        }
        match &self.sandbox_policy {
            SandboxPolicy::DangerFullAccess => true,
            SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {
                is_within_allowed_roots(path, &self.allowed_read_roots())
            }
        }
    }

    pub(crate) fn restricted_project_root(&self) -> Option<&Path> {
        (self.work_project
            && !matches!(self.sandbox_policy, SandboxPolicy::DangerFullAccess)
            && !self.live_full_access_read())
        .then_some(&self.workspace_root)
    }

    pub fn is_write_allowed(&self, path: &Path) -> bool {
        match &self.sandbox_policy {
            SandboxPolicy::ReadOnly => false,
            SandboxPolicy::DangerFullAccess => true,
            SandboxPolicy::WorkspaceWrite { .. } => {
                is_within_allowed_roots(path, &self.allowed_write_roots())
            }
        }
    }

    /// Persists a binary artifact using the configured sink or a local temp scratch fallback.
    pub async fn persist_binary_artifact(
        &self,
        bytes: &[u8],
        mime_type: &str,
        filename_hint: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<StoredBinaryArtifact, String> {
        if let Some(writer) = &self.binary_artifact_writer {
            return writer
                .write_binary_artifact(bytes, mime_type, filename_hint, width, height)
                .await;
        }
        let fallback_dir = std::env::temp_dir().join("openo1-artifacts");
        let writer = LocalScratchArtifactWriter::new(fallback_dir);
        writer
            .write_binary_artifact(bytes, mime_type, filename_hint, width, height)
            .await
    }
}

#[derive(Clone)]
pub struct ToolInvocation {
    pub call_id: String,
    pub tool_name: String,
    pub payload: ToolPayload,
    pub context: Arc<ToolContext>,
}
