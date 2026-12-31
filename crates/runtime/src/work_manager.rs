use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use openo1_core::ApprovalBroker;
use openo1_core::ApprovalContext;
use openo1_core::ApprovalResolveResult;
use openo1_heraclitus::{BoostInput, BoostRoute, IntakeTriage};
use openo1_heraclitus::CheckpointBinding;
use openo1_heraclitus::CheckpointMeta;
use openo1_heraclitus::CheckpointStore;
use openo1_heraclitus::EffectiveBudget;
use openo1_heraclitus::HeraclitusEngine;
use openo1_heraclitus::HeraclitusEngineConfig;
use openo1_heraclitus::HeraclitusRunOutcome;
use openo1_heraclitus::PreparedWorkResume;
use openo1_heraclitus::ResumeCheckpoint;
use openo1_heraclitus::ResumeError;
use openo1_heraclitus::ResumeOptions;
use openo1_heraclitus::ReviewedCheckpoint;
use openo1_heraclitus::StoreError;
use openo1_heraclitus::WorkControlError;
use openo1_heraclitus::WorkDiffSummary;
use openo1_heraclitus::WorkExecutionTier;
use openo1_heraclitus::WorkFileChangeLedger;
use openo1_heraclitus::WorkInjection;
use openo1_heraclitus::WorkRollbackOutcome;
use openo1_heraclitus::WorkflowRuntime;
use openo1_protocol::BudgetMode;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::DesktopLeaseState;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::PendingApprovalView;
use openo1_protocol::{PermissionTier, WorkIntent};
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ReviewDecision;
use openo1_protocol::TokenUsage;
use openo1_protocol::WorkModelSelection;
use openo1_protocol::WorkerControlAction;
use openo1_storage::CreateWork;
use openo1_storage::CreateWorkAttachment;
use openo1_storage::FileChangeKind as StorageFileChangeKind;
use openo1_storage::LibraryRepo;
use openo1_storage::LibraryStorageMode;
use openo1_storage::Project;
use openo1_storage::ProjectsRepo;
use openo1_storage::RecordWorkFileChange;
use openo1_storage::RecoveryRepo;
use openo1_storage::UpdateWorkState;
use openo1_storage::WorkCallbackPolicy;
use openo1_storage::WorkCheckpointUpdate;
use openo1_storage::WorkInjectionState;
use openo1_storage::WorkNotificationKind;
use openo1_storage::WorkRecord;
use openo1_storage::WorkStatus;
use openo1_storage::WorksRepo;
use openo1_storage::WorkspaceMode;
use openo1_storage::repo::works::workspace::{PermissionParent, WorkPermissions, WorkWorkspace, WorkspaceOrigin};
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::DesktopLeaseManager;
use openo1_tools::ResourcePriority;
use openo1_tools::SessionApprovals;
use openo1_tools::WorkspaceCleanlinessSnapshot;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::RuntimeError;
use crate::error::RuntimeResult;
use crate::event_bus::EventBus;
use crate::event_bus::now_epoch_ms;
use crate::lifecycle::{RuntimeLifecycle, TaskPermit};
use crate::model_pool::ModelPool;
use crate::model_pool::WorkModelPath;
use crate::model_pool::WorkModels;

pub(crate) mod permissions;
mod project_memory;
mod swarm;
mod workspace;

fn work_stop_message(reason: openo1_protocol::TurnAbortReason) -> &'static str {
    use openo1_protocol::TurnAbortReason::*;
    match reason {
        Interrupted => "任务已停止。",
        GoalBlocked => "任务受阻，请补充信息或处理依赖。",
        GoalStalled => "任务暂时没有新进展，已暂停。",
        MaxTurnsReached => "已达到本次任务的执行轮数上限。",
        BudgetExhausted => "本次任务的预算已用尽。",
        VerificationFailed => "结果未通过核验，尚未交付。",
        Denied => "必要操作未获批准，任务已停止。",
        Error => "执行中发生错误，任务未完成。",
    }
}

/// Keep stored tiers and their aliases readable. Only an explicit request
/// should fail here. Obsolete desktop defaults are handled separately.
pub(crate) fn require_available_tier(tier: Option<OrchestrationProfileKind>) -> RuntimeResult<()> {
    if tier == Some(OrchestrationProfileKind::Pro) {
        return Err(RuntimeError::WorkTierLocked);
    }
    Ok(())
}

/// Explicit dispatch specification curated by Chat (or user) when spawning a Work.
/// Enforces PRD §4.1 strict memory isolation: Work NEVER reads global personal memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDispatchSpec {
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub context_brief: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    #[serde(default)]
    pub external_ref_ids: Vec<String>,
}

/// Request payload for `POST /v1/works` and Chat's `spawn_work` tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StartWorkRequest {
    /// Only the in-process Chat dispatcher supplies the observed source scope.
    #[serde(skip)]
    pub(crate) expected_parent_project: Option<Option<String>>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub parent_chat_id: Option<String>,
    #[serde(default)]
    pub parent_node_id: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub dispatch_spec: Option<WorkDispatchSpec>,
    #[serde(default)]
    /// An explicit choice applies to this task only. Otherwise use desktop preferences.
    pub execution_tier: Option<OrchestrationProfileKind>,
    #[serde(default)]
    pub permission_tier: Option<PermissionTier>,
    /// Explicitly opt into a specific Boost path. Other tiers reject this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_route: Option<BoostRoute>,
    /// When set, every worker in this Work uses this model, also on resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WorkModelSelection>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Omission and null mean unlimited on every route. Persist the resolved
    /// mode so a resume never needs to infer it from the tier or token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_mode: Option<BudgetMode>,
    #[serde(default)]
    pub callback_policy: WorkCallbackPolicy,
    #[serde(default)]
    pub capability_policy_override: Option<CapabilityPolicy>,
    #[serde(default)]
    pub allow_computer_use: Option<bool>,
    #[serde(default)]
    pub workflow_json: Option<Value>,
    #[serde(default)]
    pub workdir_override: Option<String>,
    #[serde(default)]
    pub max_turns_override: Option<usize>,
}

/// Request payload for `POST /v1/works/:id/resume`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResumeWorkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_checkpoint: Option<ReviewedCheckpoint>,
    #[serde(default)]
    pub allow_workspace_drift: bool,
    #[serde(default)]
    pub inject_guidance: Option<String>,
}

/// Request payload for `POST /v1/works/:id/rollback`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RollbackWorkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_checkpoint: Option<ReviewedCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_checkpoint_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_conflicts: Option<Vec<openo1_heraclitus::RollbackConflict>>,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub force: bool,
}

// Older checkpoints may only have the review flag in SQLite. The engine
// always checks the supplied identity against the actual verified disk bytes.
fn require_workspace_review(
    work: &WorkRecord,
    reviewed: Option<&ReviewedCheckpoint>,
) -> RuntimeResult<()> {
    if !work.workspace_review_required() {
        return Ok(());
    }
    // A failed Work may have a verified checkpoint and subsequently hit a
    // partial rollback. Only the original unsaved review blocks all writes.
    if work.status == WorkStatus::Failed && work.phase != "rollback_review_required" {
        return Err(RuntimeError::conflict(
            "work_checkpoint_changed",
            "work",
            &work.id,
            "未保存最终检查点，历史差异可能落后于工作区，无法据此续跑或回滚。",
            json!({ "work_id": work.id, "final_checkpoint_saved": false }),
        ));
    }
    if reviewed.is_none() {
        return Err(RuntimeError::from_work_control(
            &work.id,
            ResumeError::WorkspaceReviewRequired.into(),
        ));
    }
    Ok(())
}

impl RollbackWorkRequest {
    fn validate(&self) -> RuntimeResult<()> {
        if let Some(paths) = &self.paths {
            let mut seen = HashSet::with_capacity(paths.len());
            if paths.is_empty() || paths.iter().any(|p| p.trim().is_empty() || !seen.insert(p)) {
                return Err(RuntimeError::InvalidArgument(
                    "expected distinct nonempty rollback paths".into(),
                ));
            }
        }
        if self.force {
            if self.expected_checkpoint_seq.is_none()
                || self.paths.is_none()
                || self.expected_conflicts.as_ref().is_none_or(Vec::is_empty)
            {
                return Err(RuntimeError::InvalidArgument(
                    "force requires paths, expected_checkpoint_seq and the reviewed expected_conflicts".into(),
                ));
            }
            if let Some(conflicts) = &self.expected_conflicts {
                let mut seen = HashSet::with_capacity(conflicts.len());
                if conflicts
                    .iter()
                    .any(|c| c.rel_path.trim().is_empty() || !seen.insert(&c.rel_path))
                {
                    return Err(RuntimeError::InvalidArgument(
                        "expected distinct nonempty conflict paths".into(),
                    ));
                }
            }
        } else if self.expected_conflicts.is_some() {
            return Err(RuntimeError::InvalidArgument(
                "expected_conflicts requires force".into(),
            ));
        }
        Ok(())
    }
}

/// Result returned by `POST /v1/approvals/:approval_id/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    pub approval_id: String,
    pub decision: ReviewDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
}

/// Structured report emitted by `WorkManager` to `ChatEngine` for Decision C Subagent-to-Chat reporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkReportEvent {
    pub work_id: String,
    pub project_id: Option<String>,
    pub parent_chat_id: String,
    pub parent_node_id: Option<String>,
    pub batch_id: Option<String>,
    pub callback_policy: WorkCallbackPolicy,
    pub kind: WorkNotificationKind,
    pub status: WorkStatus,
    pub title: String,
    pub summary: String,
    pub payload: Value,
}

/// Decoupled observer trait allowing `ChatEngine` to receive Subagent Work completion/blocker reports
/// without exposing `MemoryRepo` or global personal memory to `WorkManager`.
#[async_trait]
pub trait WorkCompletionObserver: Send + Sync {
    async fn on_work_report(&self, report: WorkReportEvent);
}

struct ActiveWorkHandle {
    instance_id: u64,
    permissions: Arc<permissions::LiveWork>,
    batch_id: Option<String>,
    cancel: CancellationToken,
    worker_control_tx: Option<mpsc::UnboundedSender<(String, WorkerControlAction)>>,
    progress: Arc<StdMutex<WorkProgress>>,
    phase: Arc<StdRwLock<String>>,
    usage: Arc<StdRwLock<TokenUsage>>,
    context_stats: Arc<StdRwLock<Option<openo1_protocol::WorkContextStats>>>,
    done_rx: watch::Receiver<bool>,
}

/// Per execution, never shared with a resumed instance of the same Work.
/// The lock orders successful sends and their queued event before the bridge
/// can acknowledge them. No durable publication or await occurs under it.
#[derive(Default)]
struct WorkProgress {
    inject_tx: Option<mpsc::UnboundedSender<WorkInjection>>,
    steering_scope: Option<EventScope>,
    single_agent: bool,
    boost: bool,
    swarm: Option<swarm::SwarmRoster>,
    queued: u64,
    delivered: u64,
    latest: Option<Box<EventMsg>>,
    verification: Option<(Box<EventMsg>, Option<u64>)>,
}

impl WorkProgress {
    fn validate_target(&self, target: &str) -> RuntimeResult<()> {
        if self.single_agent && (self.boost || target != "standard_agent") {
            return Err(RuntimeError::InvalidArgument(
                "当前任务由单个 Agent 执行，请省略 target_worker_id 向任务补充指令。".into(),
            ));
        }
        if let Some(roster) = &self.swarm {
            roster.validate_target(target)?;
        }
        Ok(())
    }

    fn validate_injection(
        &self,
        injection: &WorkInjection,
        persist_new: bool,
    ) -> RuntimeResult<()> {
        // Replay retains the already admitted target, even before a resumed
        // coordinator publishes the first roster for this execution.
        if (persist_new || self.single_agent)
            && let Some(target) = &injection.target_worker_id
        {
            self.validate_target(target)?;
        }
        Ok(())
    }

    fn observe(&mut self, event: &EventMsg) {
        let Some(id) = self.steering_scope.as_ref().and_then(|s| s.work_id.as_ref()) else {
            return;
        };
        match event {
            EventMsg::BoostProgress { run_id, .. } if self.boost && run_id == id => {
                self.latest = Some(Box::new(event.clone()));
            }
            EventMsg::VerificationRecorded { run_id, .. } if self.boost && run_id == id => {
                let round = match self.latest.as_deref() {
                    Some(EventMsg::BoostProgress { round, .. }) => Some(*round),
                    _ => None,
                };
                self.verification = Some((Box::new(event.clone()), round));
            }
            EventMsg::WorkSteering { run_id, status, count }
                if run_id == id && status == "delivered" =>
            {
                self.delivered = self.delivered.saturating_add(*count);
            }
            _ => {}
        }
    }

    fn write_result(self, result: &mut Value) {
        if let Some(latest) = self.latest {
            result["boost_progress"] = json!(latest);
        }
        if let Some((check, round)) = self.verification {
            let mut verification = json!(check);
            verification["round"] = json!(round);
            result["verification"] = verification;
        }
        result["steering"] = json!({
            "delivered": self.delivered,
            "undelivered": self.queued.saturating_sub(self.delivered),
        });
    }
}

enum WorkSlotState {
    Reserved {
        instance_id: u64,
        batch_id: Option<String>,
    },
    Running(ActiveWorkHandle),
    RollingBack {
        instance_id: u64,
    },
}

impl WorkSlotState {
    fn instance_id(&self) -> u64 {
        match self {
            Self::Reserved { instance_id, .. } | Self::RollingBack { instance_id } => *instance_id,
            Self::Running(h) => h.instance_id,
        }
    }

    fn is_active_work(&self) -> bool {
        !matches!(self, Self::RollingBack { .. })
    }

    fn batch_id(&self) -> Option<&str> {
        match self {
            Self::Reserved { batch_id, .. } => batch_id.as_deref(),
            Self::Running(h) => h.batch_id.as_deref(),
            Self::RollingBack { .. } => None,
        }
    }

    fn running(&self) -> Option<&ActiveWorkHandle> {
        match self {
            Self::Running(h) => Some(h),
            Self::Reserved { .. } | Self::RollingBack { .. } => None,
        }
    }
}

struct WorkSlotGuard {
    permit: TaskPermit,
    manager: Arc<WorkManager>,
    work_id: String,
    instance_id: u64,
    done_tx: Option<watch::Sender<bool>>,
    armed: bool,
}

// Dropping this handle detaches the start, never the slot. Once the first
// write can reach SQLite, its owner must finish dispatch even after an HTTP
// disconnect. Preflight stays on the caller and can be cancelled cheaply.
pub(crate) struct WorkStart(tokio::task::JoinHandle<RuntimeResult<WorkRecord>>);

impl WorkStart {
    async fn running(self) -> RuntimeResult<WorkRecord> {
        self.0
            .await
            .map_err(|err| RuntimeError::Internal(format!("work start task failed: {err}")))?
    }
}

impl Drop for WorkSlotGuard {
    fn drop(&mut self) {
        if self.armed {
            {
                let mut active = self
                    .manager
                    .active_works
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if active
                    .get(&self.work_id)
                    .is_some_and(|slot| slot.instance_id() == self.instance_id)
                {
                    active.remove(&self.work_id);
                }
            }
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(true);
            }
        }
    }
}

/// Daemon-level concurrent Work orchestrator (`Standard`, `Boost`, `Workflow`),
/// rehydratable multi-client approvals sync, CAS diff/rollback, and desktop emergency stop.
///
/// **Type-Level Memory Isolation (PRD §4.1)**:
/// By construction, `WorkManager` holds ONLY `ProjectsRepo` (project-scoped `project_memories`)
/// and `WorksRepo` — it has NO field or reference to `MemoryRepo` or `ChatsRepo`, making it
/// impossible at compile time for any Work to access global personal memory.
pub struct WorkManager {
    pub questions: Arc<crate::interactions::Questions>,
    pub(crate) lifecycle: Arc<RuntimeLifecycle>,
    projects_repo: ProjectsRepo,
    works_repo: WorksRepo,
    library_repo: LibraryRepo,
    recovery_repo: RecoveryRepo,
    binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
    model_pool: Arc<ModelPool>,
    capabilities: Arc<CapabilityRegistry>,
    approval_broker: Arc<ApprovalBroker>,
    event_bus: Arc<EventBus>,
    home_dir: PathBuf,
    daemon_loopback_port: Arc<AtomicU16>,
    concurrency_gate: Arc<openo1_heraclitus::dynamic_workflow::ConcurrencyGate>,
    next_instance_id: AtomicU64,
    active_works: StdRwLock<HashMap<String, WorkSlotState>>,
    completion_observer: StdRwLock<Option<Arc<dyn WorkCompletionObserver>>>,
    activity_observer: StdRwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl WorkManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        projects_repo: ProjectsRepo,
        works_repo: WorksRepo,
        library_repo: LibraryRepo,
        recovery_repo: RecoveryRepo,
        binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
        model_pool: Arc<ModelPool>,
        capabilities: Arc<CapabilityRegistry>,
        approval_broker: Arc<ApprovalBroker>,
        event_bus: Arc<EventBus>,
        home_dir: PathBuf,
        daemon_loopback_port: Arc<AtomicU16>,
    ) -> Arc<Self> {
        let mgr = Arc::new(Self {
            questions: Arc::new(crate::interactions::Questions::new(Arc::clone(&event_bus))),
            lifecycle: RuntimeLifecycle::new(),
            projects_repo,
            works_repo,
            library_repo,
            recovery_repo,
            binary_artifact_writer,
            model_pool,
            capabilities,
            approval_broker,
            event_bus,
            home_dir,
            daemon_loopback_port,
            concurrency_gate: openo1_heraclitus::dynamic_workflow::ConcurrencyGate::new(
                openo1_heraclitus::dynamic_workflow::default_max_concurrent_agents(),
            ),
            next_instance_id: AtomicU64::new(1),
            active_works: StdRwLock::new(HashMap::new()),
            completion_observer: StdRwLock::new(None),
            activity_observer: StdRwLock::new(None),
        });

        // Wire DesktopLease state transitions directly onto EventBus AND auto-cancel the
        // holder Work when EmergencyStop triggers from an out-of-band source (e.g. Win32 Ctrl+Alt+Esc hotkey).
        let bus = Arc::clone(&mgr.event_bus);
        let rt_handle = tokio::runtime::Handle::try_current().ok();
        let weak_mgr = Arc::downgrade(&mgr);
        mgr.capabilities
            .desktop_lease_manager()
            .set_state_listener(Arc::new(move |state: DesktopLeaseState| {
                let emergency_holder_work_id = match &state {
                    DesktopLeaseState::EmergencyStopped {
                        previous_holder_work_id: Some(wid),
                        ..
                    } => Some(wid.clone()),
                    _ => None,
                };
                let work_id = match &state {
                    DesktopLeaseState::Held { holder_work_id, .. } => Some(holder_work_id.clone()),
                    DesktopLeaseState::EmergencyStopped {
                        previous_holder_work_id,
                        ..
                    } => previous_holder_work_id.clone(),
                    DesktopLeaseState::Free => None,
                };
                bus.publish_ephemeral(
                    EventScope {
                        project_id: None,
                        chat_id: None,
                        work_id,
                        worker_id: None,
                    },
                    EventMsg::DesktopLeaseChanged { state },
                );

                if let Some(holder_wid) = emergency_holder_work_id
                    && let Some(mgr_arc) = weak_mgr.upgrade()
                {
                    let handle_opt = rt_handle
                        .clone()
                        .or_else(|| tokio::runtime::Handle::try_current().ok());
                    if let Some(handle) = handle_opt
                        && let Ok(permit) = mgr_arc.lifecycle.admit()
                    {
                        handle.spawn(async move {
                            let _permit = permit;
                            let _ = mgr_arc.cancel_work(&holder_wid).await;
                        });
                    }
                }
            }));

        mgr
    }

    pub fn set_completion_observer(&self, observer: Arc<dyn WorkCompletionObserver>) {
        let mut guard = self
            .completion_observer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(observer);
    }

    /// Startup recovery (PRD §5.1): marks all previously in-flight Works as `interrupted_resumable`
    /// and expires stale pre-crash approvals without silently auto-resuming or touching disk.
    pub async fn recover_on_startup(&self) -> RuntimeResult<Vec<String>> {
        let _ = self.works_repo.expire_all_pending_approvals().await?;
        let interrupted = self.works_repo.interrupt_inflight_works().await?;
        let mut ids = Vec::with_capacity(interrupted.len());
        for work in interrupted {
            self.publish_work_state(
                &work.id,
                work.project_id,
                work.parent_chat_id,
                WorkStatus::InterruptedResumable,
            )
            .await;
            ids.push(work.id);
        }
        Ok(ids)
    }

    async fn publish_work_state(
        &self,
        work_id: &str,
        project_id: Option<String>,
        chat_id: Option<String>,
        status: WorkStatus,
    ) {
        self.event_bus
            .publish(
                EventScope {
                    project_id,
                    chat_id,
                    work_id: Some(work_id.to_owned()),
                    worker_id: None,
                },
                EventMsg::WorkStateChanged {
                    work_id: work_id.to_owned(),
                    status: status.as_str().to_owned(),
                },
            )
            .await;
    }

    // The committed row owns routing and status, even if its parent was deleted mid-run.
    async fn persist_work_status(
        &self,
        work_id: &str,
        patch: UpdateWorkState,
    ) -> RuntimeResult<WorkRecord> {
        let work = self.works_repo.update_work_state(work_id, patch).await?;
        self.publish_status(&work).await;
        Ok(work)
    }

    async fn publish_status(&self, work: &WorkRecord) {
        self.publish_work_state(
            &work.id,
            work.project_id.clone(),
            work.parent_chat_id.clone(),
            work.status,
        )
        .await;
    }

    pub fn max_concurrent_agents(&self) -> usize {
        self.concurrency_gate.limit()
    }

    pub fn set_max_concurrent_agents(&self, limit: usize) {
        self.concurrency_gate.set_limit(limit);
    }

    pub fn concurrency_gate(&self) -> Arc<openo1_heraclitus::dynamic_workflow::ConcurrencyGate> {
        Arc::clone(&self.concurrency_gate)
    }

    pub fn active_work_count(&self) -> usize {
        self.active_works
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|s| s.is_active_work())
            .count()
    }

    /// Returns whether any sibling Work in `batch_id` is still active (for Decision C fan-in).
    pub fn has_active_work_in_batch(&self, batch_id: &str) -> bool {
        self.active_works
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|s| s.batch_id() == Some(batch_id))
    }

    fn reserve_work_slot(
        self: &Arc<Self>,
        work_id: &str,
        state: WorkSlotState,
        busy_msg: String,
    ) -> RuntimeResult<WorkSlotGuard> {
        let permit = self.lifecycle.admit()?;
        let instance_id = state.instance_id();
        {
            let mut active = self
                .active_works
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active.contains_key(work_id) {
                return Err(RuntimeError::Busy(busy_msg));
            }
            active.insert(work_id.to_string(), state);
        }
        Ok(WorkSlotGuard {
            permit,
            manager: Arc::clone(self),
            work_id: work_id.to_string(),
            instance_id,
            done_tx: None,
            armed: true,
        })
    }

    pub fn work_runtime_dir(&self, work_id: &str) -> PathBuf {
        self.home_dir.join("works").join(work_id)
    }

    pub fn project_sandbox_dir(&self, project_id: &str) -> PathBuf {
        self.home_dir.join("sandboxes").join(project_id)
    }

    fn current_loopback_port(&self) -> Option<u16> {
        let p = self.daemon_loopback_port.load(Ordering::Relaxed);
        if p == 0 { None } else { Some(p) }
    }

    // -----------------------------------------------------------------------
    // Work Queries
    // -----------------------------------------------------------------------

    pub async fn list_works(
        &self,
        project_id: Option<&str>,
        parent_chat_id: Option<&str>,
        status: Option<WorkStatus>,
        limit: usize,
    ) -> RuntimeResult<Vec<WorkRecord>> {
        Ok(self
            .works_repo
            .list_works(project_id, parent_chat_id, status, limit)
            .await?)
    }

    pub async fn get_work(&self, work_id: &str) -> RuntimeResult<WorkRecord> {
        self.works_repo
            .get_work(work_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "work",
                id: work_id.to_string(),
            })
    }

    /// Admission counts belong to this running instance only. A pending
    /// instruction still has time to be delivered until the instance stops.
    pub(crate) fn live_steering(&self, work_id: &str) -> Option<Value> {
        let progress = {
            let works = self.active_works.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(&works.get(work_id)?.running()?.progress)
        };
        let progress = progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        progress.steering_scope.as_ref()?;
        Some(json!({
            "queued": progress.queued,
            "delivered": progress.delivered,
            "pending": progress.queued.saturating_sub(progress.delivered),
        }))
    }

    /// Snapshot in-memory phase and token usage for a running Work without
    /// nesting the inner RwLocks under `active_works`.
    pub(crate) fn live_metrics(&self, work_id: &str) -> Option<(String, TokenUsage)> {
        let (phase, usage) = {
            let works = self.active_works.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let handle = works.get(work_id)?.running()?;
            (Arc::clone(&handle.phase), Arc::clone(&handle.usage))
        };
        let phase = phase
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let usage = *usage
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((phase, usage))
    }

    /// Waits for a running Work to reach completion (primarily for embedded CLI/test integration).
    pub async fn wait_for_work(&self, work_id: &str) -> RuntimeResult<WorkRecord> {
        let maybe_rx = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(work_id)
                .and_then(|s| s.running())
                .map(|h| h.done_rx.clone())
        };
        if let Some(mut rx) = maybe_rx {
            let _ = rx.wait_for(|done| *done).await;
        }
        self.get_work(work_id).await
    }

    // -----------------------------------------------------------------------
    // Create & Launch Concurrent Work
    // -----------------------------------------------------------------------

    pub(crate) fn set_activity_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        *self
            .activity_observer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
    }

    fn note_activity(&self) {
        if let Some(obs) = self
            .activity_observer
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            obs();
        }
    }

    pub fn has_active_work(&self) -> bool {
        self.active_works
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|slot| matches!(slot, WorkSlotState::Running(_)))
    }

    pub async fn get_work_context_stats(
        &self,
        work_id: &str,
    ) -> Option<openo1_protocol::WorkContextStats> {
        let live = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(work_id)
                .and_then(|s| s.running())
                .and_then(|h| h.context_stats.read().ok().and_then(|v| v.clone()))
        };
        if live.is_some() {
            return live;
        }
        self.works_repo
            .latest_work_context_stats(work_id)
            .await
            .ok()
            .flatten()
    }

    pub async fn create_work(self: &Arc<Self>, req: StartWorkRequest) -> RuntimeResult<WorkRecord> {
        self.note_activity();
        self.start_creation(req).await?.running().await
    }

    pub(crate) async fn start_creation(
        self: &Arc<Self>,
        mut req: StartWorkRequest,
    ) -> RuntimeResult<WorkStart> {
        // Resolve the project and model under admission. The slot acquires
        // its own permit only after preflight, before writing a Work row.
        let _preflight = self.lifecycle.admit()?;
        // Check before /plan can switch the request to its read-only route.
        require_available_tier(req.execution_tier)?;
        if req.prompt.trim().is_empty() || WorkIntent::parse(&req.prompt).is_some_and(|(_, body)| body.is_empty()) {
            return Err(RuntimeError::InvalidArgument(
                "work prompt cannot be empty".to_string(),
            ));
        }

        let explicit_swarm = req.execution_tier == Some(OrchestrationProfileKind::Swarm);
        self.resolve_preferences(&mut req).await?;
        let intent = WorkIntent::parse(&req.prompt).map(|pair| pair.0);
        if (explicit_swarm && intent == Some(WorkIntent::Plan))
            || (req.execution_tier == Some(OrchestrationProfileKind::Swarm)
                && (req.workflow_json.is_some() || req.boost_route.is_some()))
        {
            return Err(RuntimeError::InvalidArgument(
                "Swarm 任务不能同时指定只读规划、可执行工作流或 Boost 专员路线。".into(),
            ));
        }
        if intent == Some(WorkIntent::Plan) {
            if req.workflow_json.is_some() || req.boost_route.is_some() {
                return Err(RuntimeError::InvalidArgument(
                    "只读规划不能同时指定可执行工作流或专员路线。".into(),
                ));
            }
            // A plan has no execution phase, worker lease or merge. This
            // one-off route never writes back to the user's Work settings.
            req.execution_tier = Some(OrchestrationProfileKind::Standard);
        }
        let project = match req.project_id.as_deref() {
            Some(pid) => Some(self.projects_repo.get_project(pid).await?.ok_or_else(|| {
                RuntimeError::NotFound {
                    entity: "project",
                    id: pid.to_string(),
                }
            })?),
            None => None,
        };

        if project.as_ref().is_some_and(|p| p.project_kind != openo1_storage::ProjectKind::Work) {
            return Err(RuntimeError::InvalidArgument("Work 只能使用 Work 项目的目录和权限。".into()));
        }

        // Parse optional dynamic workflow definition upfront so invalid JSON fails fast (400).
        let workflow_runtime = if let Some(ref wf_val) = req.workflow_json {
            let wf_str = serde_json::to_string(wf_val)?;
            let rt = WorkflowRuntime::from_json(&wf_str).map_err(|e| {
                RuntimeError::InvalidArgument(format!("workflow validation failed: {e}"))
            })?;
            Some(Arc::new(rt))
        } else {
            None
        };

        // Ensure LLM provider/router is configured BEFORE creating a work that would fail immediately.
        let tier = req.execution_tier.unwrap_or_default();
        let boost = workflow_runtime.is_none() && tier == OrchestrationProfileKind::Boost;
        if req.boost_route.is_some() && !boost {
            return Err(RuntimeError::InvalidArgument(
                "boost_route 仅适用于未指定工作流的 Boost 任务。".into(),
            ));
        }
        let mut boost_input = BoostInput::default();
        let path = if boost {
            boost_input.route = req.boost_route;
            if let Some(spec) = &req.dispatch_spec {
                boost_input.acceptance_criteria = spec.acceptance_criteria.iter()
                    .filter(|item| !item.trim().is_empty()).cloned().collect();
            }
            let triage = IntakeTriage::boost(&req.prompt, &boost_input);
            BoostRoute::from_goal(&triage.goal).specialist()
                .map_or(WorkModelPath::Standard, WorkModelPath::Boost)
        } else if workflow_runtime.is_none()
            && matches!(
                tier,
                OrchestrationProfileKind::Standard | OrchestrationProfileKind::Workflow
            )
        {
            WorkModelPath::Standard
        } else {
            WorkModelPath::Orchestrated { needs_planner: true }
        };
        let budget_mode = req.budget_mode.unwrap_or_default();
        let model_router = self
            .model_pool
            .build_work_router(req.model_override.as_ref(), req.reasoning_effort, path)
            .await?;

        // Build Work record ID first and reserve its active slot atomically (RAII-guarded).
        let work_id = format!("work_{}", uuid::Uuid::new_v4().simple());
        let instance_id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let slot_guard = self.reserve_work_slot(
            &work_id,
            WorkSlotState::Reserved {
                instance_id,
                batch_id: req.batch_id.clone(),
            },
            format!("work '{work_id}' slot already reserved"),
        )?;
        let (workspace_root, mut effective_policy, origin) =
            self.resolve_workspace_and_policy(&work_id, project.as_ref(), &req)?;
        if intent == Some(WorkIntent::Plan) {
            effective_policy.intersect(CapabilityPolicy::for_read_only());
            effective_policy.allow_shell = false;
        }
        let permissions = WorkPermissions {
            tier: req.permission_tier.unwrap_or(PermissionTier::FullAccess)
                .intersect(effective_policy.permission_tier),
            ceiling: effective_policy.clone(),
            revision: 0,
        };
        let (workspace_root, initial_fp) = tokio::task::spawn_blocking(move || {
            let fp = WorkspaceCleanlinessSnapshot::capture(&workspace_root)
                .ok()
                .map(|s| s.fingerprint);
            (workspace_root, fp)
        })
        .await
        .map_err(|e| RuntimeError::Internal(format!("workspace scan failed: {e}")))?;

        // Assemble strictly Work-isolated prompt (explicit WorkDispatchSpec + Project Memories ONLY).
        let isolated_prompt = self
            .compose_isolated_work_prompt(&req, project.as_ref(), boost.then_some(&mut boost_input))
            .await?;

        let input = CreateWork {
            id: Some(work_id.clone()),
            project_id: req.project_id,
            parent_chat_id: req.parent_chat_id,
            parent_node_id: req.parent_node_id,
            title: req.title,
            prompt: req.prompt,
            execution_tier: req.execution_tier,
            model_override: req.model_override,
            reasoning_effort: req.reasoning_effort,
            budget_mode,
            callback_policy: req.callback_policy,
            workdir: Some(workspace_root.to_string_lossy().into_owned()),
            workspace_fingerprint: initial_fp,
        };
        let mut work_attachments: Vec<CreateWorkAttachment> = Vec::new();
        if let Some(ref spec) = req.dispatch_spec {
            for aid in &spec.artifact_ids {
                let id = aid.trim();
                if id.is_empty() {
                    continue;
                }
                if id.starts_with("xref_") {
                    let meta = self.library_repo.get_external_ref(id).await.ok().flatten();
                    work_attachments.push(CreateWorkAttachment {
                        artifact_id: None,
                        external_ref_id: Some(id.to_owned()),
                        display_name: meta
                            .as_ref()
                            .map(|x| x.display_name.clone())
                            .unwrap_or_else(|| id.to_owned()),
                        mime_type: meta
                            .as_ref()
                            .map(|x| x.mime_type.clone())
                            .unwrap_or_default(),
                        byte_len: meta.map_or(0, |x| x.byte_len),
                        storage_mode: LibraryStorageMode::ExternalRef,
                    });
                } else if id.starts_with("art_") {
                    let meta = self
                        .library_repo
                        .artifact_display_meta(id)
                        .await
                        .ok()
                        .flatten();
                    work_attachments.push(CreateWorkAttachment {
                        artifact_id: Some(id.to_owned()),
                        external_ref_id: None,
                        display_name: meta
                            .as_ref()
                            .map(|(n, _, _)| n.clone())
                            .unwrap_or_else(|| id.to_owned()),
                        mime_type: meta
                            .as_ref()
                            .map(|(_, m, _)| m.clone())
                            .unwrap_or_default(),
                        byte_len: meta.map_or(0, |(_, _, l)| l),
                        storage_mode: LibraryStorageMode::ManagedBlob,
                    });
                }
            }
            for xid in &spec.external_ref_ids {
                let id = xid.trim();
                if id.starts_with("xref_")
                    && !work_attachments
                        .iter()
                        .any(|a| a.external_ref_id.as_deref() == Some(id))
                {
                    let meta = self.library_repo.get_external_ref(id).await.ok().flatten();
                    work_attachments.push(CreateWorkAttachment {
                        artifact_id: None,
                        external_ref_id: Some(id.to_owned()),
                        display_name: meta
                            .as_ref()
                            .map(|x| x.display_name.clone())
                            .unwrap_or_else(|| id.to_owned()),
                        mime_type: meta
                            .as_ref()
                            .map(|x| x.mime_type.clone())
                            .unwrap_or_default(),
                        byte_len: meta.map_or(0, |x| x.byte_len),
                        storage_mode: LibraryStorageMode::ExternalRef,
                    });
                }
            }
        }
        let manager = Arc::clone(self);
        Ok(WorkStart(tokio::spawn(async move {
            let running_record = manager
                .works_repo
                .create_running_work_with_attachments(
                    input,
                    WorkWorkspace {
                        permissions: Some(permissions),
                        origin: Some(origin),
                        project,
                    },
                    req.expected_parent_project,
                    work_attachments,
                )
                .await?;
            manager.publish_status(&running_record).await;
            let mut engine_cfg = manager.build_engine_config(
                &work_id,
                workspace_root,
                effective_policy,
                running_record.execution_tier,
                budget_mode,
                req.max_turns_override,
                workflow_runtime,
            );
            engine_cfg.work_intent = intent;
            engine_cfg.boost_input = boost_input;
            engine_cfg.work_project = running_record.project_id.is_some();
            engine_cfg.independent_scratch = origin == WorkspaceOrigin::Scratch;
            manager.spawn_work_task(
                slot_guard,
                running_record.clone(),
                isolated_prompt,
                req.batch_id,
                engine_cfg,
                path,
                model_router,
                None,
                0,
            );
            Ok(running_record)
        })))
    }

    // -----------------------------------------------------------------------
    // Explicit Resume (with Workspace Drift Pre-Flight Check)
    // -----------------------------------------------------------------------

    /// Pre-migration workflows can share the locked tier in SQLite. Only the
    /// linked, verified workflow checkpoint identifies an independent run.
    /// Never infer its type from a prompt, phase, title or a client flag.
    async fn legacy_workflow(&self, work: &WorkRecord) -> Option<ResumeCheckpoint> {
        if work.execution_tier != OrchestrationProfileKind::Pro
            || !matches!(
                work.status,
                WorkStatus::Paused | WorkStatus::InterruptedResumable | WorkStatus::Cancelled
            )
        {
            return None;
        }
        let dir = self.work_runtime_dir(&work.id);
        let id = work.id.clone();
        let binding = CheckpointBinding {
            seq: work.checkpoint_seq,
            sha256: work.checkpoint_sha256.clone(),
            rolled_back: Vec::new(),
        };
        tokio::task::spawn_blocking(move || {
            ResumeCheckpoint::load(&dir, &id, WorkExecutionTier::Pro, &binding)
                .ok()
                .filter(ResumeCheckpoint::is_workflow)
        })
        .await
        .ok()
        .flatten()
    }

    /// Detail-only hint. An actual resume reads again under the Work slot.
    pub async fn is_independent_workflow(&self, work: &WorkRecord) -> bool {
        self.legacy_workflow(work).await.is_some()
    }

    pub async fn resume_work(
        self: &Arc<Self>,
        work_id: &str,
        req: ResumeWorkRequest,
    ) -> RuntimeResult<WorkRecord> {
        self.note_activity();
        self.start_resume(work_id, req).await?.running().await
    }

    pub(crate) async fn start_resume(
        self: &Arc<Self>,
        work_id: &str,
        req: ResumeWorkRequest,
    ) -> RuntimeResult<WorkStart> {
        // Atomically reserve the work slot BEFORE any `.await` to eliminate TOCTOU double-spawns
        // or overlap with a concurrent `rollback_work`.
        let instance_id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let slot_guard = self.reserve_work_slot(
            work_id,
            WorkSlotState::Reserved {
                instance_id,
                batch_id: None,
            },
            format!("work '{work_id}' is already running or rolling back"),
        )?;

        let work = self.get_work(work_id).await?;
        let legacy = if work.execution_tier == OrchestrationProfileKind::Pro {
            Some(self.legacy_workflow(&work).await.ok_or(RuntimeError::WorkTierLocked)?)
        } else {
            None
        };
        if work.status == WorkStatus::Completed {
            return Err(RuntimeError::conflict(
                "work_already_completed",
                "work",
                work_id,
                "work is already completed; nothing to resume",
                Value::Null,
            ));
        }

        require_workspace_review(&work, req.reviewed_checkpoint.as_ref())?;
        // A verified partial rollback permits another reviewed rollback, never
        // a restart of a failed Work. Explicit API resumes of cancelled Works
        // remain supported. Startup maps abandoned in-flight rows to InterruptedResumable.
        if !matches!(
            work.status,
            WorkStatus::Paused | WorkStatus::InterruptedResumable | WorkStatus::Cancelled
        ) {
            return Err(RuntimeError::conflict(
                "work_not_resumable",
                "work",
                work_id,
                "当前任务状态不允许续跑。",
                json!({ "work_id": work_id, "status": work.status }),
            ));
        }
        let runtime_dir = self.work_runtime_dir(work_id);
        let (workspace_root, policy, workspace) = self.existing_workspace(&work).await?;

        let rolled_back = match &work.checkpoint_sha256 {
            Some(digest) => {
                self.works_repo
                    .checkpoint_rollback_paths(work_id, work.checkpoint_seq, digest)
                    .await?
            }
            None => Vec::new(),
        };
        let binding = CheckpointBinding {
            seq: work.checkpoint_seq,
            sha256: work.checkpoint_sha256.clone(),
            rolled_back,
        };

        let mut engine_cfg = self.build_engine_config(
            work_id,
            workspace_root,
            policy,
            work.execution_tier,
            work.budget_mode,
            None,
            None,
        );

        engine_cfg.work_intent = WorkIntent::parse(&work.prompt).map(|pair| pair.0);
        engine_cfg.reset_output_access = work.permission_revision > 0;
        engine_cfg.work_project = workspace.project.is_some();
        // existing_workspace has already verified that a legacy independent
        // task with no recorded origin uses its own scratch directory.
        engine_cfg.independent_scratch = !engine_cfg.work_project
            && matches!(workspace.origin, None | Some(WorkspaceOrigin::Scratch));
        let resume_opts = ResumeOptions {
            reviewed_checkpoint: req.reviewed_checkpoint,
            allow_workspace_drift: req.allow_workspace_drift,
            inject_guidance: req.inject_guidance,
        };

        // Fail before publishing Running and move the checked state into the
        // detached task. Release the workspace before resolving the model.
        let guard = self
            .capabilities
            .coordinator()
            .acquire(
                ConcurrencyDomain::WorkspaceGlobal {
                    workdir: engine_cfg.workspace_root.clone(),
                },
                ResourcePriority::Interactive,
            )
            .await;
        let config = engine_cfg.clone();
        let id = work_id.to_owned();
        let prepared = tokio::task::spawn_blocking(move || -> RuntimeResult<_> {
            let _guard = guard;
            let failure = |e: ResumeError| RuntimeError::from_work_control(&id, e.into());
            let saved = match legacy {
                Some(saved) => saved,
                None => ResumeCheckpoint::load(&runtime_dir, &id, config.execution_tier, &binding)
                    .map_err(failure)?,
            };
            if !saved.is_workflow() {
                // A checkpoint may be newer than its SQLite projection.
                require_available_tier(Some(saved.profile()))?;
            }
            PreparedWorkResume::prepare_loaded(saved, &config, binding, resume_opts).map_err(failure)
        })
        .await
        .map_err(|e| RuntimeError::Internal(format!("resume preflight failed: {e}")))??;

        let path = if prepared.is_standard() {
            WorkModelPath::Standard
        } else if let Some(role) = prepared.boost_specialist() {
            WorkModelPath::Boost(role)
        } else {
            WorkModelPath::Orchestrated {
                needs_planner: prepared.needs_planning(),
            }
        };
        let model_router = self
            .model_pool
            .build_work_router(work.model_override.as_ref(), work.reasoning_effort, path)
            .await?;
        let prior_worked_ms = work
            .result
            .as_ref()
            .and_then(|r| r.get("worked_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let consumed_ids = prepared.consumed_injection_ids().to_vec();
        let ckpt_seq = prepared.checkpoint_seq();
        let manager = Arc::clone(self);
        Ok(WorkStart(tokio::spawn(async move {
            let pending_injections = manager
                .recovery_repo
                .reconcile_injections_on_resume(&work.id, &consumed_ids, ckpt_seq)
                .await?;
            let running_record = manager
                .works_repo
                .update_work_state_checked(
                    &work.id,
                    UpdateWorkState {
                        status: Some(WorkStatus::Running),
                        phase: Some("resuming".to_string()),
                        summary: Some(None),
                        result: Some(None),
                        error_message: Some(None),
                        ..Default::default()
                    },
                    Some(workspace),
                )
                .await?;
            manager.publish_status(&running_record).await;
            manager.spawn_work_task(
                slot_guard,
                running_record.clone(),
                work.prompt,
                None,
                engine_cfg,
                path,
                model_router,
                Some(prepared),
                prior_worked_ms,
            );
            for inj in pending_injections {
                let _ = manager
                    .inject_work_inner(
                        &running_record.id,
                        WorkInjection {
                            injection_id: Some(inj.id),
                            message: inj.message,
                            artifact_ids: inj.artifact_ids,
                            external_ref_ids: inj.external_ref_ids,
                            target_worker_id: inj.target_worker_id,
                        },
                        false,
                    )
                    .await;
            }
            Ok(running_record)
        })))
    }

    // -----------------------------------------------------------------------
    // Cancel, Mid-Flight Inject & Worker Control
    // -----------------------------------------------------------------------

    pub async fn cancel_work(self: &Arc<Self>, work_id: &str) -> RuntimeResult<WorkRecord> {
        let running = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.get(work_id) {
                Some(WorkSlotState::Running(handle)) => {
                    handle.cancel.cancel();
                    Some(handle.done_rx.clone())
                }
                Some(WorkSlotState::RollingBack { .. }) => {
                    return Err(RuntimeError::Busy(format!(
                        "work '{work_id}' is currently rolling back"
                    )));
                }
                Some(WorkSlotState::Reserved { .. }) => {
                    return Err(RuntimeError::Busy(format!(
                        "work '{work_id}' is currently starting; retry cancel shortly"
                    )));
                }
                None => None,
            }
        };
        if let Some(mut done) = running {
            // Only this instance's runner may commit the outcome. Its cleanup
            // and final review/completion take precedence over a late cancel.
            let _ = done.wait_for(|finished| *finished).await;
            return self.get_work(work_id).await;
        }

        // Exclude both resume and rollback before reading the inactive row.
        // If a new instance won the slot, do not touch its approvals or status.
        let _slot = self.reserve_work_slot(
            work_id,
            WorkSlotState::Reserved {
                instance_id: self.next_instance_id.fetch_add(1, Ordering::Relaxed),
                batch_id: None,
            },
            format!("work '{work_id}' is busy"),
        )?;
        let existing = self.get_work(work_id).await?;
        if existing.status.is_terminal() || existing.workspace_review_required() {
            return Ok(existing);
        }
        if self.checkpoint_needs_review(&existing).await? {
            return self
                .persist_work_status(
                    work_id,
                    UpdateWorkState {
                        status: Some(WorkStatus::Paused),
                        phase: Some("workspace_review_required".into()),
                        error_message: Some(Some("工作区已保留，请人工审阅文件变更。".into())),
                        ..Default::default()
                    },
                )
                .await;
        }
        self.abort_scope_approvals(work_id).await;
        self.capabilities.dispose_scope(work_id).await;
        self.persist_work_status(
            work_id,
            UpdateWorkState {
                status: Some(WorkStatus::Cancelled),
                phase: Some("aborted".to_string()),
                error_message: Some(Some("任务已取消。".into())),
                ..Default::default()
            },
        )
        .await
    }

    // A crash may leave the final review checkpoint ahead of SQLite. Read the
    // verified projection only for an inactive cancellation, without diff blobs.
    async fn checkpoint_needs_review(&self, work: &WorkRecord) -> RuntimeResult<bool> {
        let dir = self.work_runtime_dir(&work.id).join("checkpoints");
        let id = work.id.clone();
        let binding = CheckpointBinding {
            seq: work.checkpoint_seq,
            sha256: work.checkpoint_sha256.clone(),
            rolled_back: Vec::new(),
        };
        tokio::task::spawn_blocking(move || -> Result<bool, WorkControlError> {
            let snapshot = if dir.try_exists().map_err(StoreError::from)? {
                CheckpointStore::new(dir)?.load_work_ledger(&id)
            } else {
                Err(StoreError::NotFound(id))
            };
            match snapshot {
                Ok(snapshot) => {
                    binding.check_identity(&snapshot.meta)?;
                    Ok(snapshot.workspace_review_required)
                }
                Err(StoreError::NotFound(_)) if binding.seq == 0 && binding.sha256.is_none() => {
                    Ok(false)
                }
                Err(StoreError::NotFound(_)) => Err(ResumeError::CheckpointChanged.into()),
                Err(err) => Err(err.into()),
            }
        })
        .await
        .map_err(|e| RuntimeError::Internal(format!("cancel preflight failed: {e}")))?
        .map_err(|err| RuntimeError::from_work_control(&work.id, err))
    }

    pub async fn cancel_all_active(&self) {
        let pending: Vec<_> = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .values()
                .filter_map(WorkSlotState::running)
                .map(|handle| {
                    handle.cancel.cancel();
                    handle.done_rx.clone()
                })
                .collect()
        };
        for mut done in pending {
            let _ = done.wait_for(|finished| *finished).await;
        }
    }

    pub async fn inject_work(&self, work_id: &str, injection: WorkInjection) -> RuntimeResult<()> {
        self.note_activity();
        self.inject_work_inner(work_id, injection, true).await
    }

    async fn inject_work_inner(
        &self,
        work_id: &str,
        mut injection: WorkInjection,
        persist_new: bool,
    ) -> RuntimeResult<()> {
        if injection.message.trim().is_empty()
            && injection.artifact_ids.is_empty()
            && injection.external_ref_ids.is_empty()
        {
            return Err(RuntimeError::InvalidArgument(
                "injection must contain a non-empty message or attachment IDs".to_string(),
            ));
        }
        let progress = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(work_id)
                .and_then(|s| s.running())
                .map(|h| Arc::clone(&h.progress))
        };
        let Some(progress) = progress else {
            // Distinguish NotFound vs not-running Conflict.
            let _ = self.get_work(work_id).await?;
            return Err(RuntimeError::conflict(
                "work_not_running",
                "work",
                work_id,
                "cannot inject steering guidance into a Work that is not currently running",
                Value::Null,
            ));
        };
        // Validate targeting and open channel BEFORE inserting into `work_injections`
        // so rejected requests never leave zombie `queued` rows behind.
        {
            let guard = progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.validate_injection(&injection, persist_new)?;
            if !guard.inject_tx.as_ref().is_some_and(|tx| !tx.is_closed()) {
                return Err(RuntimeError::conflict(
                    "work_not_running",
                    "work",
                    work_id,
                    "work injection channel closed",
                    Value::Null,
                ));
            }
        }
        let persisted_id = if persist_new {
            let mut art_ids = Vec::new();
            let mut xref_ids = injection.external_ref_ids.clone();
            for raw in &injection.artifact_ids {
                let id = raw.trim();
                if id.starts_with("xref_") {
                    if !xref_ids.iter().any(|x| x == id) {
                        xref_ids.push(id.to_owned());
                    }
                } else if !id.is_empty() && !art_ids.iter().any(|a| a == id) {
                    art_ids.push(id.to_owned());
                }
            }
            let record = self
                .recovery_repo
                .enqueue_work_injection(
                    injection.injection_id.clone(),
                    work_id,
                    injection.target_worker_id.clone(),
                    injection.message.clone(),
                    art_ids,
                    xref_ids,
                )
                .await?;
            injection.injection_id = Some(record.id.clone());
            Some(record.id)
        } else {
            None
        };
        let send_result = {
            let mut progress = progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let validation = progress.validate_injection(&injection, persist_new);
            if progress.single_agent {
                injection.target_worker_id = None;
            }
            if let Err(err) = validation {
                Err(err)
            } else if !progress
                .inject_tx
                .as_ref()
                .is_some_and(|tx| tx.send(injection).is_ok())
            {
                Err(RuntimeError::conflict(
                    "work_not_running",
                    "work",
                    work_id,
                    "work injection channel closed",
                    Value::Null,
                ))
            } else {
                if let Some(scope) = progress.steering_scope.clone() {
                    progress.queued = progress.queued.saturating_add(1);
                    self.event_bus.publish_ephemeral(
                        scope,
                        EventMsg::WorkSteering {
                            run_id: work_id.to_owned(),
                            status: "queued".into(),
                            count: 1,
                        },
                    );
                }
                Ok(())
            }
        };
        if let Err(err) = send_result {
            if let Some(id) = persisted_id {
                let _ = self
                    .recovery_repo
                    .transition_work_injection_state(work_id, &id, WorkInjectionState::Cancelled, None)
                    .await;
            }
            return Err(err);
        }
        Ok(())
    }

    pub async fn control_worker(
        &self,
        work_id: &str,
        worker_id: String,
        action: WorkerControlAction,
    ) -> RuntimeResult<()> {
        let tx = {
            let guard = self
                .active_works
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .get(work_id)
                .and_then(|s| s.running())
                .map(|h| (h.worker_control_tx.clone(), Arc::clone(&h.progress)))
        };
        let Some((tx, progress)) = tx else {
            let _ = self.get_work(work_id).await?;
            return Err(RuntimeError::conflict(
                "work_not_running",
                "work",
                work_id,
                "cannot control worker on a Work that is not currently running",
                Value::Null,
            ));
        };
        let tx = tx.ok_or_else(|| {
            RuntimeError::conflict(
                "worker_control_unsupported",
                "work",
                work_id,
                "单 Agent 任务没有可单独控制的子成员。请直接补充指令或停止整个任务。",
                Value::Null,
            )
        })?;
        let progress = progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        progress.validate_target(&worker_id)?;
        tx.send((worker_id, action)).map_err(|_| {
            RuntimeError::conflict(
                "work_not_running",
                "work",
                work_id,
                "worker control channel closed",
                Value::Null,
            )
        })
    }

    // -----------------------------------------------------------------------
    // Structured Diff & CAS Conflict-Checked Rollback
    // -----------------------------------------------------------------------

    pub async fn get_work_diff(&self, work_id: &str) -> RuntimeResult<WorkDiffSummary> {
        let work = self.get_work(work_id).await?;
        let requires_review = work.workspace_review_required();
        let binding = CheckpointBinding {
            seq: work.checkpoint_seq,
            sha256: work.checkpoint_sha256,
            rolled_back: Vec::new(),
        };
        let runtime_dir = self.work_runtime_dir(work_id);
        let wid = work_id.to_string();
        let res = tokio::task::spawn_blocking(move || {
            HeraclitusEngine::inspect_bound_work_diff(&runtime_dir, &wid, None, &binding)
        })
        .await
        .map_err(|e| RuntimeError::Internal(format!("diff task failed: {e}")))?;

        match res {
            Ok(mut summary) => {
                summary.workspace_review_required |= requires_review;
                Ok(summary)
            }
            Err(WorkControlError::Store(StoreError::NotFound(_))) => Ok(WorkDiffSummary {
                work_id: work_id.to_string(),
                checkpoint_seq: None,
                checkpoint_sha256: None,
                workspace_review_required: requires_review,
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
            }),
            Err(err) => Err(RuntimeError::from_work_control(work_id, err)),
        }
    }

    pub async fn rollback_work(
        self: &Arc<Self>,
        work_id: &str,
        req: RollbackWorkRequest,
    ) -> RuntimeResult<WorkRollbackOutcome> {
        req.validate()?;
        // Atomically reserve a `RollingBack` slot BEFORE any `.await` so concurrent
        // `resume_work` or duplicate `rollback_work` calls cannot overlap with disk writes.
        let instance_id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let rollback_guard = self.reserve_work_slot(
            work_id,
            WorkSlotState::RollingBack { instance_id },
            format!("cannot rollback work '{work_id}' while it is running or already rolling back"),
        )?;

        let work = self.get_work(work_id).await?;
        require_workspace_review(
            &work,
            req.reviewed_checkpoint
                .as_ref()
                .filter(|_| req.paths.is_some() && req.expected_checkpoint_seq.is_some()),
        )?;
        let workspace_root = self.rollback_workspace(&work).await?;
        let runtime_dir = self.work_runtime_dir(work_id);
        let wid = work_id.to_string();
        let binding = CheckpointBinding {
            seq: work.checkpoint_seq,
            sha256: work.checkpoint_sha256.clone(),
            rolled_back: Vec::new(),
        };
        // A cancelled caller may drop out of the queue before disk work starts.
        // Once admitted, the blocking operation owns both guards and the detached
        // coordinator keeps the Work reserved through the SQLite commit.
        let workspace_guard = self
            .capabilities
            .coordinator()
            .acquire(
                ConcurrencyDomain::WorkspaceGlobal {
                    workdir: workspace_root.clone(),
                },
                ResourcePriority::Interactive,
            )
            .await;
        // An unrelated writer may have held this directory for a long time.
        // Resolve project permissions again before admitting the disk operation.
        if self.rollback_workspace(&work).await? != workspace_root {
            return Err(workspace::changed(&work.id));
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let work_id = wid.clone();
            let (result, _slot) = tokio::task::spawn_blocking(move || {
                let _workspace_guard = workspace_guard;
                let result = HeraclitusEngine::rollback_bound_with_ledger(
                    &workspace_root,
                    &runtime_dir,
                    &wid,
                    None,
                    req.paths.as_deref(),
                    req.force,
                    req.expected_checkpoint_seq,
                    req.expected_conflicts.as_deref(),
                    &binding,
                    req.reviewed_checkpoint.as_ref(),
                );
                (result, rollback_guard)
            })
            .await
            .map_err(|e| RuntimeError::Internal(format!("rollback task failed: {e}")))?;
            let (outcome, snapshot) = match result {
                Ok(success) => success,
                Err(WorkControlError::RollbackPartial { partial, snapshot }) => {
                    let paths = partial.restored_files.iter()
                        .chain(&partial.deleted_files)
                        .cloned()
                        .collect();
                    // Keep the receipt even on a second failure in the writer.
                    // Never bind skipped targets or an unverified fingerprint.
                    let saved = async {
                        let (checkpoint, changes) = Self::checkpoint_payload(
                            &work_id, snapshot.meta, snapshot.ledger, None, None,
                        )?;
                        let route = manager.works_repo.sync_partial_rollback(
                            &work_id, checkpoint, changes, paths,
                        ).await?;
                        manager.publish_work_state(
                            &work_id, route.project_id, route.parent_chat_id, route.status,
                        ).await;
                        Ok::<(), RuntimeError>(())
                    }.await;
                    if let Err(err) = &saved {
                        tracing::error!(%work_id, %err, "could not persist interrupted rollback");
                    }
                    return Err(RuntimeError::RollbackPartial {
                        work_id,
                        partial,
                        bookkeeping_saved: saved.is_ok(),
                    });
                }
                Err(err) => return Err(RuntimeError::from_work_control(&work_id, err)),
            };
            let paths = outcome.restored_files.iter()
                .chain(&outcome.deleted_files)
                .chain(&outcome.skipped_already_clean)
                .cloned()
                .collect();
            let rollback = Some((paths, outcome.new_workspace_fingerprint.clone()));
            if let Err(err) = manager.sync_checkpoint(
                &work_id, snapshot.meta, snapshot.ledger, None, None, rollback,
            ).await {
                tracing::error!(%work_id, %err, "workspace rollback finished but SQLite bookkeeping failed");
                return Err(RuntimeError::RollbackBookkeepingFailed {
                    work_id, outcome: Box::new(outcome),
                });
            }
            Ok(outcome)
        })
        .await
        .map_err(|e| RuntimeError::Internal(format!("rollback coordinator failed: {e}")))?
    }

    // -----------------------------------------------------------------------
    // Multi-Client Rehydratable Approvals
    // -----------------------------------------------------------------------

    /// Cancel live waiters synchronously, before waiting for any I/O. Only
    /// the broker chooses them. Historical rows cannot name a live worker.
    pub async fn abort_scope_approvals(&self, scope_id: &str) {
        self.approval_broker.abort_scope_and_children(scope_id);
        // An early answer can have no matching SQLite row at all.
        self.event_bus.wait_for_approval_receipts(scope_id).await;
        self.event_bus.repair_approval_audits(Some(scope_id)).await;
        let rows = match self
            .works_repo
            .pending_approvals_in_scope(Some(scope_id))
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                tracing::warn!("could not check for stale approvals during cleanup");
                return;
            }
        };
        for view in rows {
            let publisher = self.event_bus.order_approval(&view.approval_id).await;
            // A new Chat turn may have started during the read. A successful
            // decision with a failed audit write must never turn into Abort.
            if self
                .approval_broker
                .get_pending(&view.approval_id)
                .is_some()
                || publisher.awaiting_repair().is_some()
            {
                continue;
            }
            match self.approval_broker.recent_decision(&view.approval_id) {
                Some(ReviewDecision::Abort) => publisher.abort(view, None, "scope_aborted").await,
                Some(decision) => {
                    if self
                        .works_repo
                        .record_approval_decision(view, decision, None)
                        .await
                        .is_err()
                    {
                        tracing::error!("could not repair a previously delivered approval");
                    }
                }
                None => {
                    if self.works_repo.expire_pending_approval(view).await.is_err() {
                        tracing::warn!("could not expire unconfirmed approval");
                    }
                }
            }
        }
    }

    pub async fn list_pending_approvals(
        &self,
        work_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> RuntimeResult<Vec<PendingApprovalView>> {
        // Live ApprovalBroker is the authoritative source of active pending approvals;
        // stale pre-crash rows are expired on startup and aborted scopes are cleaned up in DB.
        Ok(self.approval_broker.list_pending_filtered(work_id, chat_id))
    }

    pub(crate) fn pending_work_counts<'a>(
        &self,
        chat_id: &str,
        work_ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<&'a str, usize> {
        self.approval_broker.pending_work_counts(chat_id, work_ids)
    }

    pub async fn resolve_approval(
        &self,
        approval_id: &str,
        decision: ReviewDecision,
        resolved_by: Option<String>,
    ) -> RuntimeResult<ApprovalResolution> {
        // A request cancelled at the ordering gate has not touched the broker.
        // After delivery there is no await before the tracked owner takes over.
        let permit = self.lifecycle.admit()?;
        let publisher = self.event_bus.order_approval(approval_id).await;
        let queued = publisher.awaiting_repair();
        let outcome = match queued {
            Some(previous_decision) => ApprovalResolveResult::AlreadyResolved { previous_decision },
            None => publisher.resolve(&self.approval_broker, decision),
        };
        match outcome {
            ApprovalResolveResult::Resolved { view, decision } => {
                let receipt = ApprovalResolution {
                    approval_id: view.approval_id.clone(),
                    decision,
                    scope_id: Some(view.scope_id.clone()),
                    call_id: Some(view.call_id.clone()),
                    work_id: view.work_id.clone(),
                    chat_id: view.chat_id.clone(),
                };
                tokio::spawn(async move {
                    let _permit = permit;
                    publisher
                        .commit(*view, None, Some((decision, resolved_by)))
                        .await;
                    receipt
                })
                .await
                .map_err(|err| {
                    RuntimeError::Internal(format!("approval receipt task failed: {err}"))
                })
            }
            ApprovalResolveResult::AlreadyResolved { previous_decision } => {
                if queued.is_some() {
                    publisher.repair().await;
                }
                Err(RuntimeError::conflict(
                    "approval_already_resolved",
                    "approval",
                    approval_id,
                    format!("approval already resolved with decision '{previous_decision:?}'"),
                    json!({
                        "approval_id": approval_id,
                        "previous_decision": previous_decision,
                    }),
                ))
            }
            ApprovalResolveResult::NotFound => {
                // A stale row is never sufficient to grant an action. A
                // terminal SQLite row maps to 409 even after cache eviction.
                if let Some(view) = self.works_repo.pending_approval(approval_id).await? {
                    if self.approval_broker.recent_decision(approval_id)
                        == Some(ReviewDecision::Abort)
                    {
                        publisher.abort(view, None, "waiter_cancelled").await;
                    } else {
                        self.works_repo.expire_pending_approval(view).await?;
                    }
                }
                Err(RuntimeError::NotFound {
                    entity: "approval",
                    id: approval_id.to_owned(),
                })
            }
        }
    }

    // -----------------------------------------------------------------------
    // Desktop Lease & Global Emergency Stop
    // -----------------------------------------------------------------------

    pub fn desktop_lease_manager(&self) -> &Arc<DesktopLeaseManager> {
        self.capabilities.desktop_lease_manager()
    }

    pub fn desktop_lease_state(&self) -> DesktopLeaseState {
        self.capabilities.desktop_lease_manager().state()
    }

    pub async fn emergency_stop(self: &Arc<Self>, reason: String) -> DesktopLeaseState {
        let state = self
            .capabilities
            .desktop_lease_manager()
            .trigger_emergency_stop(reason);
        if let DesktopLeaseState::EmergencyStopped {
            previous_holder_work_id: Some(ref holder_work_id),
            ..
        } = state
        {
            let _ = self.cancel_work(holder_work_id).await;
        }
        state
    }

    pub fn reset_emergency_stop(&self, expected_stop_id: &str) -> Option<DesktopLeaseState> {
        self.capabilities
            .desktop_lease_manager()
            .reset_emergency_stop(expected_stop_id)
    }

    // -----------------------------------------------------------------------
    // Internal Work Runner & Lifecycle Helpers
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn spawn_work_task(
        self: &Arc<Self>,
        mut slot_guard: WorkSlotGuard,
        work: WorkRecord,
        effective_prompt: String,
        batch_id: Option<String>,
        mut engine_cfg: HeraclitusEngineConfig,
        path: WorkModelPath,
        models: WorkModels,
        prepared_resume: Option<PreparedWorkResume>,
        prior_worked_ms: u64,
    ) {
        let work_id = work.id.clone();
        let instance_id = slot_guard.instance_id;
        let cancel = self.lifecycle.child_token();
        let work_approvals = Arc::new(SessionApprovals::for_work(
            work.permission_tier.unwrap_or(engine_cfg.capability_policy.permission_tier),
        ));
        let permissions = Arc::new(permissions::LiveWork::new(
            work.project_id.clone(), Arc::clone(&work_approvals),
        ));
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (inject_tx, inject_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = watch::channel(false);
        slot_guard.done_tx = Some(done_tx);
        let scope = EventScope {
            project_id: work.project_id.clone(),
            chat_id: work.parent_chat_id.clone(),
            work_id: Some(work_id.clone()),
            worker_id: None,
        };
        let boost = prepared_resume.as_ref().map_or_else(
            || work.execution_tier == OrchestrationProfileKind::Boost && engine_cfg.workflow.is_none(),
            PreparedWorkResume::is_boost,
        );
        let single_agent = path == WorkModelPath::Standard;
        let swarm = work.execution_tier == OrchestrationProfileKind::Swarm;
        let track_steering = single_agent || boost || swarm;
        let progress = Arc::new(StdMutex::new(WorkProgress {
            inject_tx: Some(inject_tx),
            steering_scope: track_steering.then(|| scope.clone()),
            single_agent,
            boost,
            swarm: swarm.then(swarm::SwarmRoster::default),
            ..Default::default()
        }));
        let swarm_bridge = swarm.then(|| {
            let bridge = Arc::new(swarm::SwarmBridge {
                repo: self.works_repo.clone(),
                scope: scope.clone(),
                bus: Arc::clone(&self.event_bus),
                progress: Arc::clone(&progress),
            });
            engine_cfg.swarm_store = Some(bridge.clone());
            bridge
        });

        let phase_tracker = Arc::new(StdRwLock::new(work.phase.clone()));
        let usage_tracker = Arc::new(StdRwLock::new(work.usage));
        let context_stats_tracker = Arc::new(StdRwLock::new(None));

        {
            let mut active = self
                .active_works
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.insert(
                work_id.clone(),
                WorkSlotState::Running(ActiveWorkHandle {
                    instance_id,
                    permissions: Arc::clone(&permissions),
                    batch_id: batch_id.clone(),
                    cancel: cancel.clone(),
                    worker_control_tx: (!single_agent).then_some(ctrl_tx),
                    progress: Arc::clone(&progress),
                    phase: Arc::clone(&phase_tracker),
                    usage: Arc::clone(&usage_tracker),
                    context_stats: Arc::clone(&context_stats_tracker),
                    done_rx,
                }),
            );
        }

        // Register approval scope context so Desktop/CLI/Mobile approval views carry work_id + chat_id.
        self.approval_broker.set_scope_context(
            work_id.clone(),
            ApprovalContext {
                work_id: Some(work_id.clone()),
                chat_id: work.parent_chat_id.clone(),
                capability: None,
            },
        );

        let mgr = Arc::clone(self);
        if let Some(ref parent_chat_id) = work.parent_chat_id
            && work.callback_policy != WorkCallbackPolicy::SilentInbox
        {
            struct WorkMilestoneObserver {
                mgr: Arc<WorkManager>,
                work_id: String,
                project_id: Option<String>,
                parent_chat_id: String,
                parent_node_id: Option<String>,
                batch_id: Option<String>,
                callback_policy: WorkCallbackPolicy,
                title: String,
            }
            #[async_trait]
            impl openo1_tools::MilestoneObserver for WorkMilestoneObserver {
                async fn on_milestone(
                    &self,
                    phase: &str,
                    summary: &str,
                    status: &str,
                    evidence_refs: &[String],
                    blocker_source: Option<openo1_protocol::BlockerSource>,
                ) {
                    let is_blocked = status == "blocked";
                    if !is_blocked && self.callback_policy != WorkCallbackPolicy::ReportOnMilestone {
                        return;
                    }
                    let observer = self
                        .mgr
                        .completion_observer
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(obs) = observer else {
                        return;
                    };
                    let mut payload = json!({
                        "milestone": {
                            "phase": phase,
                            "summary": summary,
                            "status": status,
                            "evidence_refs": evidence_refs,
                        }
                    });
                    if let Some(src) = blocker_source {
                        payload["milestone"]["blocker_source"] = json!(src.as_str());
                        payload["blocker_source"] = json!(src.as_str());
                    }
                    let report = WorkReportEvent {
                        work_id: self.work_id.clone(),
                        project_id: self.project_id.clone(),
                        parent_chat_id: self.parent_chat_id.clone(),
                        parent_node_id: self.parent_node_id.clone(),
                        batch_id: self.batch_id.clone(),
                        callback_policy: self.callback_policy,
                        kind: if is_blocked {
                            WorkNotificationKind::Blocked
                        } else {
                            WorkNotificationKind::Milestone
                        },
                        status: WorkStatus::Running,
                        title: self.title.clone(),
                        summary: format!("[{status}] {phase} — {summary}"),
                        payload,
                    };
                    self.mgr
                        .lifecycle
                        .completion_callback(obs.on_work_report(report))
                        .await;
                }
            }
            engine_cfg.milestone_observer = Some(Arc::new(WorkMilestoneObserver {
                mgr: Arc::clone(&mgr),
                work_id: work_id.clone(),
                project_id: work.project_id.clone(),
                parent_chat_id: parent_chat_id.clone(),
                parent_node_id: work.parent_node_id.clone(),
                batch_id: batch_id.clone(),
                callback_policy: work.callback_policy,
                title: work.title.clone(),
            }));
        }
        tokio::spawn(async move {
            // Keep RAII `slot_guard` alive across the entire task so even panics/aborts release
            // `active_works` and signal `done_tx`.
            let slot_guard = slot_guard;

            let phase_cb = Arc::clone(&phase_tracker);
            let usage_cb = Arc::clone(&usage_tracker);
            let stats_cb = Arc::clone(&context_stats_tracker);
            let progress_cb = Arc::clone(&progress);
            let last_sync_ms = Arc::new(AtomicU64::new(0));
            let sync_repo = mgr.works_repo.clone();
            let sync_work_id = work_id.clone();
            let sync_handle = tokio::runtime::Handle::try_current().ok();
            let (ev_tx, bridge_handle) = mgr.event_bus.spawn_tracked_event_bridge(
                scope.clone(),
                Arc::clone(&mgr.approval_broker),
                Some(Box::new(move |ev_scope: &EventScope, msg: &EventMsg| match msg {
                    EventMsg::OrchestrationPhaseChanged { to_phase, .. } => {
                        if let Ok(mut p) = phase_cb.write() {
                            *p = to_phase.clone();
                        }
                        if let Some(ref handle) = sync_handle {
                            let repo = sync_repo.clone();
                            let wid = sync_work_id.clone();
                            let phase = Some(to_phase.clone());
                            let usage = usage_cb.read().ok().map(|u| *u);
                            last_sync_ms.store(now_epoch_ms(), Ordering::Relaxed);
                            handle.spawn(async move {
                                let _ = repo.update_work_progress(&wid, phase, usage).await;
                            });
                        }
                    }
                    EventMsg::TokenCount(u) => {
                        let next_usage = if let Ok(mut acc) = usage_cb.write() {
                            *acc += *u;
                            Some(*acc)
                        } else {
                            None
                        };
                        let now = now_epoch_ms();
                        let prev = last_sync_ms.load(Ordering::Relaxed);
                        if now.saturating_sub(prev) >= 5_000
                            && last_sync_ms
                                .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                                .is_ok()
                            && let Some(ref handle) = sync_handle
                        {
                            let repo = sync_repo.clone();
                            let wid = sync_work_id.clone();
                            let phase = phase_cb.read().ok().map(|p| p.clone());
                            handle.spawn(async move {
                                let _ = repo.update_work_progress(&wid, phase, next_usage).await;
                            });
                        }
                    }
                    EventMsg::WorkContextStats(stats) if ev_scope.worker_id.is_none() => {
                        if let Ok(mut slot) = stats_cb.write() {
                            *slot = Some(stats.clone());
                        }
                    }
                    EventMsg::BoostProgress { .. }
                    | EventMsg::VerificationRecorded { .. }
                    | EventMsg::WorkSteering { .. } if track_steering && !swarm => {
                        progress_cb
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .observe(msg);
                    }
                    _ => {}
                })),
                Some(slot_guard.permit.clone()),
            );

            let mut interactive_tools = mgr.questions.tools(scope.clone());
            interactive_tools.register(crate::chat_tools::ReadAttachmentTool::for_work(
                mgr.recovery_repo.clone(),
                mgr.library_repo.clone(),
                work_id.clone(),
            ));
            interactive_tools.register(crate::chat_tools::WriteAttachmentTool::for_work(
                mgr.recovery_repo.clone(),
                mgr.library_repo.clone(),
                work_id.clone(),
            ));
            let recovery_obs = mgr.recovery_repo.clone();
            let rt_handle = tokio::runtime::Handle::try_current().ok();
            let injection_tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>> =
                Arc::default();
            let injection_tasks_obs = Arc::clone(&injection_tasks);
            let engine = HeraclitusEngine::with_capabilities(
                engine_cfg,
                models.router,
                Arc::clone(&mgr.capabilities),
                work_approvals,
                Arc::clone(&mgr.approval_broker),
            ).with_injection_barrier(Arc::clone(&progress))
              .with_injection_observer(Arc::new(move |iid, state, ckpt_seq| {
                  let target_state = match state {
                      "delivered" => WorkInjectionState::Delivered,
                      "in_context" => WorkInjectionState::InContext,
                      _ => return,
                  };
                  let repo = recovery_obs.clone();
                  let swarm = swarm_bridge.clone();
                  let id = iid.to_owned();
                  if let Some(ref handle) = rt_handle {
                      let jh = handle.spawn(async move {
                          let result = if let Some(bridge) = swarm {
                              bridge.observe_injection(&repo, &id, target_state, ckpt_seq).await
                          } else {
                              repo.transition_injection_state(&id, target_state, ckpt_seq).await.map(drop)
                          };
                          if let Err(err) = result {
                              tracing::warn!(injection_id = %id, %err, "failed updating work injection state");
                          }
                      });
                      let mut tasks = injection_tasks_obs
                          .lock()
                          .unwrap_or_else(std::sync::PoisonError::into_inner);
                      tasks.retain(|t| !t.is_finished());
                      tasks.push(jh);
                  }
              }))
              .with_interactive_tools(interactive_tools);
            let engine = if single_agent && !boost && let Some(project_id) = &work.project_id {
                engine.with_project_memory_tool(Arc::new(project_memory::ProjectMemoryRecall {
                    repo: mgr.projects_repo.clone(),
                    project_id: project_id.clone(),
                }))
            } else {
                engine
            };

            let run_started = std::time::Instant::now();
            let outcome_res: Result<HeraclitusRunOutcome, String> = match prepared_resume {
                Some(prepared) => engine
                    .resume_prepared(
                        prepared,
                        ev_tx.clone(),
                        ctrl_rx,
                        Some(inject_rx),
                        cancel.clone(),
                    )
                    .await
                    .map_err(|e| e.to_string()),
                None => Ok(engine
                    .run_with_inject(
                        work_id.clone(),
                        effective_prompt,
                        work.execution_tier,
                        ev_tx.clone(),
                        ctrl_rx,
                        Some(inject_rx),
                        cancel.clone(),
                    )
                    .await),
            };
            let worked_ms = prior_worked_ms.saturating_add(
                u64::try_from(run_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );

            // Close admission first, including callers that already looked up
            // this instance. Count the final model receipt only after drain.
            *permissions.open.lock().await = false;
            progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner).inject_tx = None;
            drop(ev_tx);
            let _ = bridge_handle.await;
            let pending_obs = std::mem::take(
                &mut *injection_tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            for jh in pending_obs {
                let _ = jh.await;
            }
            let progress = std::mem::take(
                &mut *progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let undelivered = progress.queued.saturating_sub(progress.delivered);
            if undelivered > 0 {
                mgr.event_bus.publish(
                    scope,
                    EventMsg::WorkSteering {
                        run_id: work_id.clone(),
                        status: "undelivered".into(),
                        count: undelivered,
                    },
                ).await;
            }

            // Cleanup revertible capability effects (browser tabs, desktop leases) and approval scope (RAM + DB).
            mgr.capabilities.dispose_scope(&work_id).await;
            mgr.abort_scope_approvals(&work_id).await;
            mgr.approval_broker.clear_scope_context(&work_id);

            let (final_status, final_phase, summary_text, mut result_val, error_msg, final_usage) =
                match outcome_res {
                    Ok(outcome) => {
                        let receipt_ids = outcome.receipt_ids();
                        let diff_files = outcome.file_change_ledger.touched_paths();
                        let review = outcome.workspace_review_required;
                        let can_resume = outcome.final_checkpoint.is_some();
                        // Never advertise a speculative sequence or attach a newer ledger
                        // to an older on-disk checkpoint when the final save failed.
                        let checkpoint_warning = match outcome.final_checkpoint {
                            None => {
                                Some("未能保存最终检查点，Diff 和恢复进度可能落后于实际工作区。")
                            }
                            Some(meta) => match mgr
                                .sync_checkpoint(
                                    &work_id,
                                    meta,
                                    outcome.file_change_ledger,
                                    outcome.workspace_fingerprint,
                                    Some(outcome.usage),
                                    None,
                                )
                                .await
                            {
                                Ok(()) => None,
                                Err(err) => {
                                    tracing::warn!(%work_id, %err, "failed to sync final Work checkpoint to SQLite");
                                    Some("最终检查点已保存，但数据库中的检查点和文件记录可能过期。")
                                }
                            },
                        };
                        let status = if review {
                            if can_resume {
                                WorkStatus::Paused
                            } else {
                                WorkStatus::Failed
                            }
                        } else if outcome.completed {
                            WorkStatus::Completed
                        } else if can_resume && matches!(outcome.abort_reason,
                            Some(openo1_protocol::TurnAbortReason::GoalBlocked | openo1_protocol::TurnAbortReason::GoalStalled))
                        {
                            WorkStatus::Paused
                        } else if cancel.is_cancelled()
                            || outcome.abort_reason
                                == Some(openo1_protocol::TurnAbortReason::Interrupted)
                        {
                            WorkStatus::Cancelled
                        } else {
                            WorkStatus::Failed
                        };

                        let phase = if review {
                            "workspace_review_required".to_string()
                        } else if outcome.completed {
                            "completed".to_string()
                        } else if outcome.abort_reason == Some(openo1_protocol::TurnAbortReason::GoalBlocked) {
                            "goal_blocked".to_string()
                        } else if outcome.abort_reason == Some(openo1_protocol::TurnAbortReason::GoalStalled) {
                            "goal_stalled".to_string()
                        } else {
                            phase_tracker
                                .read()
                                .map(|p| p.clone())
                                .unwrap_or_else(|_| "aborted".to_string())
                        };

                        let mut remaining_gaps: Vec<String> = outcome
                            .shared_state
                            .as_ref()
                            .map(|s| {
                                if boost && let Some(gaps) = s.boost_gaps() {
                                    return gaps.to_vec();
                                }
                                s.reports
                                    .iter()
                                    .flat_map(|r| r.remaining_gaps.iter().cloned())
                                    .collect()
                            })
                            .unwrap_or_default();
                        let summary = outcome.final_message.unwrap_or_else(|| {
                            if review {
                                return "工作区已保留，未自动回滚。请人工审阅文件变更。".to_owned();
                            }
                            if status == WorkStatus::Failed && let Some(issue) = models.failure.get() {
                                return issue.clone();
                            }
                            if let Some(reason) = outcome.abort_reason {
                                return work_stop_message(reason).to_owned();
                            }
                            match status {
                                WorkStatus::Completed => "任务已完成。",
                                WorkStatus::Cancelled => "任务已取消。",
                                WorkStatus::Paused => "任务已暂停。",
                                _ => "任务未完成，请查看执行详情。",
                            }
                            .to_owned()
                        });
                        if outcome.fast_path && !outcome.completed && !review {
                            remaining_gaps.push(summary.clone());
                        }
                        let mut err_msg = if review {
                            remaining_gaps.push(summary.clone());
                            Some(summary.clone())
                        } else if status == WorkStatus::Failed {
                            models.failure.get().cloned()
                                .or_else(|| outcome.fast_path.then(|| summary.clone()))
                                .or_else(|| outcome.abort_reason.map(|r| work_stop_message(r).to_owned()))
                        } else {
                            None
                        };
                        if let Some(warning) = checkpoint_warning {
                            remaining_gaps.push(warning.to_owned());
                            err_msg = Some(match err_msg {
                                Some(message) => format!("{message} {warning}"),
                                None => warning.to_owned(),
                            });
                        }
                        let payload = json!({
                            "checkpoint_synced": checkpoint_warning.is_none(),
                            "workspace_review_required": review,
                            "completed": outcome.completed,
                            "fast_path": outcome.fast_path,
                            "tool_calls_count": outcome.tool_calls_count,
                            "abort_reason": outcome.abort_reason,
                            "receipt_ids": receipt_ids,
                            "touched_files": diff_files,
                            "remaining_gaps": remaining_gaps,
                            "worked_ms": worked_ms,
                        });
                        (
                            status,
                            phase,
                            summary,
                            Some(payload),
                            err_msg,
                            outcome.usage,
                        )
                    }
                    Err(err_str) => {
                        let usage = usage_tracker.read().map(|u| *u).unwrap_or_default();
                        (
                            WorkStatus::Failed,
                            "aborted".to_string(),
                            "无法恢复此任务，请核对工作区和原任务的执行记录。".to_owned(),
                            Some(json!({
                                "worked_ms": worked_ms,
                                "error": err_str,
                            })),
                            Some("无法恢复此任务，请核对工作区和原任务的执行记录。".to_owned()),
                            usage,
                        )
                    }
                };

            if track_steering {
                // A resume can fail after accepting a correction, before the
                // engine emits TurnStarted. Preserve that receipt as well.
                let result = result_val.get_or_insert_with(|| json!({ "error": error_msg }));
                progress.write_result(result);
            }

            let committed = mgr
                .persist_work_status(
                    &work_id,
                    UpdateWorkState {
                        status: Some(final_status),
                        phase: Some(final_phase.clone()),
                        usage: Some(final_usage),
                        summary: Some(Some(summary_text.clone())),
                        result: Some(result_val.clone()),
                        error_message: Some(error_msg.clone()),
                        ..Default::default()
                    },
                )
                .await;

            // Release `active_works` slot + signal `done_tx` via RAII guard BEFORE firing Decision C
            // callback so batch fan-in checks see this Work finished without leaking on panic.
            // The SQLite writer must still be available for the parent notification.
            let _completion = slot_guard.permit.clone();
            drop(slot_guard);

            let committed = match committed {
                Ok(record) => record,
                Err(err) => {
                    tracing::warn!(%work_id, %err, "failed to persist terminal Work status");
                    return;
                }
            };

            // Decision C: notify parent Chat via WorkCompletionObserver (Subagent -> Main Agent reporting).
            if let Some(parent_chat_id) = committed.parent_chat_id {
                let observer = mgr
                    .completion_observer
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(obs) = observer {
                    let notif_kind = match final_status {
                        WorkStatus::Completed => WorkNotificationKind::Completed,
                        WorkStatus::Cancelled => WorkNotificationKind::Cancelled,
                        WorkStatus::Failed => WorkNotificationKind::Failed,
                        _ => WorkNotificationKind::Blocked,
                    };
                    let report = WorkReportEvent {
                        work_id: work_id.clone(),
                        project_id: committed.project_id,
                        parent_chat_id,
                        parent_node_id: committed.parent_node_id,
                        batch_id,
                        callback_policy: work.callback_policy,
                        kind: notif_kind,
                        status: final_status,
                        title: work.title,
                        summary: summary_text,
                        payload: result_val.unwrap_or_else(|| json!({ "error": error_msg })),
                    };
                    mgr.lifecycle
                        .completion_callback(obs.on_work_report(report))
                        .await;
                }
            }
        });
    }

    /// Move the verified net ledger into a single SQLite writer job. No
    /// per-path awaits, file rereads or synthetic checkpoint numbers.
    async fn sync_checkpoint(
        &self,
        work_id: &str,
        meta: CheckpointMeta,
        ledger: WorkFileChangeLedger,
        workspace_fingerprint: Option<String>,
        usage: Option<TokenUsage>,
        rollback: Option<(Vec<String>, String)>,
    ) -> RuntimeResult<()> {
        let (checkpoint, changes) =
            Self::checkpoint_payload(work_id, meta, ledger, workspace_fingerprint, usage)?;
        self.works_repo
            .sync_work_checkpoint(work_id, checkpoint, changes, rollback)
            .await?;
        Ok(())
    }

    fn checkpoint_payload(
        work_id: &str,
        meta: CheckpointMeta,
        ledger: WorkFileChangeLedger,
        workspace_fingerprint: Option<String>,
        usage: Option<TokenUsage>,
    ) -> RuntimeResult<(WorkCheckpointUpdate, Vec<RecordWorkFileChange>)> {
        if meta.run_id != work_id || ledger.work_id != work_id {
            return Err(RuntimeError::Internal(
                "checkpoint belongs to another Work".into(),
            ));
        }
        let checkpoint = WorkCheckpointUpdate {
            checkpoint_seq: meta.seq,
            checkpoint_artifact_id: None,
            checkpoint_path: Some(meta.path.to_string_lossy().into_owned()),
            checkpoint_sha256: Some(meta.payload_sha256),
            workspace_fingerprint,
            phase: None,
            usage,
        };
        let mut changes = Vec::with_capacity(ledger.entries.len());
        for (path, entry) in ledger.entries {
            if path != entry.rel_path {
                return Err(RuntimeError::Internal(
                    "inconsistent Work file ledger key".into(),
                ));
            }
            changes.push(RecordWorkFileChange {
                work_id: work_id.to_owned(),
                step_seq: 0, // The repository allocates row numbers inside the transaction.
                rel_path: path,
                change_kind: match entry.kind {
                    openo1_heraclitus::FileChangeKind::Created => StorageFileChangeKind::Created,
                    openo1_heraclitus::FileChangeKind::Modified => StorageFileChangeKind::Modified,
                    openo1_heraclitus::FileChangeKind::Deleted => StorageFileChangeKind::Deleted,
                },
                before_artifact_id: entry.before_artifact_id,
                before_sha256: entry.before_sha256,
                after_artifact_id: entry.after_artifact_id,
                after_sha256: entry.after_sha256,
            });
        }
        Ok((checkpoint, changes))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_engine_config(
        &self,
        work_id: &str,
        workspace_root: PathBuf,
        capability_policy: CapabilityPolicy,
        profile_kind: OrchestrationProfileKind,
        budget_mode: BudgetMode,
        max_turns_override: Option<usize>,
        workflow: Option<Arc<WorkflowRuntime>>,
    ) -> HeraclitusEngineConfig {
        let mut cfg = HeraclitusEngineConfig::new(workspace_root.clone(), workspace_root);
        cfg.runtime_dir = Some(self.work_runtime_dir(work_id));
        cfg.approval_policy = capability_policy.to_approval_policy();
        cfg.sandbox_policy = capability_policy.to_sandbox_policy();
        cfg.capability_policy = capability_policy;
        cfg.budget = EffectiveBudget::with_mode(budget_mode);
        cfg.execution_tier = match profile_kind {
            OrchestrationProfileKind::Standard | OrchestrationProfileKind::Workflow => {
                WorkExecutionTier::Standard
            }
            OrchestrationProfileKind::Boost => WorkExecutionTier::Boost,
            OrchestrationProfileKind::Swarm => WorkExecutionTier::Swarm,
            OrchestrationProfileKind::Pro => WorkExecutionTier::Pro,
        };
        cfg.workflow = workflow;
        cfg.max_turns_override = max_turns_override;
        cfg.capability_registry = Some(Arc::clone(&self.capabilities));
        cfg.resource_coordinator = Some(Arc::clone(self.capabilities.coordinator()));
        cfg.daemon_loopback_port = self.current_loopback_port();
        cfg.binary_artifact_writer = Some(Arc::clone(&self.binary_artifact_writer));
        cfg.max_concurrent_agents = Some(self.concurrency_gate.limit());
        cfg.concurrency_gate = Some(Arc::clone(&self.concurrency_gate));
        cfg
    }

    /// Builds the strictly isolated Work prompt from `WorkDispatchSpec` + project-scoped
    /// `project_memories` ONLY (PRD §4.1: Work NEVER receives global personal memory).
    async fn compose_isolated_work_prompt(
        &self,
        req: &StartWorkRequest,
        project: Option<&Project>,
        mut boost: Option<&mut BoostInput>,
    ) -> RuntimeResult<String> {
        let mut sections = Vec::new();
        if boost.is_none() {
            sections.push(req.prompt.trim().to_string());
        }

        if let Some(ref spec) = req.dispatch_spec {
            let mut block = String::from("## Work Dispatch Specification\n");
            if !spec.objective.trim().is_empty() {
                block.push_str(&format!("- Objective: {}\n", spec.objective.trim()));
            }
            if !spec.context_brief.trim().is_empty() {
                block.push_str(&format!("- Context Brief: {}\n", spec.context_brief.trim()));
            }
            if !spec.constraints.is_empty() {
                block.push_str("- Constraints:\n");
                for c in &spec.constraints {
                    block.push_str(&format!("  - {c}\n"));
                }
            }
            if boost.is_none() && !spec.acceptance_criteria.is_empty() {
                block.push_str("- Acceptance Criteria:\n");
                for ac in &spec.acceptance_criteria {
                    block.push_str(&format!("  - {ac}\n"));
                }
            }
            if !spec.artifact_ids.is_empty() {
                block.push_str(&format!(
                    "- Attached Artifact IDs: {}\n",
                    spec.artifact_ids.join(", ")
                ));
            }
            if !spec.external_ref_ids.is_empty() {
                block.push_str(&format!(
                    "- Attached External Ref IDs: {}\n",
                    spec.external_ref_ids.join(", ")
                ));
            }
            if let Some(input) = boost.as_deref_mut() {
                input.dispatch = block;
            } else {
                sections.push(block.trim_end().to_string());
            }
        }

        if let Some(proj) = project {
            if req.execution_tier.unwrap_or_default() == OrchestrationProfileKind::Standard
                && req.workflow_json.is_none()
            {
                if let Some(context) = project_memory::initial_context(
                    &self.projects_repo, proj, req.prompt.trim()
                ).await? {
                    sections.push(context);
                }
                return Ok(sections.join("\n\n"));
            }
            let pmems = self
                .projects_repo
                .list_project_memories(&proj.id, false)
                .await?;
            if !pmems.is_empty() {
                let mut block =
                    format!("## Project Memory (Isolated to project '{}')\n", proj.name);
                for m in pmems.into_iter().take(24) {
                    block.push_str(&format!(
                        "- [{}] {}: {}\n",
                        m.category,
                        m.title,
                        openo1_protocol::take_bytes_at_char_boundary(&m.content, 400)
                    ));
                }
                if let Some(input) = boost.as_deref_mut() {
                    input.project_memory = block;
                } else {
                    sections.push(block.trim_end().to_string());
                }
            }
        }

        if boost.is_some() {
            return Ok(req.prompt.clone());
        }
        Ok(sections.join("\n\n"))
    }
}

#[cfg(test)]
mod rollback_request_tests {
    use super::*;

    #[test]
    fn force_requires_a_reviewed_checkpoint_and_distinct_targets_and_conflicts() {
        let conflict = openo1_heraclitus::RollbackConflict {
            rel_path: "a".into(),
            before_sha256: None,
            expected_after_sha256: Some("after".into()),
            actual_current_sha256: Some("current".into()),
        };
        let reviewed = RollbackWorkRequest {
            reviewed_checkpoint: None,
            expected_checkpoint_seq: Some(8),
            paths: Some(vec!["a".into(), "b".into()]),
            expected_conflicts: Some(vec![conflict.clone()]),
            force: true,
        };
        reviewed.validate().unwrap();
        RollbackWorkRequest::default().validate().unwrap();
        for case in 0..10 {
            let mut bad = reviewed.clone();
            match case {
                0 => bad.expected_checkpoint_seq = None,
                1 => bad.paths = None,
                2 => bad.paths = Some(vec![]),
                3 => bad.paths = Some(vec![" ".into()]),
                4 => bad.paths = Some(vec!["a".into(), "a".into()]),
                5 => bad.expected_conflicts = None,
                6 => bad.expected_conflicts = Some(vec![]),
                7 => bad
                    .expected_conflicts
                    .as_mut()
                    .unwrap()
                    .push(conflict.clone()),
                8 => bad.expected_conflicts.as_mut().unwrap()[0].rel_path.clear(),
                _ => bad.force = false,
            }
            let err = bad.validate().expect_err("invalid rollback accepted");
            assert_eq!(
                (err.http_status(), err.error_code()),
                (400, "invalid_argument")
            );
        }
    }
}
