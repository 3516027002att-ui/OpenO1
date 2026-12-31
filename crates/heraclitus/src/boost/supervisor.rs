use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Duration;

use async_trait::async_trait;
use openo1_core::ApprovalBroker;
use openo1_core::ContextManager;
use openo1_core::ModelError;
use openo1_core::ModelRequest;
use openo1_core::ModelResponse;
use openo1_core::TurnHook;
use openo1_core::TurnOutcome;
use openo1_core::TurnParams;
use openo1_core::run_turn_with_hooks;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::BudgetMode;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::Event;
use openo1_protocol::EventMsg;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::UserInputItem;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::CapabilityBundleConfig;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ExecutionTier as CapabilityExecutionTier;
use openo1_tools::RawOutputRecorder;
use openo1_tools::ResourceCoordinator;
use openo1_tools::SessionApprovals;
use openo1_tools::ToolCall;
use openo1_tools::ToolCallRuntime;
use openo1_tools::ToolContext;
use openo1_tools::ToolResult;
use openo1_tools::ToolRouter;
use openo1_tools::VerificationShellPolicy;
use openo1_tools::WorkspaceLockManager;
use openo1_tools::sha256_hex;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::boost::host_tools::HostControlSignal;
use crate::boost::host_tools::HostToolContext;
use crate::boost::host_tools::build_worker_registry_from_capabilities;
use crate::boost::model_router::ModelRouter;
use crate::boost::prompt_assembler::PromptAssembler;
use crate::boost::workspace_lease::LedgerPatchObserver;
pub use crate::boost::workspace_lease::ObservedFileChange;
use crate::store::ArtifactStore;
use crate::types::BlockerRecord;
use crate::types::CapabilityGapRecord;
use crate::types::EvidenceItem;
use crate::types::ExecutionReceipt;
use crate::types::ImmutableGoal;
use crate::types::NegativeMemoryEntry;
use crate::types::OrchestrationPhase;
use crate::types::ProblemMap;
use crate::types::VerificationVerdict;
use crate::types::WorkPacket;
use crate::types::WorkerArchetype;
use crate::types::WorkerReport;
use crate::types::now_epoch_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Created,
    Running,
    WaitingTool,
    WaitingParent,
    Blocked,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::WaitingTool => "waiting_tool",
            Self::WaitingParent => "waiting_parent",
            Self::Blocked => "blocked",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerModelFailure {
    ContextFull,
    QuotaOrRateLimit,
    AccessDenied,
    Unsupported,
    RequestFailed,
}

impl WorkerModelFailure {
    fn classify(error: &ModelError) -> Self {
        match error {
            ModelError::Api {
                status: 400 | 413 | 422,
                message,
            } => {
                let lower = message.to_ascii_lowercase();
                if [
                    "context_length_exceeded",
                    "maximum context length",
                    "context window exceeded",
                    "input is too long",
                    "上下文长度超限",
                    "超过最大上下文长度",
                ]
                .iter()
                .any(|marker| lower.contains(marker))
                {
                    Self::ContextFull
                } else {
                    Self::Unsupported
                }
            }
            ModelError::Api {
                status: 402 | 429, ..
            } => Self::QuotaOrRateLimit,
            ModelError::Api {
                status: 401 | 403, ..
            } => Self::AccessDenied,
            ModelError::Api { status: 404, .. } | ModelError::Configuration(_) => Self::Unsupported,
            _ => Self::RequestFailed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSnapshot {
    pub worker_id: String,
    pub parent_id: String,
    pub run_id: String,
    pub route_id: String,
    pub node_id: String,
    pub archetype: WorkerArchetype,
    pub status: WorkerStatus,
    pub current_phase: String,
    pub last_activity_ms: u64,
    pub last_progress_ms: u64,
    pub progress_summary: String,
    pub usage: TokenUsage,
    pub tool_calls_count: usize,
    pub steering_messages_applied: usize,
    #[serde(default)]
    pub work_steering_delivered: usize,
    #[serde(skip)]
    pub(crate) model_failure: Option<WorkerModelFailure>,
    #[serde(skip)]
    pending_user_inputs: usize,
}

#[derive(Debug, Clone)]
pub enum SupervisorEvent {
    WorkerStarted {
        worker_id: String,
        archetype: WorkerArchetype,
        route_id: String,
        sampling: Option<openo1_protocol::reasoning::SamplingSnapshot>,
    },
    ReceiptRecorded {
        worker_id: String,
        receipt: ExecutionReceipt,
    },
    Progress {
        worker_id: String,
        phase: String,
        summary: String,
        percent_bps: u16,
    },
    BlockerEscalated {
        worker_id: String,
        blocker: BlockerRecord,
    },
    CapabilityGap {
        worker_id: String,
        gap: CapabilityGapRecord,
    },
    ProblemMapSubmitted {
        worker_id: String,
        problem_map: ProblemMap,
    },
    WorkerReportSubmitted {
        worker_id: String,
        report: WorkerReport,
        evidence: Vec<EvidenceItem>,
    },
    VerificationVerdictSubmitted {
        worker_id: String,
        verdict: VerificationVerdict,
        evidence: Vec<EvidenceItem>,
    },
    WorkerCompleted {
        worker_id: String,
        route_id: String,
        archetype: WorkerArchetype,
        outcome: TurnOutcome,
    },
    WorkerCancelled {
        worker_id: String,
    },
    WatchdogTimeout {
        worker_id: String,
        idle_ms: u64,
    },
    FileChangesObserved {
        worker_id: String,
        changes: Vec<ObservedFileChange>,
    },
}

pub(super) const WORKER_HISTORY_TOKENS: usize = 100_000;

/// Ordinary Boost only. All stages keep draft messages private, but only
/// the executing specialist owns history, steering and automatic sampling.
#[derive(Clone, Copy)]
pub enum BoostDispatch {
    Specialist {
        round: usize,
        pending_steering: usize,
        legacy_prompt: bool,
    },
    Review {
        round: usize,
    },
}

impl BoostDispatch {
    fn round(self) -> usize {
        match self {
            Self::Specialist { round, .. } | Self::Review { round } => round,
        }
    }
}

pub struct WorkerDispatchSpec {
    pub worker_id: Option<String>,
    pub packet: WorkPacket,
    pub effective_workdir: PathBuf,
    pub workspace_root: PathBuf,
    pub phase: OrchestrationPhase,
    pub goal: ImmutableGoal,
    pub negative_memory: Vec<NegativeMemoryEntry>,
    pub approval_policy: ApprovalPolicy,
    pub sandbox_policy: SandboxPolicy,
    pub allow_host_read: bool,
    pub capability_policy: CapabilityPolicy,
    pub truncation_policy: TruncationPolicy,
    pub verification_shell_policy: Option<Arc<VerificationShellPolicy>>,
    pub raw_output_recorder: Option<Arc<dyn RawOutputRecorder>>,
    pub binary_artifact_writer: Option<Arc<dyn BinaryArtifactWriter>>,
    pub daemon_loopback_port: Option<u16>,
    pub initial_history: Option<ContextManager>,
    pub boost: Option<BoostDispatch>,
    pub artifact_store: Option<Arc<ArtifactStore>>,
    pub track_file_changes: bool,
    pub budget_mode: BudgetMode,
}

// Public worker names are local to a run and may come from model output.
// Only host-generated scope IDs may reach the shared broker and capabilities.
const WORKER_SCOPE_PREFIX: &str = "boost-worker:";

struct ManagedWorker {
    member: Option<std::sync::Weak<crate::swarm::Member>>,
    scope_id: Arc<str>,
    snapshot: Arc<StdMutex<WorkerSnapshot>>,
    cancel: CancellationToken,
    pause_tx: watch::Sender<bool>,
    steer_tx: mpsc::UnboundedSender<(String, bool)>,
    specialist_history: Option<Arc<Mutex<ContextManager>>>,
    specialist_plan: Option<Arc<Mutex<Option<openo1_protocol::UpdatePlanArgs>>>>,
    join_handle: Option<JoinHandle<()>>,
    drained: CancellationToken,
    watchdog_notified: AtomicBool,
}

/// Only event producers own this guard. The supervisor keeps the completion
/// notification, never a strong reference or a host signal sender. Dropping
/// the last producer works even when Tokio shuts down before the first poll.
struct WorkerCompletion {
    scope_id: Arc<str>,
    snapshot: Arc<StdMutex<WorkerSnapshot>>,
    phase: String,
    boost_round: Option<usize>,
    swarm: bool,
    broker: Arc<ApprovalBroker>,
    client_tx: mpsc::UnboundedSender<Event>,
    event_tx: mpsc::UnboundedSender<SupervisorEvent>,
    drained: CancellationToken,
    outcome: OnceLock<(WorkerStatus, TurnOutcome)>,
}

impl Drop for WorkerCompletion {
    fn drop(&mut self) {
        let (worker_id, run_id, route_id, archetype, status, outcome) = {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A panic, abort, or failed signal forwarder has no trustworthy
            // return value. Charge exactly the work already recorded by hooks.
            let (status, outcome) = self.outcome.take().unwrap_or((
                WorkerStatus::Failed,
                TurnOutcome {
                    completed: false,
                    last_agent_message: None,
                    reasoning_text: None,
                    usage: snap.usage,
                    tool_calls_count: snap.tool_calls_count,
                    abort_reason: Some(openo1_protocol::TurnAbortReason::Error),
                },
            ));
            snap.status = status;
            snap.last_activity_ms = now_epoch_ms();
            (
                snap.worker_id.clone(),
                snap.run_id.clone(),
                snap.route_id.clone(),
                snap.archetype,
                status,
                outcome,
            )
        };
        self.broker.abort_scope(&self.scope_id);
        self.broker.clear_scope_context(&self.scope_id);
        let _ = self.client_tx.send(Event {
            id: run_id.clone(),
            msg: EventMsg::WorkerLifecycle {
                run_id,
                worker_id: worker_id.clone(),
                archetype: archetype.as_str().to_string(),
                status: status.as_str().to_string(),
                phase: std::mem::take(&mut self.phase),
                summary: match self.boost_round {
                    Some(round) => Some(format!("{} · 第 {round} 轮", archetype.as_str())),
                    None if self.swarm => None,
                    None => outcome.last_agent_message.clone(),
                },
            },
        });
        let event = if status == WorkerStatus::Cancelled {
            SupervisorEvent::WorkerCancelled { worker_id }
        } else {
            SupervisorEvent::WorkerCompleted {
                worker_id,
                route_id,
                archetype,
                outcome,
            }
        };
        let _ = self.event_tx.send(event);
        self.drained.cancel();
    }
}

/// One host-dispatched final answer, separate from worker state, debug
/// output, checkpoints and the model context. A replacement candidate
/// gets its own buffer even when the supervisor reuses the worker name.
#[derive(Clone, Default)]
pub(super) struct FinalDisplay(Arc<StdMutex<String>>);

impl FinalDisplay {
    fn next_response(&self) -> openo1_core::DeltaCallback {
        // A pre-tool reply is not the final answer.
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let buffer = Arc::clone(&self.0);
        Arc::new(move |delta| {
            let mut text = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let limit = openo1_protocol::event::REASONING_DISPLAY_BYTES;
            if text.len() <= limit {
                let end = delta.ceil_char_boundary((limit + 1 - text.len()).min(delta.len()));
                text.push_str(&delta[..end]);
            }
        })
    }

    pub(super) fn take(self) -> Option<String> {
        let mut buffer = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (!buffer.trim().is_empty()).then(|| std::mem::take(&mut *buffer))
    }
}

pub struct ReceiptTurnHook {
    member: Option<Arc<crate::swarm::Member>>,
    work_intent: Option<openo1_protocol::WorkIntent>,
    final_display: Option<FinalDisplay>,
    run_id: String,
    worker_id: String,
    archetype: WorkerArchetype,
    phase: String,
    snapshot: Arc<StdMutex<WorkerSnapshot>>,
    completion: Arc<WorkerCompletion>,
    client_event_tx: mpsc::UnboundedSender<Event>,
    pause_rx: Mutex<watch::Receiver<bool>>,
    steer_rx: Mutex<mpsc::UnboundedReceiver<(String, bool)>>,
    pending_steering: AtomicUsize,
    specialist_history: Option<Arc<Mutex<ContextManager>>>,
    cancel: CancellationToken,
    terminal_submitted: Arc<AtomicBool>,
    limits: Option<crate::BudgetSlice>,
    budget_mode: BudgetMode,
    capability_policy: CapabilityPolicy,
    allow_host_read: bool,
    work_project: bool,
    daemon_loopback_port: Option<u16>,
    binary_artifact_writer: Option<Arc<dyn BinaryArtifactWriter>>,
    track_primary_workspace: Option<PathBuf>,
    artifact_store: Option<Arc<ArtifactStore>>,
    valid_receipt_ids: Arc<std::sync::RwLock<std::collections::HashSet<String>>>,
    milestone_observer: Option<Arc<dyn openo1_tools::MilestoneObserver>>,
    skill_registry: Option<openo1_tools::SkillRegistry>,
}

#[async_trait]
impl TurnHook for ReceiptTurnHook {
    fn work_intent(&self) -> Option<openo1_protocol::WorkIntent> {
        self.work_intent
    }

    fn deferred_reasoning(&self) -> Option<openo1_core::DeltaCallback> {
        self.final_display.as_ref().map(FinalDisplay::next_response)
    }

    fn configure_tool_context(&self, ctx: &mut ToolContext) {
        ctx.work_id = Some(self.run_id.clone());
        let snapshot = Arc::clone(&self.snapshot);
        ctx.user_wait_observer = Some(Arc::new(move |started| {
            // Use the watchdog's lock for both the counter and the clock.
            // A poll cannot see zero pending inputs with a stale timestamp.
            let mut snap = snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if started {
                snap.pending_user_inputs += 1;
            } else {
                snap.pending_user_inputs -= 1;
                if snap.pending_user_inputs == 0 {
                    let now = now_epoch_ms();
                    snap.last_activity_ms = now;
                    snap.last_progress_ms = now;
                }
            }
        }));
        if let (Some(root), Some(artifacts)) = (&self.track_primary_workspace, &self.artifact_store)
        {
            // A running spawn_blocking patch can outlive an aborted turn.
            // Keep the terminal event behind its final ledger publication.
            let completion = Arc::clone(&self.completion);
            let worker_id = self.worker_id.clone();
            ctx.patch_observer = Some(Arc::new(LedgerPatchObserver {
                workspace_root: std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()),
                artifacts: Arc::clone(artifacts),
                publish: move |change| {
                    let _ = completion
                        .event_tx
                        .send(SupervisorEvent::FileChangesObserved {
                            worker_id: worker_id.clone(),
                            changes: vec![change],
                        });
                },
            }));
        }
        ctx.capability_policy = self.capability_policy.clone();
        ctx.allow_host_read = self.allow_host_read;
        ctx.work_project = self.work_project;
        ctx.daemon_loopback_port = self.daemon_loopback_port;
        ctx.valid_receipt_ids = Some(Arc::clone(&self.valid_receipt_ids));
        ctx.milestone_observer = self.milestone_observer.clone();
        ctx.skill_registry = self.skill_registry.clone();
        if let Some(ref writer) = self.binary_artifact_writer {
            ctx.binary_artifact_writer = Some(Arc::clone(writer));
        } else if let Some(ref store) = self.artifact_store {
            ctx.binary_artifact_writer = Some(Arc::clone(store) as Arc<dyn BinaryArtifactWriter>);
        }
    }

    async fn before_model_step(&self, step: usize, req: &mut ModelRequest) {
        if let Some(limits) = &self.limits
            && !matches!(self.budget_mode, BudgetMode::Unlimited)
        {
            let usage = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .usage;
            let used = match self.budget_mode {
                BudgetMode::OutputTokens(_) => usage.output_tokens,
                BudgetMode::TotalTokens(_) | BudgetMode::Unlimited => {
                    if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage.input_tokens.saturating_add(usage.output_tokens)
                    }
                }
            };
            let remaining = limits.max_tokens.saturating_sub(used);
            if remaining > 0 {
                let rem_u32 = u32::try_from(remaining).unwrap_or(u32::MAX);
                req.max_output_tokens =
                    Some(req.max_output_tokens.unwrap_or(rem_u32).min(rem_u32).max(1));
            } else {
                // Defensive floor: never emit `max_output_tokens = Some(0)` (rejected with HTTP 400).
                req.max_output_tokens = Some(1);
            }
        }
        // Respect pause/resume dynamically between steps
        let mut was_paused = false;
        {
            let mut pause_rx = self.pause_rx.lock().await;
            if let Some(member) = &self.member {
                was_paused = member.suspended.load(Ordering::Acquire) || *pause_rx.borrow();
                let inbox = match member.before(&mut pause_rx, &self.cancel, step == 0).await {
                    Ok(items) => items,
                    Err(error) => {
                        if !self.cancel.is_cancelled() {
                            member.fail(error);
                        }
                        return;
                    }
                };
                if !inbox.is_empty() && let Some(history) = &self.specialist_history {
                    let mut history = history.lock().await;
                    for item in &inbox {
                        history.record_item(item.clone());
                    }
                }
                req.input.extend(inbox);
            }
            while self.member.is_none() && *pause_rx.borrow() {
                if !was_paused {
                    was_paused = true;
                    {
                        let mut snap = self
                            .snapshot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        snap.status = WorkerStatus::Paused;
                        snap.last_activity_ms = now_epoch_ms();
                    }
                    let _ = self.client_event_tx.send(Event {
                        id: self.run_id.clone(),
                        msg: EventMsg::WorkerLifecycle {
                            run_id: self.run_id.clone(),
                            worker_id: self.worker_id.clone(),
                            archetype: self.archetype.as_str().to_string(),
                            status: WorkerStatus::Paused.as_str().to_string(),
                            phase: self.phase.clone(),
                            summary: Some("已暂停".to_string()),
                        },
                    });
                }
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return,
                    res = pause_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                    }
                }
            }
        }

        // Inject any parent steering messages as developer context
        let mut applied = 0usize;
        {
            let mut steer_rx = self.steer_rx.lock().await;
            while let Ok((guidance, work)) = steer_rx.try_recv() {
                let item = ResponseItem::message(
                    if work { Role::User } else { Role::Developer },
                    format!("[Supervisor Steering]\n{guidance}"),
                );
                if let Some(history) = &self.specialist_history {
                    history.lock().await.record_item(item.clone());
                }
                req.input.push(item);
                if work {
                    self.pending_steering.fetch_add(1, Ordering::Relaxed);
                }
                applied += 1;
            }
        }

        let now = now_epoch_ms();
        {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.status = WorkerStatus::Running;
            snap.last_activity_ms = now;
            if was_paused {
                // Reset progress clock on resume so pause duration never triggers a false watchdog timeout.
                snap.last_progress_ms = now;
            }
            snap.steering_messages_applied += applied;
        }
        if was_paused && self.member.is_none() {
            let _ = self.client_event_tx.send(Event {
                id: self.run_id.clone(),
                msg: EventMsg::WorkerLifecycle {
                    run_id: self.run_id.clone(),
                    worker_id: self.worker_id.clone(),
                    archetype: self.archetype.as_str().to_string(),
                    status: WorkerStatus::Running.as_str().to_string(),
                    phase: self.phase.clone(),
                    summary: Some("已继续".to_string()),
                },
            });
        }
    }

    fn on_model_error(&self, error: &ModelError) {
        let kind = WorkerModelFailure::classify(error);
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .model_failure = Some(kind);
    }

    async fn on_model_response(&self, _step: usize, resp: &ModelResponse) {
        if let Some(member) = &self.member {
            member.responded().await;
        }
        // A queued message is acknowledged only after its request got a response.
        let delivered = self.pending_steering.swap(0, Ordering::Relaxed);
        if delivered > 0 {
            let _ = self.client_event_tx.send(Event {
                id: self.run_id.clone(),
                msg: EventMsg::WorkSteering {
                    run_id: self.run_id.clone(),
                    status: "delivered".into(),
                    count: delivered as u64,
                },
            });
        }
        let mut snap = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snap.work_steering_delivered += delivered;
        snap.usage += resp.usage;
        snap.last_activity_ms = now_epoch_ms();
    }

    async fn on_tool_result(
        &self,
        _step: usize,
        call: &ToolCall,
        result: &ToolResult,
    ) -> Option<String> {
        let receipt_id = format!("rcpt_{}", Uuid::new_v4().simple());
        let now = now_epoch_ms();

        let receipt = ExecutionReceipt {
            receipt_id: receipt_id.clone(),
            run_id: self.run_id.clone(),
            worker_id: self.worker_id.clone(),
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            success: result.success,
            exit_code: result
                .metadata
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            command: result
                .metadata
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(String::from),
            workdir: result
                .metadata
                .get("workdir")
                .and_then(serde_json::Value::as_str)
                .map(String::from),
            workspace_fingerprint_after: result
                .metadata
                .get("workspace_fingerprint_after")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            workspace_remained_clean: result
                .metadata
                .get("workspace_remained_clean")
                .and_then(serde_json::Value::as_bool),
            raw_output_artifact_id: result
                .metadata
                .get("raw_artifact_ref")
                .and_then(serde_json::Value::as_str)
                .map(String::from),
            output_sha256: sha256_hex(result.content.as_bytes()),
            recorded_at_ms: now,
        };

        {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.tool_calls_count += 1;
            snap.last_activity_ms = now;
            snap.last_progress_ms = now;
        }

        if let Ok(mut set) = self.valid_receipt_ids.write() {
            set.insert(receipt_id.clone());
            set.insert(call.call_id.clone());
            if let Some(ref art_ref) = receipt.raw_output_artifact_id {
                set.insert(art_ref.clone());
            }
        }

        let _ = self
            .completion
            .event_tx
            .send(SupervisorEvent::ReceiptRecorded {
                worker_id: self.worker_id.clone(),
                receipt,
            });

        Some(format!("[runtime_receipt_id: {receipt_id}]"))
    }

    fn permits_batch(&self, usage: TokenUsage, calls: usize) -> bool {
        if matches!(self.budget_mode, BudgetMode::Unlimited) {
            return true;
        }
        self.limits.as_ref().is_none_or(|l| {
            let metered = match self.budget_mode {
                BudgetMode::OutputTokens(_) => usage.output_tokens,
                BudgetMode::TotalTokens(_) | BudgetMode::Unlimited => {
                    if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage.input_tokens.saturating_add(usage.output_tokens)
                    }
                }
            };
            metered < l.max_tokens && calls <= l.max_tool_calls
        })
    }

    async fn should_stop_after_step(&self, _step: usize) -> bool {
        self.terminal_submitted.load(Ordering::SeqCst)
    }
}

pub struct SubagentSupervisor {
    pub(super) swarm: Option<Arc<crate::swarm::Runtime>>,
    pub(super) interactive_tools: openo1_tools::ToolRegistry,
    pub(super) workflow_tool: Option<Arc<dyn openo1_tools::ToolHandler>>,
    pub(super) wf_usage_acc: Arc<std::sync::Mutex<(openo1_protocol::TokenUsage, usize)>>,
    pub(super) work_intent: Option<openo1_protocol::WorkIntent>,
    pub(super) valid_receipt_ids: Arc<std::sync::RwLock<std::collections::HashSet<String>>>,
    pub(super) milestone_observer: Option<Arc<dyn openo1_tools::MilestoneObserver>>,
    pub(super) skill_registry: Option<openo1_tools::SkillRegistry>,
    project_instructions: Option<Arc<str>>,
    pub(super) independent_scratch: bool,
    run_id: String,
    model_router: Arc<ModelRouter>,
    prompt_assembler: PromptAssembler,
    coordinator: Arc<ResourceCoordinator>,
    capabilities: Arc<CapabilityRegistry>,
    approvals: Arc<SessionApprovals>,
    approval_broker: Arc<ApprovalBroker>,
    client_event_tx: mpsc::UnboundedSender<Event>,
    root_cancel: CancellationToken,
    event_tx: mpsc::UnboundedSender<SupervisorEvent>,
    event_rx: mpsc::UnboundedReceiver<SupervisorEvent>,
    workers: BTreeMap<String, ManagedWorker>,
    worker_by_scope: BTreeMap<Arc<str>, String>,
    in_flight_workers: std::collections::BTreeSet<String>,
    watchdog_timeout: Duration,
    workflow_clock: Option<(std::time::Instant, Duration)>,
}

impl SubagentSupervisor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: impl Into<String>,
        model_router: Arc<ModelRouter>,
        lock_manager: Arc<WorkspaceLockManager>,
        approvals: Arc<SessionApprovals>,
        approval_broker: Arc<ApprovalBroker>,
        client_event_tx: mpsc::UnboundedSender<Event>,
        root_cancel: CancellationToken,
    ) -> Self {
        let coordinator = Arc::clone(lock_manager.coordinator());
        let capabilities = Arc::new(CapabilityRegistry::build_default(CapabilityBundleConfig {
            resource_coordinator: Some(Arc::clone(&coordinator)),
            ..Default::default()
        }));
        Self::with_capabilities(
            run_id,
            model_router,
            capabilities,
            approvals,
            approval_broker,
            client_event_tx,
            root_cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_capabilities(
        run_id: impl Into<String>,
        model_router: Arc<ModelRouter>,
        capabilities: Arc<CapabilityRegistry>,
        approvals: Arc<SessionApprovals>,
        approval_broker: Arc<ApprovalBroker>,
        client_event_tx: mpsc::UnboundedSender<Event>,
        root_cancel: CancellationToken,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let coordinator = Arc::clone(capabilities.coordinator());
        Self {
            run_id: run_id.into(),
            model_router,
            prompt_assembler: PromptAssembler::new(),
            project_instructions: None,
            work_intent: None,
            interactive_tools: Default::default(),
            swarm: None,
            workflow_tool: None,
            wf_usage_acc: Arc::new(std::sync::Mutex::new((openo1_protocol::TokenUsage::default(), 0))),
            valid_receipt_ids: Arc::new(std::sync::RwLock::new(std::collections::HashSet::new())),
            milestone_observer: None,
            skill_registry: None,
            independent_scratch: false,
            coordinator,
            capabilities,
            approvals,
            approval_broker,
            client_event_tx,
            root_cancel,
            event_tx,
            event_rx,
            workers: BTreeMap::new(),
            worker_by_scope: BTreeMap::new(),
            in_flight_workers: std::collections::BTreeSet::new(),
            watchdog_timeout: Duration::from_secs(60),
            workflow_clock: None,
        }
    }

    pub(crate) fn bind_work_project(&mut self, instructions: Arc<str>) {
        self.project_instructions = Some(instructions);
    }

    pub(super) fn work_permissions(&self) -> &SessionApprovals {
        &self.approvals
    }

    pub(crate) fn set_workflow_clock(&mut self, started: std::time::Instant, limit_ms: u64) {
        self.workflow_clock = Some((started, Duration::from_millis(limit_ms)));
    }

    pub fn with_watchdog_timeout(mut self, timeout: Duration) -> Self {
        self.watchdog_timeout = timeout;
        self
    }

    pub fn dispatch_batch(&mut self, specs: Vec<WorkerDispatchSpec>) -> Vec<String> {
        let mut ids = Vec::with_capacity(specs.len());
        for spec in specs {
            ids.push(self.dispatch_one(spec));
        }
        ids
    }

    pub fn dispatch_one(&mut self, spec: WorkerDispatchSpec) -> String {
        self.dispatch_scoped(spec, None, false)
    }

    pub(crate) fn dispatch_scoped(
        &mut self,
        spec: WorkerDispatchSpec,
        preference: Option<&str>,
        nested: bool,
    ) -> String {
        self.dispatch_inner(spec, preference, nested, None, None)
    }

    pub(super) fn dispatch_specialist(
        &mut self,
        spec: WorkerDispatchSpec,
        plan: Option<openo1_protocol::UpdatePlanArgs>,
    ) -> String {
        self.dispatch_inner(spec, None, false, None, plan)
    }

    /// A workflow may also contain a synthesizer. Only the host's final
    /// delivery call is allowed to retain a provider-visible summary.
    pub(super) fn dispatch_final(&mut self, spec: WorkerDispatchSpec) -> (String, FinalDisplay) {
        debug_assert_eq!(spec.packet.archetype, WorkerArchetype::Synthesizer);
        debug_assert_eq!(spec.phase, OrchestrationPhase::Synthesis);
        let display = FinalDisplay::default();
        let id = self.dispatch_inner(spec, None, false, Some(display.clone()), None);
        (id, display)
    }

    fn dispatch_inner(
        &mut self,
        mut spec: WorkerDispatchSpec,
        preference: Option<&str>,
        nested: bool,
        final_display: Option<FinalDisplay>,
        saved_plan: Option<openo1_protocol::UpdatePlanArgs>,
    ) -> String {
        let worker_id = spec.worker_id.unwrap_or_else(|| {
            format!(
                "w_{}_{}",
                spec.packet.archetype.as_str(),
                &Uuid::new_v4().simple().to_string()[..8]
            )
        });
        let now = now_epoch_ms();
        let boost_round = spec.boost.map(BoostDispatch::round);
        let specialist = matches!(spec.boost, Some(BoostDispatch::Specialist { .. }));
        let (sampling_round, pending_steering) = match spec.boost {
            Some(BoostDispatch::Specialist {
                round,
                pending_steering,
                legacy_prompt,
            }) => (
                (!legacy_prompt || round > 1).then_some(round),
                pending_steering,
            ),
            _ => (None, 0),
        };
        // Packets may include project memory, steering or unverified findings.
        let public_objective = if self.swarm.is_some() {
            match spec.packet.archetype {
                WorkerArchetype::Planner => "制定分工",
                WorkerArchetype::Investigator => "查找并核对资料",
                WorkerArchetype::Implementer => "落实任务要求",
                WorkerArchetype::Verifier | WorkerArchetype::AdversarialCritic => "独立核验结果",
                WorkerArchetype::MathProver => "检查推导",
                WorkerArchetype::Synthesizer => "汇总交付内容",
            }
            .to_owned()
        } else if let Some(round) = boost_round {
            format!("{} · 第 {round} 轮", spec.packet.archetype.as_str())
        } else {
            spec.packet.objective.clone()
        };
        let snapshot = Arc::new(StdMutex::new(WorkerSnapshot {
            worker_id: worker_id.clone(),
            parent_id: self.run_id.clone(),
            run_id: self.run_id.clone(),
            route_id: spec.packet.route_id.clone(),
            node_id: spec.packet.node_id.clone(),
            archetype: spec.packet.archetype,
            status: WorkerStatus::Created,
            current_phase: spec.phase.as_str().to_string(),
            last_activity_ms: now,
            last_progress_ms: now,
            progress_summary: public_objective.clone(),
            usage: TokenUsage::default(),
            tool_calls_count: 0,
            steering_messages_applied: 0,
            work_steering_delivered: 0,
            model_failure: None,
            pending_user_inputs: 0,
        }));

        let worker_cancel = self.root_cancel.child_token();
        let (pause_tx, pause_rx) = watch::channel(false);
        let (steer_tx, steer_rx) = mpsc::unbounded_channel();
        let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let terminal_submitted = Arc::new(AtomicBool::new(false));

        let resolved_model = self.model_router.resolve_with_preference(
            spec.packet.archetype,
            spec.phase,
            preference,
        );
        let member = self.swarm.as_ref().map(|team| {
            crate::swarm::Member::bind(team, &spec.packet, &resolved_model.model)
        });
        let sampling_defaults = super::sampling::specialist_defaults(
            sampling_round,
            spec.packet.archetype,
            &spec.goal.raw_prompt,
            resolved_model.temperature,
        );
        let sampling = if specialist {
            resolved_model
                .client
                .model_capabilities(&resolved_model.model)
                .map(|caps| {
                    let params = caps.sampling_params(
                        resolved_model.reasoning_effort,
                        resolved_model.temperature,
                        sampling_defaults,
                    );
                    openo1_protocol::reasoning::SamplingSnapshot::from_params(
                        params,
                        resolved_model.temperature.is_some(),
                    )
                })
        } else {
            None
        };
        let host_ctx = HostToolContext {
            worker_id: worker_id.clone(),
            route_id: spec.packet.route_id.clone(),
            node_id: spec.packet.node_id.clone(),
            archetype: spec.packet.archetype,
            signal_tx,
            terminal_submitted: Arc::clone(&terminal_submitted),
        };
        let mut registry = build_worker_registry_from_capabilities(
            &spec.packet.tool_scope,
            &self.capabilities,
            &spec.capability_policy,
            CapabilityExecutionTier::WorkBoost,
            resolved_model.client.preferred_apply_patch_mode(),
            host_ctx,
        );
        // A verifier, critic, synthesizer, or nested subtask must never interrupt the
        // user or spawn recursive dynamic workflows.
        let interactive = !nested && !matches!(spec.packet.archetype,
            WorkerArchetype::Verifier | WorkerArchetype::AdversarialCritic);
        if interactive {
            registry.merge(&self.interactive_tools);
            spec.packet.tool_scope.allowed_tools.extend(self.interactive_tools.names());
            if final_display.is_none()
                && !matches!(spec.packet.archetype, WorkerArchetype::Synthesizer)
                && let Some(wf_tool) = &self.workflow_tool
            {
                registry.register(Arc::clone(wf_tool));
                spec.packet.tool_scope.allowed_tools.insert(wf_tool.name().into());
            }
        }
        let work_intent = self.work_intent.filter(|_| interactive && final_display.is_none());
        if work_intent == Some(openo1_protocol::WorkIntent::Goal) {
            // update_plan only records progress. Read-only investigators and
            // planners need it as well to surface a structured goal blocker.
            registry.register(Arc::new(openo1_tools::handlers::PlanHandler));
            spec.packet.tool_scope.allowed_tools.insert("update_plan".into());
        }
        if let Some(member) = &member {
            member.register(&mut registry, &mut spec.packet.tool_scope);
        }
        let mut instructions = self.prompt_assembler.assemble_view(
            (!nested).then_some(&spec.goal),
            &spec.packet,
            if nested { &[] } else { &spec.negative_memory },
            specialist,
            Some(&registry),
        );
        if let Some(member) = &member {
            instructions.push_str(&member.instructions());
        }
        if let Some(project) = &self.project_instructions {
            instructions.push_str("\n\n");
            instructions.push_str(project);
        }
        if !nested {
            let cap_appendix = self.capabilities.render_prompt_appendix(
                &spec.capability_policy,
                CapabilityExecutionTier::WorkBoost,
                None,
            );
            if !cap_appendix.is_empty() {
                instructions.push_str("\n\n");
                instructions.push_str(&cap_appendix);
            }
            if registry.get("list_skills").is_some()
                && let Some(ref skill_reg) = self.skill_registry
            {
                let skill_index = skill_reg.render_index();
                if !skill_index.is_empty() {
                    instructions.push_str("\n\n");
                    instructions.push_str(&skill_index);
                }
            }
        }

        super::prompt_assembler::append_workspace_guidance(
            &mut instructions,
            &registry,
            self.independent_scratch,
            matches!(spec.sandbox_policy, SandboxPolicy::DangerFullAccess) || spec.allow_host_read,
        );
        if registry.get(crate::dynamic_workflow::WORKFLOW_TOOL_NAME).is_some() {
            instructions.push_str(&format!(
                "\n\n## Dynamic Workflow (`workflow` tool)\nYou can call `workflow` for deterministic multi-agent orchestration (built-ins: `deep-research`, `review-changes`). ONLY call it when the user explicitly requests a workflow, multi-agent orchestration, parallel fan-out, or deep research. Concurrency is governed by the Settings cap (1-256). Subagents inherit your exact permission and sandbox ceiling.\n\n{}",
                openo1_protocol::DYNAMIC_WORKFLOW_UPGRADE_PROMPT,
            ));
        }
        let router = Arc::new(ToolRouter::new(registry));
        // Wire daemon-level `ResourceCoordinator`: workspace locks are partitioned by
        // canonicalized `effective_workdir`, so isolated Git worktrees compile/test 100% in parallel.
        let runtime = ToolCallRuntime::with_coordinator(router, Arc::clone(&self.coordinator));

        let track_primary_workspace = spec.track_file_changes.then(|| spec.workspace_root.clone());
        let scope_id: Arc<str> = format!("{WORKER_SCOPE_PREFIX}{}", Uuid::new_v4().simple()).into();
        let drained = CancellationToken::new();
        let completion = Arc::new(WorkerCompletion {
            scope_id: Arc::clone(&scope_id),
            snapshot: Arc::clone(&snapshot),
            phase: spec.phase.as_str().to_string(),
            boost_round,
            swarm: self.swarm.is_some(),
            broker: Arc::clone(&self.approval_broker),
            client_tx: self.client_event_tx.clone(),
            event_tx: self.event_tx.clone(),
            drained: drained.clone(),
            outcome: OnceLock::new(),
        });
        // A new lease and approval scope are created every round. Only the
        // specialist's conversation survives, never its old tool authority.
        let history = Arc::new(Mutex::new(spec.initial_history.unwrap_or_default()));
        let specialist_history = (specialist || member.is_some()).then(|| Arc::clone(&history));
        let plan_state = Arc::new(Mutex::new(saved_plan));
        let specialist_plan = (specialist && work_intent == Some(openo1_protocol::WorkIntent::Goal))
            .then(|| Arc::clone(&plan_state));
        let hook = Arc::new(ReceiptTurnHook {
            member: member.clone(),
            work_intent,
            final_display,
            run_id: self.run_id.clone(),
            worker_id: worker_id.clone(),
            archetype: spec.packet.archetype,
            phase: spec.phase.as_str().to_string(),
            snapshot: Arc::clone(&snapshot),
            completion: Arc::clone(&completion),
            client_event_tx: self.client_event_tx.clone(),
            pause_rx: Mutex::new(pause_rx),
            steer_rx: Mutex::new(steer_rx),
            pending_steering: AtomicUsize::new(pending_steering),
            specialist_history: specialist_history.clone(),
            cancel: worker_cancel.clone(),
            terminal_submitted,
            limits: (!matches!(spec.budget_mode, BudgetMode::Unlimited))
                .then(|| spec.packet.budget_slice.clone()),
            budget_mode: spec.budget_mode,
            capability_policy: spec.capability_policy.clone(),
            allow_host_read: spec.allow_host_read,
            work_project: self.project_instructions.is_some(),
            daemon_loopback_port: spec.daemon_loopback_port,
            binary_artifact_writer: spec.binary_artifact_writer.clone(),
            track_primary_workspace,
            artifact_store: spec.artifact_store,
            valid_receipt_ids: Arc::clone(&self.valid_receipt_ids),
            milestone_observer: self.milestone_observer.clone(),
            skill_registry: self.skill_registry.clone(),
        });

        let wid_clone = worker_id.clone();
        let run_id_clone = self.run_id.clone();
        let archetype = spec.packet.archetype;
        let broker = Arc::clone(&self.approval_broker);
        broker.set_scope_context(
            scope_id.to_string(),
            broker.work_scope_context(&run_id_clone),
        );
        let approvals = Arc::clone(&self.approvals);
        let cancel_clone = worker_cancel.clone();
        let clock = self.workflow_clock;

        // Emit lifecycle started
        let _ = completion.client_tx.send(Event {
            id: run_id_clone.clone(),
            msg: EventMsg::WorkerLifecycle {
                run_id: run_id_clone.clone(),
                worker_id: wid_clone.clone(),
                archetype: archetype.as_str().to_string(),
                status: WorkerStatus::Running.as_str().to_string(),
                phase: completion.phase.clone(),
                summary: Some(public_objective),
            },
        });
        let _ = completion.event_tx.send(SupervisorEvent::WorkerStarted {
            worker_id: wid_clone.clone(),
            archetype,
            route_id: spec.packet.route_id,
            sampling,
        });

        let weak_member = member.as_ref().map(Arc::downgrade);
        let cancel_on_abort = worker_cancel.clone().drop_guard();
        let join_handle = tokio::spawn(async move {
            // Aborting the turn detaches this task. Keep completion alive
            // until all host signals sent before the abort have been drained.
            let signals = Arc::clone(&completion);
            let sig_forwarder = tokio::spawn(async move {
                let sig_event_tx = &signals.event_tx;
                let sig_snap = &signals.snapshot;
                while let Some(sig) = signal_rx.recv().await {
                    let now = now_epoch_ms();
                    match sig {
                        HostControlSignal::ProblemMapSubmitted {
                            worker_id,
                            problem_map,
                        } => {
                            let _ = sig_event_tx.send(SupervisorEvent::ProblemMapSubmitted {
                                worker_id,
                                problem_map,
                            });
                        }
                        HostControlSignal::WorkerReportSubmitted {
                            worker_id,
                            report,
                            evidence,
                        } => {
                            let _ = sig_event_tx.send(SupervisorEvent::WorkerReportSubmitted {
                                worker_id,
                                report,
                                evidence,
                            });
                        }
                        HostControlSignal::VerificationVerdictSubmitted {
                            worker_id,
                            verdict,
                            evidence,
                        } => {
                            let _ =
                                sig_event_tx.send(SupervisorEvent::VerificationVerdictSubmitted {
                                    worker_id,
                                    verdict,
                                    evidence,
                                });
                        }
                        HostControlSignal::ProgressReported {
                            worker_id,
                            phase,
                            summary,
                            percent_bps,
                        } => {
                            {
                                let mut s = sig_snap
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                s.current_phase = phase.clone();
                                s.progress_summary = summary.clone();
                                s.last_progress_ms = now;
                                s.last_activity_ms = now;
                            }
                            let _ = sig_event_tx.send(SupervisorEvent::Progress {
                                worker_id,
                                phase,
                                summary,
                                percent_bps,
                            });
                        }
                        HostControlSignal::BlockerEscalated { worker_id, blocker } => {
                            {
                                let mut s = sig_snap
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                s.status = WorkerStatus::Blocked;
                                s.last_activity_ms = now;
                            }
                            let _ = sig_event_tx
                                .send(SupervisorEvent::BlockerEscalated { worker_id, blocker });
                        }
                        HostControlSignal::CapabilityGapReported { worker_id, gap } => {
                            let _ = sig_event_tx
                                .send(SupervisorEvent::CapabilityGap { worker_id, gap });
                        }
                    }
                }
            });

            let params = TurnParams {
                submission_id: format!("{run_id_clone}:{wid_clone}"),
                items: vec![UserInputItem::text(spec.packet.objective)],
                cwd: spec.effective_workdir,
                workspace_root: spec.workspace_root,
                role_tag: archetype.as_str().to_string(),
                scope_id: completion.scope_id.to_string(),
                model: resolved_model.model,
                instructions,
                approval_policy: spec.approval_policy,
                sandbox_policy: spec.sandbox_policy,
                truncation_policy: spec.truncation_policy,
                max_turns: (!(work_intent == Some(openo1_protocol::WorkIntent::Goal)
                    && matches!(spec.budget_mode, BudgetMode::Unlimited)))
                    .then_some(spec.packet.budget_slice.max_steps.max(1)),
                max_history_tokens: WORKER_HISTORY_TOKENS,
                max_output_tokens: resolved_model.max_output_tokens,
                reasoning_effort: resolved_model.reasoning_effort,
                temperature: resolved_model.temperature,
                sampling_defaults,
                model_client: resolved_model.client,
                runtime,
                history,
                approvals,
                approval_broker: Arc::clone(&broker),
                plan_state,
                access_policy: Some(Arc::new(spec.packet.tool_scope)),
                verification_shell_policy: spec.verification_shell_policy,
                raw_output_recorder: spec.raw_output_recorder,
                event_tx: completion.client_tx.clone(),
                cancel: cancel_clone.clone(),
                emit_turn_lifecycle: false,
                emit_agent_messages: false,
            };

            // Use one wall clock across planner, nested workers, verification and synthesis.
            // Do not drop a live turn on timeout: cancel it, drain receipts and reclaim approvals.
            let (outcome, timed_out) = {
                let turn = run_turn_with_hooks(params, vec![hook]);
                tokio::pin!(turn);
                if let Some((start, limit)) = clock {
                    match tokio::time::timeout(limit.saturating_sub(start.elapsed()), &mut turn)
                        .await
                    {
                        Ok(outcome) => (outcome, false),
                        Err(_) => {
                            cancel_clone.cancel();
                            broker.abort_scope(&completion.scope_id);
                            let mut outcome = turn.await;
                            outcome.completed = false;
                            outcome.abort_reason =
                                Some(openo1_protocol::TurnAbortReason::BudgetExhausted);
                            (outcome, true)
                        }
                    }
                } else {
                    (turn.await, false)
                }
            };

            // `params` (and thus `signal_tx`) was dropped when `run_turn_with_hooks` returned;
            // await `sig_forwarder` so EVERY host control signal (reports/verdicts/maps) is
            // forwarded strictly BEFORE `WorkerCompleted` / `WorkerCancelled`.
            if sig_forwarder.await.is_err() {
                return;
            }

            let final_status = if timed_out {
                WorkerStatus::Failed
            } else if cancel_clone.is_cancelled() {
                WorkerStatus::Cancelled
            } else if outcome.completed {
                WorkerStatus::Completed
            } else {
                WorkerStatus::Failed
            };
            if let Some(member) = member {
                member.end(final_status == WorkerStatus::Completed, final_status == WorkerStatus::Cancelled).await;
            }
            let _ = cancel_on_abort.disarm();
            let _ = completion.outcome.set((final_status, outcome));
        });

        self.worker_by_scope
            .insert(Arc::clone(&scope_id), worker_id.clone());
        self.workers.insert(
            worker_id.clone(),
            ManagedWorker {
                member: weak_member,
                scope_id,
                snapshot,
                cancel: worker_cancel,
                pause_tx,
                steer_tx,
                specialist_history,
                specialist_plan,
                join_handle: Some(join_handle),
                drained,
                watchdog_notified: AtomicBool::new(false),
            },
        );
        self.in_flight_workers.insert(worker_id.clone());
        worker_id
    }

    pub async fn await_next_event(&mut self) -> Option<SupervisorEvent> {
        // Check watchdog timeouts before blocking
        if let Some(evt) = self.check_watchdogs() {
            return Some(evt);
        }
        let poll_interval = self.watchdog_timeout.min(Duration::from_millis(250));
        loop {
            tokio::select! {
                biased;
                maybe_evt = self.event_rx.recv() => {
                    if let Some(
                        SupervisorEvent::WorkerCompleted { worker_id, .. }
                        | SupervisorEvent::WorkerCancelled { worker_id },
                    ) = &maybe_evt
                    {
                        self.in_flight_workers.remove(worker_id);
                        if let Some(worker) = self.workers.get(worker_id) {
                            self.worker_by_scope.remove(&worker.scope_id);
                        }
                    }
                    return maybe_evt;
                }
                () = tokio::time::sleep(poll_interval) => {
                    if let Some(evt) = self.check_watchdogs() {
                        return Some(evt);
                    }
                    if self.in_flight_workers.is_empty() {
                        return self.event_rx.try_recv().ok();
                    }
                }
            }
        }
    }

    pub(super) fn take_workflow_usage(&self) -> (openo1_protocol::TokenUsage, usize) {
        std::mem::take(
            &mut *self
                .wf_usage_acc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub fn has_active_workers(&self) -> bool {
        !self.in_flight_workers.is_empty()
    }

    pub fn inspect(&self, worker_id: &str) -> Option<WorkerSnapshot> {
        self.workers.get(worker_id).map(|w| {
            w.snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
    }

    pub fn inspect_all(&self) -> Vec<WorkerSnapshot> {
        self.workers
            .values()
            .map(|w| {
                w.snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .collect()
    }

    pub fn active_worker_ids(&self) -> Vec<String> {
        self.in_flight_workers.iter().cloned().collect()
    }

    fn control_worker(&self, target: &str) -> Option<&ManagedWorker> {
        if target.starts_with(WORKER_SCOPE_PREFIX) {
            // An approval may be used to address a worker. A model-supplied
            // name is never an alias, even if it looks like a scope ID.
            let id = self.worker_by_scope.get(target)?;
            let worker = self.workers.get(id)?;
            return (worker.scope_id.as_ref() == target && !self.workers.contains_key(target))
                .then_some(worker);
        }
        if self.swarm.is_some() {
            return self.in_flight_workers.iter().filter_map(|id| self.workers.get(id))
                .find(|worker| worker.member.as_ref().and_then(std::sync::Weak::upgrade)
                    .is_some_and(|member| member.name == target && member.can_control()));
        }
        self.workers.get(target)
    }

    pub(crate) async fn take_specialist_snapshot(
        &mut self,
        worker_id: &str,
    ) -> Option<(crate::ContextSnapshot, Option<openo1_protocol::UpdatePlanArgs>)> {
        let worker = self.workers.get_mut(worker_id)?;
        let history = worker.specialist_history.take()?;
        let plan = match worker.specialist_plan.take() {
            Some(plan) => plan.lock().await.take(),
            None => None,
        };
        let mut history = std::mem::take(&mut *history.lock().await);
        history.ensure_call_outputs_paired();
        history.compact_if_needed(WORKER_HISTORY_TOKENS, 12);
        Some((crate::ContextSnapshot::from_manager(&history), plan))
    }

    /// Call only after receipt collection, budget commit and report validation.
    /// Unlimited serial rounds must not retain every verifier's channels and scope.
    pub(crate) fn forget_reclaimed(&mut self, worker_id: &str) {
        if let Some(worker) = self.workers.get(worker_id)
            && worker.join_handle.is_none()
            && worker.drained.is_cancelled()
            && !self.in_flight_workers.contains(worker_id)
            && !self.worker_by_scope.contains_key(&worker.scope_id)
        {
            self.workers.remove(worker_id);
        }
    }

    pub(crate) fn steer_work(&self, target: Option<&str>, guidance: &str) -> bool {
        if let Some(target) = target {
            return self
                .control_worker(target)
                .is_some_and(|worker| worker.steer_tx.send((guidance.to_owned(), true)).is_ok());
        }
        // One Work-level delivery, even if Pro has multiple active recipients.
        let mut sent = false;
        for id in &self.in_flight_workers {
            if let Some(w) = self.workers.get(id) {
                sent |= w.steer_tx.send((guidance.to_owned(), !sent)).is_ok();
            }
        }
        sent
    }

    pub fn steer(&self, worker_id: &str, guidance: String) -> bool {
        if let Some(w) = self.control_worker(worker_id) {
            if let Some(runtime) = &self.swarm {
                let Some(member) = w.member.as_ref().and_then(std::sync::Weak::upgrade) else {
                    return false;
                };
                runtime.enqueue(Some(&member.name), None, guidance);
                return true;
            }
            w.steer_tx.send((guidance, false)).is_ok()
        } else {
            false
        }
    }

    pub fn steer_all(&self, guidance: &str) -> usize {
        let mut sent = 0usize;
        for wid in &self.in_flight_workers {
            if let Some(w) = self.workers.get(wid)
                && w.steer_tx.send((guidance.to_string(), false)).is_ok()
            {
                sent += 1;
            }
        }
        sent
    }

    pub fn pause(&self, worker_id: &str) -> bool {
        if let Some(w) = self.control_worker(worker_id) {
            let _ = w.pause_tx.send(true);
            true
        } else {
            false
        }
    }

    pub fn resume(&self, worker_id: &str) -> bool {
        if let Some(w) = self.control_worker(worker_id) {
            let now = now_epoch_ms();
            {
                let mut snap = w
                    .snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                snap.last_progress_ms = now;
                snap.last_activity_ms = now;
            }
            w.watchdog_notified.store(false, Ordering::SeqCst);
            let _ = w.pause_tx.send(false);
            true
        } else {
            false
        }
    }

    pub fn cancel(&self, worker_id: &str) -> bool {
        if let Some(w) = self.control_worker(worker_id) {
            w.cancel.cancel();
            self.approval_broker.abort_scope(&w.scope_id);
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        for w in self.workers.values() {
            w.cancel.cancel();
            self.approval_broker.abort_scope(&w.scope_id);
        }
    }

    pub async fn reclaim_resources(&mut self, worker_id: &str) {
        if let Some(w) = self.workers.get_mut(worker_id) {
            w.cancel.cancel();
            self.approval_broker.abort_scope(&w.scope_id);
            // Borrow across await so an interrupted reclaim can be retried.
            if let Some(handle) = w.join_handle.as_mut() {
                if let Err(err) = handle.await {
                    tracing::warn!(
                        worker_id,
                        panicked = err.is_panic(),
                        "worker task exited unexpectedly"
                    );
                }
                w.join_handle = None;
            }
            w.drained.cancelled().await;
            self.worker_by_scope.remove(&w.scope_id);
            self.capabilities.dispose_scope(&w.scope_id).await;
        }
    }

    pub async fn reclaim_all(&mut self) {
        let ids: Vec<String> = self.workers.keys().cloned().collect();
        for id in ids {
            self.reclaim_resources(&id).await;
        }
    }

    fn check_watchdogs(&mut self) -> Option<SupervisorEvent> {
        let now = now_epoch_ms();
        let timeout_ms = u64::try_from(self.watchdog_timeout.as_millis()).unwrap_or(u64::MAX);
        for (wid, worker) in &self.workers {
            if worker.member.as_ref().and_then(std::sync::Weak::upgrade)
                .is_some_and(|member| member.suspended.load(Ordering::Acquire)) {
                continue;
            }
            if worker.watchdog_notified.load(Ordering::SeqCst) {
                continue;
            }
            let snap = worker
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let is_running = matches!(
                snap.status,
                WorkerStatus::Running | WorkerStatus::WaitingTool
            );
            let idle_ms = now.saturating_sub(snap.last_progress_ms);
            if is_running && snap.pending_user_inputs == 0 && idle_ms >= timeout_ms {
                worker.watchdog_notified.store(true, Ordering::SeqCst);
                return Some(SupervisorEvent::WatchdogTimeout {
                    worker_id: wid.clone(),
                    idle_ms,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use openo1_core::ScriptedMockModelClient;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::types::BudgetSlice;
    use crate::types::CriterionOrigin;
    use crate::types::GoalCriterion;
    use crate::types::SpawnPolicy;
    use crate::types::TaskKind;
    use crate::types::ToolAccessScope;
    use crate::types::VerificationMode;

    #[tokio::test]
    async fn supervisor_supports_receipts_progress_steering_pause_resume_and_reclaim() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("sample.txt"), "hello boost\n").unwrap();

        let mock = Arc::new(ScriptedMockModelClient::new());
        // Step 1: report progress + read_file
        mock.push_response(ModelResponse {
            items: vec![
                ResponseItem::FunctionCall {
                    call_id: "p1".into(),
                    name: "report_progress".into(),
                    arguments: json!({"phase": "reading", "summary": "reading sample.txt", "percent_bps": 5000}).to_string(),
                },
                ResponseItem::FunctionCall {
                    call_id: "r1".into(),
                    name: "read_file".into(),
                    arguments: json!({"file_path": "sample.txt"}).to_string(),
                },
            ],
            usage: TokenUsage::with_cache_metrics(10, 5, None, 15),
        })
        .await;

        // Step 2: submit_worker_report with required remaining_gaps
        mock.push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "rep1".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Read sample.txt successfully",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage::with_cache_metrics(15, 8, None, 23),
        })
        .await;

        let router = Arc::new(ModelRouter::single_default(mock.clone(), "mock-model"));
        let (client_tx, _client_rx) = mpsc::unbounded_channel();
        let mut sup = SubagentSupervisor::new(
            "run-sup-1",
            router,
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::new()),
            Arc::new(ApprovalBroker::new()),
            client_tx,
            CancellationToken::new(),
        );

        let goal = ImmutableGoal::new(
            "g-sup",
            "Inspect sample.txt",
            TaskKind::Investigation,
            VerificationMode::CitationAndEvidence,
            vec![GoalCriterion {
                id: "c1".into(),
                description: "read sample.txt".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        let packet = WorkPacket {
            packet_id: "pkt-1".into(),
            run_id: "run-sup-1".into(),
            route_id: "route_main".into(),
            node_id: "n1".into(),
            archetype: WorkerArchetype::Investigator,
            objective: "Read sample.txt and submit report".into(),
            constraints: vec![],
            tool_scope: ToolAccessScope::tier0_read_only(),
            budget_slice: BudgetSlice {
                max_tokens: 10_000,
                max_tool_calls: 10,
                max_steps: 4,
            },
            spawn_policy: SpawnPolicy::SpawnFreshWorker {
                archetype: WorkerArchetype::Investigator,
            },
            context_brief: "test".into(),
            required_receipts: true,
        };

        let wid = sup.dispatch_one(WorkerDispatchSpec {
            worker_id: Some("w_inv_1".into()),
            packet,
            effective_workdir: root.clone(),
            workspace_root: root,
            phase: OrchestrationPhase::Execution,
            goal,
            negative_memory: vec![],
            approval_policy: ApprovalPolicy::Never,
            sandbox_policy: SandboxPolicy::ReadOnly,
            allow_host_read: false,
            capability_policy: CapabilityPolicy::for_read_only(),
            truncation_policy: TruncationPolicy::default(),
            verification_shell_policy: None,
            raw_output_recorder: None,
            binary_artifact_writer: None,
            daemon_loopback_port: None,
            initial_history: None,
            boost: None,
            artifact_store: None,
            track_file_changes: false,
            budget_mode: BudgetMode::default(),
        });

        // Steer before step completes
        assert!(sup.steer(&wid, "Be sure to cite line 1".into()));

        let mut saw_receipt = false;
        let mut saw_progress = false;
        let mut saw_report = false;
        let mut saw_complete = false;

        while let Some(evt) = sup.await_next_event().await {
            match evt {
                SupervisorEvent::ReceiptRecorded { .. } => saw_receipt = true,
                SupervisorEvent::Progress { .. } => saw_progress = true,
                SupervisorEvent::WorkerReportSubmitted { report, .. } => {
                    assert!(report.remaining_gaps.is_empty());
                    saw_report = true;
                }
                SupervisorEvent::WorkerCompleted { outcome, .. } => {
                    assert!(outcome.completed);
                    saw_complete = true;
                    break;
                }
                _ => {}
            }
        }

        sup.reclaim_all().await;
        assert!(!sup.has_active_workers());
        assert!(sup.event_rx.is_empty());
        assert!(saw_receipt);
        assert!(saw_progress);
        assert!(saw_report);
        assert!(saw_complete);

        let snap = sup.inspect(&wid).unwrap();
        assert_eq!(snap.status, WorkerStatus::Completed);
        assert!(snap.steering_messages_applied >= 1);
    }

    fn worker_fixture(
        root: PathBuf,
        mock: Arc<ScriptedMockModelClient>,
        work_id: &str,
        broker: Arc<ApprovalBroker>,
    ) -> (
        SubagentSupervisor,
        WorkerDispatchSpec,
        mpsc::UnboundedReceiver<Event>,
    ) {
        let router = Arc::new(ModelRouter::single_default(mock, "mock"));
        let (client_tx, client_rx) = mpsc::unbounded_channel();
        let sup = SubagentSupervisor::new(
            work_id,
            router,
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::new()),
            broker,
            client_tx,
            CancellationToken::new(),
        );

        let goal = ImmutableGoal::new(
            "g-wd",
            "Slow task",
            TaskKind::Investigation,
            VerificationMode::NoneRequired,
            vec![],
        );
        let packet = WorkPacket {
            packet_id: "pkt-wd".into(),
            run_id: work_id.into(),
            route_id: "route_main".into(),
            node_id: "n1".into(),
            archetype: WorkerArchetype::Investigator,
            objective: "Slow task".into(),
            constraints: vec![],
            tool_scope: ToolAccessScope::tier0_read_only(),
            budget_slice: BudgetSlice {
                max_tokens: 1_000,
                max_tool_calls: 2,
                max_steps: 2,
            },
            spawn_policy: SpawnPolicy::SpawnFreshWorker {
                archetype: WorkerArchetype::Investigator,
            },
            context_brief: "".into(),
            required_receipts: false,
        };

        let spec = WorkerDispatchSpec {
            worker_id: Some("w_slow".into()),
            packet,
            effective_workdir: root.clone(),
            workspace_root: root,
            phase: OrchestrationPhase::Execution,
            goal,
            negative_memory: vec![],
            approval_policy: ApprovalPolicy::Never,
            sandbox_policy: SandboxPolicy::ReadOnly,
            allow_host_read: false,
            capability_policy: CapabilityPolicy::for_read_only(),
            truncation_policy: TruncationPolicy::default(),
            verification_shell_policy: None,
            raw_output_recorder: None,
            binary_artifact_writer: None,
            daemon_loopback_port: None,
            initial_history: None,
            boost: None,
            artifact_store: None,
            track_file_changes: false,
            budget_mode: BudgetMode::default(),
        };
        (sup, spec, client_rx)
    }

    fn enable_patch(spec: &mut WorkerDispatchSpec) {
        spec.packet.archetype = WorkerArchetype::Implementer;
        spec.packet.spawn_policy = SpawnPolicy::SpawnFreshWorker {
            archetype: WorkerArchetype::Implementer,
        };
        spec.packet.tool_scope = ToolAccessScope::for_implementer(vec!["note.txt".into()]);
        spec.sandbox_policy = SandboxPolicy::default();
        spec.capability_policy = CapabilityPolicy::for_restricted();
    }

    #[tokio::test]
    async fn same_named_workers_keep_approvals_controls_and_cleanup_local_to_their_work() {
        async fn start(
            root: PathBuf,
            work: &str,
            broker: Arc<ApprovalBroker>,
        ) -> (SubagentSupervisor, String, String, String) {
            broker.set_scope_context(
                work,
                openo1_core::ApprovalContext {
                    work_id: Some(work.into()),
                    chat_id: Some(format!("chat-{work}")),
                    capability: None,
                },
            );
            let model = Arc::new(ScriptedMockModelClient::new());
            model
                .push_response(ModelResponse {
                    items: vec![ResponseItem::CustomToolCall {
                        call_id: "same-call".into(),
                        name: "apply_patch".into(),
                        input: "*** Begin Patch\n*** Add File: note.txt\n+approved\n*** End Patch"
                            .into(),
                    }],
                    usage: TokenUsage::default(),
                })
                .await;
            model
                .push_response(ModelResponse {
                    items: vec![ResponseItem::message(Role::Assistant, "done")],
                    usage: TokenUsage::default(),
                })
                .await;
            let (mut sup, mut spec, mut events) = worker_fixture(root, model, work, broker);
            enable_patch(&mut spec);
            spec.approval_policy = ApprovalPolicy::UnlessTrusted;
            let id = sup.dispatch_one(spec);
            loop {
                match events.recv().await.unwrap().msg {
                    EventMsg::WorkerLifecycle {
                        worker_id, status, ..
                    } => {
                        assert_eq!(worker_id, id);
                        assert_eq!(status, "running");
                    }
                    EventMsg::ApprovalRequested {
                        scope_id,
                        approval_id,
                        ..
                    } => {
                        let view = sup.approval_broker.get_pending(&approval_id).unwrap();
                        assert_eq!(view.scope_id, scope_id);
                        assert_eq!(view.work_id.as_deref(), Some(work));
                        assert_eq!(view.chat_id, Some(format!("chat-{work}")));
                        return (sup, id, scope_id, approval_id);
                    }
                    _ => {}
                }
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let broker = Arc::new(ApprovalBroker::new());
            let first = tempdir().unwrap();
            let second = tempdir().unwrap();
            let (mut a, wa, sa, pa) = start(
                first.path().canonicalize().unwrap(),
                "work-a",
                broker.clone(),
            )
            .await;
            let (mut b, wb, sb, pb) = start(
                second.path().canonicalize().unwrap(),
                "work-b",
                broker.clone(),
            )
            .await;
            assert_eq!(wa, wb);
            assert_ne!(sa, sb);
            assert_ne!(sa, wa);
            // Both workers have passed the idle threshold while waiting for
            // the user. Neither should invalidate the rest of the workflow.
            for sup in [&mut a, &mut b] {
                sup.workers[&wa].snapshot.lock().unwrap().last_progress_ms = 0;
                assert!(sup.check_watchdogs().is_none());
                assert_eq!(sup.inspect(&wa).unwrap().pending_user_inputs, 1);
            }
            assert!(!a.cancel(&sb));
            assert!(!b.pause(&sa));
            assert!(a.pause(&sa));
            assert!(a.resume(&sa));
            assert!(a.steer(&sa, "stop soon".into()));
            assert!(a.cancel(&sa));
            a.reclaim_all().await;
            assert_eq!(a.inspect(&wa).unwrap().status, WorkerStatus::Cancelled);
            assert_eq!(a.inspect(&wa).unwrap().pending_user_inputs, 0);
            assert_eq!(b.inspect(&wb).unwrap().pending_user_inputs, 1);
            assert!(broker.get_pending(&pa).is_none());
            assert!(broker.get_pending(&pb).is_some());
            assert!(!a.cancel(&sa));
            assert!(!first.path().join("note.txt").exists());

            // Even a forged public name must not route to a foreign approval.
            let (mut other, mut spec, _rx) = worker_fixture(
                first.path().to_path_buf(),
                Arc::new(ScriptedMockModelClient::new()),
                "work-c",
                broker.clone(),
            );
            spec.worker_id = Some(sb.clone());
            let forged = other.dispatch_one(spec);
            assert!(!other.cancel(&forged));
            other.cancel_all();
            other.reclaim_resources(&forged).await;
            assert!(broker.resolve(&pb, openo1_protocol::ReviewDecision::Approved));
            while b.has_active_workers() {
                b.await_next_event().await.unwrap();
            }
            b.reclaim_all().await;
            assert_eq!(b.inspect(&wb).unwrap().status, WorkerStatus::Completed);
            assert_eq!(b.inspect(&wb).unwrap().pending_user_inputs, 0);
            assert_eq!(
                std::fs::read_to_string(second.path().join("note.txt")).unwrap(),
                "approved\n"
            );
            assert!(broker.list_pending().is_empty());
        })
        .await
        .expect("separate approval scopes must make progress independently");
    }

    #[tokio::test]
    async fn panic_drains_ledger_receipts_and_progress_before_one_failed_completion() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mock = Arc::new(ScriptedMockModelClient::new());
        let usage = TokenUsage {
            input_tokens: 7,
            output_tokens: 4,
            total_tokens: 11,
            ..Default::default()
        };
        mock.push_response(ModelResponse {
            items: vec![
                ResponseItem::CustomToolCall {
                    call_id: "patch".into(),
                    name: "apply_patch".into(),
                    input: "*** Begin Patch\n*** Add File: note.txt\n+observed\n*** End Patch"
                        .into(),
                },
                ResponseItem::FunctionCall {
                    call_id: "progress".into(),
                    name: "report_progress".into(),
                    arguments:
                        json!({"phase":"writing","summary":"in progress","percent_bps":5000})
                            .to_string(),
                },
            ],
            usage,
        })
        .await;
        mock.push_fn(|_| panic!("intentional panic after a completed batch"))
            .await;
        let (mut sup, mut spec, mut client_rx) = worker_fixture(
            root.clone(),
            mock,
            "run-panic",
            Arc::new(ApprovalBroker::new()),
        );
        enable_patch(&mut spec);
        spec.track_file_changes = true;
        spec.artifact_store = Some(Arc::new(
            ArtifactStore::new(root.join("artifacts")).unwrap(),
        ));
        let wid = sup.dispatch_one(spec);
        let mut approval = sup.approval_broker.register_scoped(
            &sup.workers[&wid].scope_id,
            openo1_tools::ApprovalRequest {
                call_id: "pending".into(),
                tool_name: "read_file".into(),
                reason: "test".into(),
                summary: "test".into(),
            },
        );
        let mut changes = Vec::new();
        let mut receipts = 0;
        let mut progress = 0;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match sup.await_next_event().await.unwrap() {
                    SupervisorEvent::WorkerStarted { .. } => {}
                    SupervisorEvent::FileChangesObserved { changes: batch, .. } => {
                        changes.extend(batch)
                    }
                    SupervisorEvent::ReceiptRecorded { receipt, .. } => {
                        assert!(receipt.success, "{}", receipt.tool_name);
                        receipts += 1;
                    }
                    SupervisorEvent::Progress { .. } => progress += 1,
                    SupervisorEvent::WorkerCompleted {
                        worker_id, outcome, ..
                    } => {
                        assert_eq!(worker_id, wid);
                        assert!(!outcome.completed);
                        assert_eq!(
                            outcome.abort_reason,
                            Some(openo1_protocol::TurnAbortReason::Error)
                        );
                        assert_eq!(outcome.usage, usage);
                        assert_eq!(outcome.tool_calls_count, 2);
                        break;
                    }
                    other => panic!("unexpected worker event {other:?}"),
                }
            }
            assert_eq!(
                approval.receiver.try_recv().unwrap(),
                openo1_protocol::ReviewDecision::Abort
            );
            assert!(!sup.has_active_workers());
            sup.reclaim_all().await;
        })
        .await
        .expect("panicked worker must terminate");
        assert_eq!((changes.len(), receipts, progress), (1, 2, 1));
        assert_eq!(changes[0].rel_path, "note.txt");
        assert!(changes[0].before.is_none() && changes[0].after.is_some());
        assert_eq!(sup.inspect(&wid).unwrap().status, WorkerStatus::Failed);
        assert!(sup.event_rx.is_empty());
        assert!(sup.workers[&wid].join_handle.is_none());
        let mut statuses = Vec::new();
        while let Ok(event) = client_rx.try_recv() {
            if let EventMsg::WorkerLifecycle { status, .. } = event.msg {
                statuses.push(status);
            }
        }
        assert_eq!(statuses, ["running", "failed"]);
    }

    #[tokio::test]
    async fn abort_before_first_poll_still_finishes_once() {
        let dir = tempdir().unwrap();
        let mock = Arc::new(ScriptedMockModelClient::new());
        let (mut sup, spec, _rx) = worker_fixture(
            dir.path().to_path_buf(),
            mock.clone(),
            "run-abort",
            Arc::new(ApprovalBroker::new()),
        );
        let wid = sup.dispatch_one(spec);
        sup.workers[&wid].join_handle.as_ref().unwrap().abort();
        tokio::time::timeout(Duration::from_secs(2), async {
            sup.reclaim_all().await;
            assert!(matches!(
                sup.await_next_event().await,
                Some(SupervisorEvent::WorkerStarted { .. })
            ));
            let Some(SupervisorEvent::WorkerCompleted { outcome, .. }) =
                sup.await_next_event().await
            else {
                panic!("missing terminal failure after abort");
            };
            assert!(!outcome.completed);
            assert_eq!(
                outcome.abort_reason,
                Some(openo1_protocol::TurnAbortReason::Error)
            );
            assert_eq!(outcome.usage, TokenUsage::default());
            assert_eq!(outcome.tool_calls_count, 0);
        })
        .await
        .expect("aborted worker must terminate");
        assert!(mock.recorded_requests().await.is_empty());
        assert!(!sup.has_active_workers());
        assert!(sup.event_rx.is_empty());
        assert_eq!(sup.inspect(&wid).unwrap().status, WorkerStatus::Failed);
    }

    #[tokio::test]
    async fn supervisor_watchdog_fires_on_stalled_worker_and_cancel_reclaims() {
        let dir = tempdir().unwrap();
        let mock = Arc::new(ScriptedMockModelClient::new().with_delay(Duration::from_millis(600)));
        mock.push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "late")],
            usage: TokenUsage::default(),
        })
        .await;
        let (sup, spec, _rx) = worker_fixture(
            dir.path().to_path_buf(),
            mock,
            "run-wd",
            Arc::new(ApprovalBroker::new()),
        );
        let mut sup = sup.with_watchdog_timeout(Duration::from_millis(80));
        let wid = sup.dispatch_one(spec);

        let mut saw_timeout = false;
        while let Some(evt) = sup.await_next_event().await {
            if let SupervisorEvent::WatchdogTimeout { worker_id, .. } = evt {
                assert_eq!(worker_id, wid);
                saw_timeout = true;
                sup.cancel(&wid);
                break;
            }
        }
        sup.reclaim_all().await;
        assert!(saw_timeout);
        assert_eq!(sup.inspect(&wid).unwrap().status, WorkerStatus::Cancelled);
        assert!(
            matches!(sup.await_next_event().await, Some(SupervisorEvent::WorkerCancelled { worker_id }) if worker_id == wid)
        );
        assert!(!sup.has_active_workers());
        assert!(sup.event_rx.is_empty());
    }
}
