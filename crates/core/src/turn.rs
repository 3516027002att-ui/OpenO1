use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::Event;
use openo1_protocol::EventMsg;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::ToolOutputPayload;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::TurnAbortReason;
use openo1_protocol::UpdatePlanArgs;
use openo1_protocol::UserInputItem;
use openo1_tools::RawOutputRecorder;
use openo1_tools::SessionApprovals;
use openo1_tools::ToolAccessPolicy;
use openo1_tools::ToolCall;
use openo1_tools::ToolCallRuntime;
use openo1_tools::ToolContext;
use openo1_tools::ToolPayload;
use openo1_tools::ToolResult;
use openo1_tools::VerificationShellPolicy;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::approval::ApprovalBroker;
use crate::approval::ChannelEventEmitter;
use crate::history::ContextManager;
use crate::model::DeltaCallback;
use crate::model::ModelClient;
use crate::model::ModelError;
use crate::model::ModelRequest;
use crate::model::ModelResponse;

#[async_trait]
pub trait TurnHook: Send + Sync {
    /// Optional synchronous hook called once before the turn loop starts to enrich `ToolContext`
    /// (e.g., `capability_policy`, `resource_priority`, `work_id`/`chat_id`, `binary_artifact_writer`,
    /// `daemon_loopback_port`) without changing `TurnParams` struct shape.
    fn configure_tool_context(&self, _ctx: &mut ToolContext) {}

    async fn before_model_step(&self, _step: usize, _req: &mut ModelRequest) {}

    async fn on_model_response(&self, _step: usize, _resp: &ModelResponse) {}

    /// Called for every tool call + result. If this returns `Some(footer)`, the runtime
    /// appends `\n{footer}` to the model-visible tool output (e.g. `[runtime_receipt_id: rcpt_...]`).
    async fn on_tool_result(
        &self,
        _step: usize,
        _call: &ToolCall,
        _result: &ToolResult,
    ) -> Option<String> {
        None
    }

    /// The host may reject an entire proposed batch before any tool side effects.
    fn permits_batch(&self, _usage: TokenUsage, _proposed_total_calls: usize) -> bool {
        true
    }

    async fn should_stop_after_step(&self, _step: usize) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub completed: bool,
    pub last_agent_message: Option<String>,
    pub usage: TokenUsage,
    pub tool_calls_count: usize,
    pub abort_reason: Option<TurnAbortReason>,
}

pub struct TurnParams {
    pub submission_id: String,
    pub items: Vec<UserInputItem>,
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub role_tag: String,
    pub scope_id: String,
    pub model: String,
    pub instructions: String,
    pub approval_policy: ApprovalPolicy,
    pub sandbox_policy: SandboxPolicy,
    pub truncation_policy: TruncationPolicy,
    pub max_turns: usize,
    pub max_history_tokens: usize,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
    pub model_client: Arc<dyn ModelClient>,
    pub runtime: ToolCallRuntime,
    pub history: Arc<Mutex<ContextManager>>,
    pub approvals: Arc<SessionApprovals>,
    pub approval_broker: Arc<ApprovalBroker>,
    pub plan_state: Arc<Mutex<Option<UpdatePlanArgs>>>,
    pub access_policy: Option<Arc<dyn ToolAccessPolicy>>,
    pub verification_shell_policy: Option<Arc<VerificationShellPolicy>>,
    pub raw_output_recorder: Option<Arc<dyn RawOutputRecorder>>,
    pub event_tx: mpsc::UnboundedSender<Event>,
    pub cancel: CancellationToken,
    pub emit_turn_lifecycle: bool,
    pub emit_agent_messages: bool,
}

pub async fn run_turn(params: TurnParams) -> TurnOutcome {
    run_turn_with_hooks(params, Vec::new()).await
}

pub async fn run_turn_with_hooks(params: TurnParams, hooks: Vec<Arc<dyn TurnHook>>) -> TurnOutcome {
    let turn_id = params.submission_id.clone();
    let emit = |msg: EventMsg| {
        let _ = params.event_tx.send(Event {
            id: turn_id.clone(),
            msg,
        });
    };

    if params.emit_turn_lifecycle {
        emit(EventMsg::TurnStarted {
            turn_id: turn_id.clone(),
        });
    }

    let user_text = params
        .items
        .iter()
        .map(|UserInputItem::Text { text }| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if !user_text.is_empty() {
        params
            .history
            .lock()
            .await
            .record_item(ResponseItem::message(Role::User, user_text));
    }

    let event_emitter = ChannelEventEmitter::new(turn_id.clone(), params.event_tx.clone());
    let mut tool_ctx = ToolContext::new(params.cwd, params.workspace_root);
    tool_ctx.role_tag = params.role_tag;
    tool_ctx.scope_id = params.scope_id;
    tool_ctx.approval_policy = params.approval_policy;
    tool_ctx.capability_policy = match &params.sandbox_policy {
        SandboxPolicy::ReadOnly => openo1_protocol::CapabilityPolicy::for_read_only(),
        SandboxPolicy::WorkspaceWrite { .. } => openo1_protocol::CapabilityPolicy::for_restricted(),
        SandboxPolicy::DangerFullAccess => openo1_protocol::CapabilityPolicy::for_full_access(),
    };
    tool_ctx.sandbox_policy = params.sandbox_policy;
    tool_ctx.truncation_policy = params.truncation_policy;
    tool_ctx.approvals = params.approvals;
    tool_ctx.approval_requester = params.approval_broker;
    tool_ctx.event_emitter = event_emitter;
    tool_ctx.plan_state = params.plan_state;
    tool_ctx.workspace_locks = Arc::clone(params.runtime.lock_manager());
    tool_ctx.access_policy = params.access_policy;
    tool_ctx.verification_shell_policy = params.verification_shell_policy;
    tool_ctx.raw_output_recorder = params.raw_output_recorder;
    tool_ctx.cancel_token = params.cancel.clone();
    for hook in &hooks {
        hook.configure_tool_context(&mut tool_ctx);
    }
    let tool_ctx = Arc::new(tool_ctx);

    let mut total_usage = TokenUsage::default();
    let mut tool_calls_count = 0usize;
    let mut last_seen_assistant_text: Option<String> = None;
    let max_turns = params.max_turns.max(1);

    for step in 0..max_turns {
        if params.cancel.is_cancelled() {
            params.history.lock().await.ensure_call_outputs_paired();
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnAborted {
                    turn_id: turn_id.clone(),
                    reason: TurnAbortReason::Interrupted,
                });
            }
            return TurnOutcome {
                completed: false,
                last_agent_message: last_seen_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        let input_snapshot = {
            let mut h = params.history.lock().await;
            h.ensure_call_outputs_paired();
            h.compact_if_needed(params.max_history_tokens, 12);
            h.for_prompt()
        };

        let mut req = ModelRequest {
            model: params.model.clone(),
            instructions: params.instructions.clone(),
            input: input_snapshot,
            tools: params.runtime.router().specs(),
            parallel_tool_calls: true,
            max_output_tokens: params.max_output_tokens,
            reasoning_effort: params.reasoning_effort,
            temperature: params.temperature,
        };

        for hook in &hooks {
            hook.before_model_step(step, &mut req).await;
        }

        if params.cancel.is_cancelled() {
            params.history.lock().await.ensure_call_outputs_paired();
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnAborted {
                    turn_id: turn_id.clone(),
                    reason: TurnAbortReason::Interrupted,
                });
            }
            return TurnOutcome {
                completed: false,
                last_agent_message: last_seen_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        let (on_delta, on_reasoning_delta): (Option<DeltaCallback>, Option<DeltaCallback>) =
            if params.emit_agent_messages {
                let delta_tx = params.event_tx.clone();
                let delta_id = turn_id.clone();
                let content_cb: DeltaCallback = Arc::new(move |delta: String| {
                    let _ = delta_tx.send(Event {
                        id: delta_id.clone(),
                        msg: EventMsg::AgentMessageDelta { delta },
                    });
                });
                let reasoning_tx = params.event_tx.clone();
                let reasoning_id = turn_id.clone();
                let reasoning_cb: DeltaCallback = Arc::new(move |delta: String| {
                    let _ = reasoning_tx.send(Event {
                        id: reasoning_id.clone(),
                        msg: EventMsg::AgentReasoningDelta { delta },
                    });
                });
                (Some(content_cb), Some(reasoning_cb))
            } else {
                (None, None)
            };

        let response = match params
            .model_client
            .generate_with_reasoning(req, on_delta, on_reasoning_delta, params.cancel.clone())
            .await
        {
            Ok(resp) => resp,
            Err(ModelError::Cancelled) => {
                params.history.lock().await.ensure_call_outputs_paired();
                if params.emit_turn_lifecycle {
                    emit(EventMsg::TurnAborted {
                        turn_id: turn_id.clone(),
                        reason: TurnAbortReason::Interrupted,
                    });
                }
                return TurnOutcome {
                    completed: false,
                    last_agent_message: last_seen_assistant_text,
                    usage: total_usage,
                    tool_calls_count,
                    abort_reason: Some(TurnAbortReason::Interrupted),
                };
            }
            Err(err) => {
                emit(EventMsg::Error {
                    message: err.to_string(),
                });
                if params.emit_turn_lifecycle {
                    emit(EventMsg::TurnAborted {
                        turn_id: turn_id.clone(),
                        reason: TurnAbortReason::Error,
                    });
                }
                return TurnOutcome {
                    completed: false,
                    last_agent_message: last_seen_assistant_text,
                    usage: total_usage,
                    tool_calls_count,
                    abort_reason: Some(TurnAbortReason::Error),
                };
            }
        };

        for hook in &hooks {
            hook.on_model_response(step, &response).await;
        }

        total_usage += response.usage;
        emit(EventMsg::TokenCount(response.usage));

        let mut tool_calls = Vec::new();
        let mut last_assistant_text: Option<String> = None;

        for item in &response.items {
            if let Some(text) = item.message_text()
                && !text.is_empty()
            {
                last_assistant_text = Some(text);
            }
            if let Some(call) = params.runtime.router().build_tool_call(item) {
                tool_calls.push(call);
            }
        }
        if last_assistant_text.is_some() {
            last_seen_assistant_text = last_assistant_text.clone();
        }

        params
            .history
            .lock()
            .await
            .record_items(response.items.clone());

        if hooks.iter().any(|hook| {
            !hook.permits_batch(
                total_usage,
                tool_calls_count.saturating_add(tool_calls.len()),
            )
        }) {
            params.history.lock().await.ensure_call_outputs_paired();
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnAborted {
                    turn_id: turn_id.clone(),
                    reason: TurnAbortReason::BudgetExhausted,
                });
            }
            return TurnOutcome {
                completed: false,
                last_agent_message: last_seen_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::BudgetExhausted),
            };
        }

        if tool_calls.is_empty() {
            if params.emit_agent_messages
                && let Some(ref msg) = last_assistant_text
            {
                emit(EventMsg::AgentMessage {
                    message: msg.clone(),
                });
            }
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnComplete {
                    turn_id: turn_id.clone(),
                    last_agent_message: last_assistant_text.clone(),
                    usage: total_usage,
                    tool_calls_count,
                });
            }
            return TurnOutcome {
                completed: true,
                last_agent_message: last_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: None,
            };
        }

        if params.emit_agent_messages
            && let Some(ref msg) = last_assistant_text
        {
            emit(EventMsg::AgentMessage {
                message: msg.clone(),
            });
        }

        tool_calls_count += tool_calls.len();
        let batch_results = params
            .runtime
            .execute_batch(tool_calls, Arc::clone(&tool_ctx))
            .await;

        let mut output_items = Vec::with_capacity(batch_results.len());
        for (call, result) in batch_results {
            let mut visible_content = result.content.clone();
            for hook in &hooks {
                if let Some(footer) = hook.on_tool_result(step, &call, &result).await
                    && !footer.trim().is_empty()
                {
                    if !visible_content.is_empty() && !visible_content.ends_with('\n') {
                        visible_content.push('\n');
                    }
                    visible_content.push_str(&footer);
                }
            }
            let payload = ToolOutputPayload::with_attachments(
                visible_content,
                Some(result.success),
                result.attachments,
            );
            let item = match call.payload {
                ToolPayload::Custom { .. } => ResponseItem::CustomToolCallOutput {
                    call_id: call.call_id,
                    output: payload,
                },
                ToolPayload::Function { .. } => ResponseItem::FunctionCallOutput {
                    call_id: call.call_id,
                    output: payload,
                },
            };
            output_items.push(item);
        }

        {
            let mut h = params.history.lock().await;
            h.record_items(output_items);
            h.ensure_call_outputs_paired();
        }

        if params.cancel.is_cancelled() {
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnAborted {
                    turn_id: turn_id.clone(),
                    reason: TurnAbortReason::Interrupted,
                });
            }
            return TurnOutcome {
                completed: false,
                last_agent_message: last_seen_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        let mut early_stop = false;
        for hook in &hooks {
            if hook.should_stop_after_step(step).await {
                early_stop = true;
            }
        }
        if early_stop {
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnComplete {
                    turn_id: turn_id.clone(),
                    last_agent_message: last_seen_assistant_text.clone(),
                    usage: total_usage,
                    tool_calls_count,
                });
            }
            return TurnOutcome {
                completed: true,
                last_agent_message: last_seen_assistant_text,
                usage: total_usage,
                tool_calls_count,
                abort_reason: None,
            };
        }
    }

    if params.emit_turn_lifecycle {
        emit(EventMsg::TurnAborted {
            turn_id: turn_id.clone(),
            reason: TurnAbortReason::MaxTurnsReached,
        });
    }
    TurnOutcome {
        completed: false,
        last_agent_message: last_seen_assistant_text,
        usage: total_usage,
        tool_calls_count,
        abort_reason: Some(TurnAbortReason::MaxTurnsReached),
    }
}
