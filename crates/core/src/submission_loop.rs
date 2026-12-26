use std::sync::Arc;

use openo1_protocol::Event;
use openo1_protocol::EventMsg;
use openo1_protocol::Op;
use openo1_protocol::Submission;
use openo1_protocol::UpdatePlanArgs;
use openo1_tools::SessionApprovals;
use openo1_tools::ToolCallRuntime;
use openo1_tools::ToolRegistry;
use openo1_tools::ToolRouter;
use openo1_tools::build_default_registry;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::approval::ApprovalBroker;
use crate::history::ContextManager;
use crate::model::ModelClient;
use crate::session::SessionConfig;
use crate::turn::TurnParams;
use crate::turn::run_turn;

struct ActiveTurn {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

pub(crate) async fn run_submission_loop(
    session_id: String,
    config: SessionConfig,
    model_client: Arc<dyn ModelClient>,
    custom_registry: Option<ToolRegistry>,
    mut sub_rx: mpsc::UnboundedReceiver<Submission>,
    event_tx: mpsc::UnboundedSender<Event>,
) {
    let registry = custom_registry
        .unwrap_or_else(|| build_default_registry(model_client.preferred_apply_patch_mode()));
    let router = Arc::new(ToolRouter::new(registry));
    let runtime = ToolCallRuntime::new(router);

    let history = Arc::new(Mutex::new(ContextManager::new()));
    let approvals = Arc::new(SessionApprovals::new());
    let approval_broker = Arc::new(ApprovalBroker::new());
    let plan_state: Arc<Mutex<Option<UpdatePlanArgs>>> = Arc::new(Mutex::new(None));

    let _ = event_tx.send(Event {
        id: "init".to_string(),
        msg: EventMsg::SessionConfigured {
            session_id,
            model: config.model.clone(),
            cwd: config.cwd.clone(),
        },
    });

    let mut active_turn: Option<ActiveTurn> = None;

    loop {
        tokio::select! {
            maybe_sub = sub_rx.recv() => {
                let Some(sub) = maybe_sub else {
                    break;
                };
                match sub.op {
                    Op::UserTurn {
                        items,
                        cwd,
                        approval_policy,
                        sandbox_policy,
                        model,
                        max_turns,
                    } => {
                        if let Some(prev) = active_turn.take() {
                            prev.cancel.cancel();
                            approval_broker.abort_all();
                            let _ = prev.handle.await;
                        }

                        let cancel = CancellationToken::new();
                        let turn_params = TurnParams {
                            submission_id: sub.id.clone(),
                            items,
                            cwd,
                            workspace_root: config.workspace_root.clone(),
                            role_tag: "default".to_string(),
                            scope_id: sub.id,
                            model: model.unwrap_or_else(|| config.model.clone()),
                            instructions: config.instructions.clone(),
                            approval_policy: approval_policy.unwrap_or(config.approval_policy),
                            sandbox_policy: sandbox_policy
                                .unwrap_or_else(|| config.sandbox_policy.clone()),
                            truncation_policy: config.truncation_policy,
                            max_turns: max_turns.or(config.max_turns),
                            max_history_tokens: config.max_history_tokens,
                            max_output_tokens: None,
                            reasoning_effort: None,
                            temperature: None,
                            sampling_defaults: None,
                            model_client: Arc::clone(&model_client),
                            runtime: runtime.clone(),
                            history: Arc::clone(&history),
                            approvals: Arc::clone(&approvals),
                            approval_broker: Arc::clone(&approval_broker),
                            plan_state: Arc::clone(&plan_state),
                            access_policy: None,
                            verification_shell_policy: None,
                            raw_output_recorder: None,
                            event_tx: event_tx.clone(),
                            cancel: cancel.clone(),
                            emit_turn_lifecycle: true,
                            emit_agent_messages: true,
                        };

                        let handle = tokio::spawn(async move {
                            let _ = run_turn(turn_params).await;
                        });
                        active_turn = Some(ActiveTurn { cancel, handle });
                    }
                    Op::BoostTurn {
                        items,
                        cwd,
                        profile,
                        approval_policy,
                        sandbox_policy,
                        model,
                        max_turns,
                    } => {
                        let _ = event_tx.send(Event {
                            id: sub.id.clone(),
                            msg: EventMsg::Warning {
                                message: format!(
                                    "Base Session does not run Heraclitus profile {profile:?}; executing as single-agent turn (use HeraclitusSession for Boost orchestration)."
                                ),
                            },
                        });
                        if let Some(prev) = active_turn.take() {
                            prev.cancel.cancel();
                            approval_broker.abort_all();
                            let _ = prev.handle.await;
                        }
                        let cancel = CancellationToken::new();
                        let turn_params = TurnParams {
                            submission_id: sub.id.clone(),
                            items,
                            cwd,
                            workspace_root: config.workspace_root.clone(),
                            role_tag: "default".to_string(),
                            scope_id: sub.id,
                            model: model.unwrap_or_else(|| config.model.clone()),
                            instructions: config.instructions.clone(),
                            approval_policy: approval_policy.unwrap_or(config.approval_policy),
                            sandbox_policy: sandbox_policy
                                .unwrap_or_else(|| config.sandbox_policy.clone()),
                            truncation_policy: config.truncation_policy,
                            max_turns: max_turns.or(config.max_turns),
                            max_history_tokens: config.max_history_tokens,
                            max_output_tokens: None,
                            reasoning_effort: None,
                            temperature: None,
                            sampling_defaults: None,
                            model_client: Arc::clone(&model_client),
                            runtime: runtime.clone(),
                            history: Arc::clone(&history),
                            approvals: Arc::clone(&approvals),
                            approval_broker: Arc::clone(&approval_broker),
                            plan_state: Arc::clone(&plan_state),
                            access_policy: None,
                            verification_shell_policy: None,
                            raw_output_recorder: None,
                            event_tx: event_tx.clone(),
                            cancel: cancel.clone(),
                            emit_turn_lifecycle: true,
                            emit_agent_messages: true,
                        };
                        let handle = tokio::spawn(async move {
                            let _ = run_turn(turn_params).await;
                        });
                        active_turn = Some(ActiveTurn { cancel, handle });
                    }
                    Op::WorkerControl { worker_id, action } => {
                        let _ = event_tx.send(Event {
                            id: sub.id,
                            msg: EventMsg::Warning {
                                message: format!(
                                    "WorkerControl ({action:?}) for '{worker_id}' requires HeraclitusSession"
                                ),
                            },
                        });
                    }
                    Op::Interrupt => {
                        if let Some(turn) = &active_turn {
                            turn.cancel.cancel();
                            approval_broker.abort_all();
                        }
                    }
                    Op::ExecApproval {
                        approval_id,
                        call_id,
                        decision,
                    } => {
                        let resolved = approval_broker.resolve_by_approval_or_call(
                            &approval_id,
                            &call_id,
                            decision,
                        );
                        if !resolved {
                            let _ = event_tx.send(Event {
                                id: sub.id,
                                msg: EventMsg::Warning {
                                    message: format!(
                                        "No pending approval found for approval_id '{approval_id}' / call_id '{call_id}'"
                                    ),
                                },
                            });
                        }
                    }
                    Op::Shutdown => {
                        if let Some(prev) = active_turn.take() {
                            prev.cancel.cancel();
                            approval_broker.abort_all();
                            let _ = prev.handle.await;
                        }
                        let _ = event_tx.send(Event {
                            id: sub.id,
                            msg: EventMsg::ShutdownComplete,
                        });
                        break;
                    }
                }
            }
            Some(_) = async {
                match &mut active_turn {
                    Some(turn) => Some((&mut turn.handle).await),
                    None => None,
                }
            }, if active_turn.is_some() => {
                active_turn = None;
            }
        }
    }
}
