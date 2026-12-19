use std::collections::HashSet;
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
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::EventMsg;
use openo1_protocol::ReviewDecision;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::UpdatePlanArgs;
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

static FALLBACK_APPROVAL_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("{0}")]
    RespondToModel(String),
    #[error("aborted: {0}")]
    Aborted(String),
    #[error("fatal tool error: {0}")]
    Fatal(String),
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

/// Session-scoped approval cache isolated by `(role_tag, approval_key)`.
#[derive(Default)]
pub struct SessionApprovals {
    approved_keys: Mutex<HashSet<(String, String)>>,
}

impl SessionApprovals {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn is_approved(&self, role_tag: &str, key: &str) -> bool {
        self.approved_keys
            .lock()
            .await
            .contains(&(role_tag.to_string(), key.to_string()))
    }

    pub async fn approve_for_session(&self, role_tag: impl Into<String>, key: impl Into<String>) {
        self.approved_keys
            .lock()
            .await
            .insert((role_tag.into(), key.into()));
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub role_tag: String,
    pub scope_id: String,
    pub work_id: Option<String>,
    pub chat_id: Option<String>,
    pub approval_policy: ApprovalPolicy,
    pub sandbox_policy: SandboxPolicy,
    pub capability_policy: CapabilityPolicy,
    pub truncation_policy: TruncationPolicy,
    pub resource_priority: ResourcePriority,
    pub approvals: Arc<SessionApprovals>,
    pub approval_requester: Arc<dyn ApprovalRequester>,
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
            chat_id: None,
            approval_policy: ApprovalPolicy::default(),
            sandbox_policy: SandboxPolicy::default(),
            capability_policy: CapabilityPolicy::default(),
            truncation_policy: TruncationPolicy::default(),
            resource_priority: ResourcePriority::Background,
            approvals: Arc::new(SessionApprovals::new()),
            approval_requester: Arc::new(NoopApprovalRequester::default()),
            event_emitter: Arc::new(NoopEventEmitter),
            plan_state: Arc::new(Mutex::new(None)),
            workspace_locks: Arc::new(WorkspaceLockManager::new()),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            patch_observer: None,
            binary_artifact_writer: None,
            daemon_loopback_port: None,
            cancel_token: CancellationToken::new(),
        }
    }

    pub fn with_coordinator(mut self, coordinator: Arc<ResourceCoordinator>) -> Self {
        self.workspace_locks = Arc::new(WorkspaceLockManager::from_coordinator(coordinator));
        self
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

    pub fn is_read_allowed(&self, path: &Path) -> bool {
        match &self.sandbox_policy {
            SandboxPolicy::DangerFullAccess => true,
            SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {
                is_within_allowed_roots(path, &self.allowed_read_roots())
            }
        }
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
