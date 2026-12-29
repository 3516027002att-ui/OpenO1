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
use openo1_protocol::WorkIntent;
use openo1_protocol::event::REASONING_DISPLAY_BYTES;
use openo1_protocol::reasoning::SamplingDefaults;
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

mod goal;

#[cfg(test)]
mod tests;

#[async_trait]
pub trait TurnHook: Send + Sync {
    /// Only an explicit host selection on the current turn enables a command.
    fn work_intent(&self) -> Option<WorkIntent> {
        None
    }

    /// Uses the same pinned generation as the request and its tool batch.
    fn on_permission_epoch(&self, _epoch: u64) {}

    /// Interactive sessions need the current question even when a very long
    /// tool exchange pushes it behind the active history boundary.
    fn retain_current_question(&self) -> bool {
        false
    }

    /// Optional synchronous hook called once before the turn loop starts to enrich `ToolContext`
    /// (e.g., `capability_policy`, `resource_priority`, `work_id`/`chat_id`, `binary_artifact_writer`,
    /// `daemon_loopback_port`) without changing `TurnParams` struct shape.
    fn configure_tool_context(&self, _ctx: &mut ToolContext) {}

    async fn before_model_step(&self, _step: usize, _req: &mut ModelRequest) {}

    async fn on_model_response(&self, _step: usize, _resp: &ModelResponse) {}

    /// Called only when a step's assistant text is actually accepted into the
    /// turn (never on rejected `/goal` drafts before continuation).
    async fn on_accepted_step_text(&self, _step: usize, _text: &str) {}

    /// An orchestration host can hold the final response's display delta
    /// until it accepts the answer. Ordinary workers have no such receiver.
    fn deferred_reasoning(&self) -> Option<DeltaCallback> {
        None
    }

    /// Classify provider failures without retaining the provider response body.
    fn on_model_error(&self, _error: &ModelError) {}

    /// A host may have received a new user instruction while the model was
    /// preparing its final answer. Any continuation uses the same turn budget.
    async fn continue_after_answer(&self, _step: usize) -> bool {
        false
    }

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
    pub reasoning_text: Option<String>,
    pub usage: TokenUsage,
    pub tool_calls_count: usize,
    pub abort_reason: Option<TurnAbortReason>,
}

/// Bounded UTF-8-safe accumulator for public display reasoning text.
#[derive(Default)]
struct ReasoningAccumulator {
    text: String,
    truncated: bool,
}

impl ReasoningAccumulator {
    fn push_delta(&mut self, delta: &str) {
        if self.truncated || delta.is_empty() {
            return;
        }
        let room = REASONING_DISPLAY_BYTES.saturating_sub(self.text.len());
        if room == 0 {
            self.truncated = true;
            return;
        }
        let take = delta.floor_char_boundary(room.min(delta.len()));
        if take < delta.len() {
            self.truncated = true;
        }
        if take > 0 {
            self.text.push_str(&delta[..take]);
        }
    }

    fn take_visible(&mut self) -> Option<String> {
        let taken = std::mem::take(&mut self.text);
        self.truncated = false;
        (!taken.trim().is_empty()).then_some(taken)
    }

    fn append_step(&mut self, step_text: &str) {
        if self.truncated || step_text.trim().is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.push_delta("\n\n");
        }
        self.push_delta(step_text);
    }

    fn finish(self) -> Option<String> {
        (!self.text.trim().is_empty()).then_some(self.text)
    }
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
    /// Only an explicitly requested step budget stops the loop by count.
    pub max_turns: Option<usize>,
    pub max_history_tokens: usize,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
    pub sampling_defaults: Option<SamplingDefaults>,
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
    if tool_ctx.skill_registry.is_none() {
        tool_ctx.skill_registry = Some(openo1_tools::SkillRegistry::for_workspace(Some(
            &tool_ctx.workspace_root,
        )));
    }
    tool_ctx.work_intent = hooks.iter().find_map(|hook| hook.work_intent());
    let mut goal = (tool_ctx.work_intent == Some(WorkIntent::Goal)).then(goal::Goal::default);
    if let Some(goal) = &mut goal
        && let Some(plan) = tool_ctx.plan_state.lock().await.as_ref()
    {
        // A resumed goal can be steered out of a previous blocker. It still
        // needs an updated plan before declaring the remaining work finished.
        let _ = goal.observe(&[], Some(plan));
    }
    let session_scope = Arc::<str>::from(tool_ctx.scope_id.as_str());
    let tool_ctx = Arc::new(tool_ctx);

    let mut total_usage = TokenUsage::default();
    let mut tool_calls_count = 0usize;
    let mut last_seen_assistant_text: Option<String> = None;
    let mut turn_reasoning = ReasoningAccumulator::default();
    let stop_goal = async |(reason, message): goal::Stop, usage, tool_calls_count, reasoning_text| {
        // Keep a warm Chat context or a resumed checkpoint aligned with the
        // visible stop summary, never a premature model answer.
        params.history.lock().await.record_item(ResponseItem::message(Role::Assistant, message.clone()));
        emit(EventMsg::Error { message: message.clone() });
        if params.emit_turn_lifecycle {
            emit(EventMsg::TurnAborted { turn_id: turn_id.clone(), reason });
        }
        TurnOutcome {
            completed: false,
            last_agent_message: Some(message),
            reasoning_text,
            usage,
            tool_calls_count,
            abort_reason: Some(reason),
        }
    };
    let retain_question = hooks.iter().any(|h| h.retain_current_question());
    // Imported / recovered histories can be incomplete. Locally dispatched
    // batches always produce one result per slot, including cancelled jobs.
    let question_idx = {
        let mut history = params.history.lock().await;
        history.ensure_call_outputs_paired();
        if retain_question {
            history.items().iter().rposition(|item| {
                matches!(item, ResponseItem::Message { role: Role::User, .. })
            })
        } else {
            None
        }
    };

    'steps: for step in 0usize.. {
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
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        if params.max_turns.is_some_and(|limit| step >= limit) {
            break;
        }
        let input_snapshot = {
            let mut h = params.history.lock().await;
            h.compact_if_needed(params.max_history_tokens, 12);
            let mut input = h.for_prompt();
            if let (Some(idx), Some(view)) = (question_idx, h.compaction_view())
                && idx < view.compacted_through_idx
            {
                input.insert(1, h.items()[idx].clone());
            }
            input
        };

        // Bind the tools shown to this model step and every call it produces
        // to one permission generation, even across a long streaming response.
        let step_ctx = tool_ctx.permission_snapshot();
        for hook in &hooks {
            hook.on_permission_epoch(step_ctx.permission_epoch());
        }
        let mut req = ModelRequest {
            session_scope: Some(Arc::clone(&session_scope)),
            model: params.model.clone(),
            instructions: params.instructions.clone(),
            input: input_snapshot,
            tools: params.runtime.router().specs_for_context(&step_ctx),
            parallel_tool_calls: true,
            max_output_tokens: params.max_output_tokens,
            reasoning_effort: params.reasoning_effort,
            temperature: params.temperature,
            sampling_defaults: params.sampling_defaults,
        };

        for hook in &hooks {
            hook.before_model_step(step, &mut req).await;
        }
        step_ctx.append_permission_guidance(&mut req.instructions);
        if step_ctx.work_intent == Some(WorkIntent::Plan) {
            // A host may have extended the catalog in before_model_step.
            req.tools.retain(|spec| step_ctx.permits_intent_tool(spec.name()));
            req.instructions.push_str("\n\n## /plan\nInvestigate using read-only tools. Ask the user only for missing decisions that change the plan. Deliver a concrete plan with assumptions, ordered steps and verification. Do not execute the plan, change files, run commands, delegate work or modify memory.");
        }
        if let Some(goal) = &goal {
            goal.append_guidance(&mut req.instructions);
        }
        let unfinished = goal.as_ref().is_some_and(goal::Goal::pending);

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
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        let step_reasoning = Arc::new(std::sync::Mutex::new(ReasoningAccumulator::default()));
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
                let reasoning_buf = Arc::clone(&step_reasoning);
                let reasoning_cb: DeltaCallback = Arc::new(move |delta: String| {
                    reasoning_buf
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_delta(&delta);
                    let _ = reasoning_tx.send(Event {
                        id: reasoning_id.clone(),
                        msg: EventMsg::AgentReasoningDelta { delta },
                    });
                });
                // Don't stream a premature final answer into the Chat before
                // the current plan permits delivery. Tool-step messages still
                // arrive as AgentMessage once the complete batch is known.
                ((!unfinished).then_some(content_cb), Some(reasoning_cb))
            } else {
                (None, hooks.iter().find_map(|hook| hook.deferred_reasoning()))
            };

        let response = match params
            .model_client
            .generate_with_reasoning(req, on_delta, on_reasoning_delta, params.cancel.clone())
            .await
            .and_then(|response| {
                response.validate_output()?;
                Ok(response)
            })
        {
            Ok(resp) => resp,
            Err(ModelError::Cancelled) => {
                if let Some(text) = step_reasoning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_visible()
                {
                    turn_reasoning.append_step(&text);
                    if params.emit_agent_messages {
                        emit(EventMsg::AgentReasoning { text });
                    }
                }
                if params.emit_turn_lifecycle {
                    emit(EventMsg::TurnAborted {
                        turn_id: turn_id.clone(),
                        reason: TurnAbortReason::Interrupted,
                    });
                }
                return TurnOutcome {
                    completed: false,
                    last_agent_message: last_seen_assistant_text,
                    reasoning_text: turn_reasoning.finish(),
                    usage: total_usage,
                    tool_calls_count,
                    abort_reason: Some(TurnAbortReason::Interrupted),
                };
            }
            Err(err) => {
                if let Some(text) = step_reasoning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_visible()
                {
                    turn_reasoning.append_step(&text);
                    if params.emit_agent_messages {
                        emit(EventMsg::AgentReasoning { text });
                    }
                }
                for hook in &hooks {
                    hook.on_model_error(&err);
                }
                emit(EventMsg::Error {
                    message: err.user_message().to_owned(),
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
                    reasoning_text: turn_reasoning.finish(),
                    usage: total_usage,
                    tool_calls_count,
                    abort_reason: Some(TurnAbortReason::Error),
                };
            }
        };

        if let Some(text) = step_reasoning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_visible()
        {
            turn_reasoning.append_step(&text);
            if params.emit_agent_messages {
                emit(EventMsg::AgentReasoning { text });
            }
        }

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
                match last_assistant_text.as_mut() {
                    Some(prev) if !text.trim().is_empty() && !prev.trim().is_empty() => {
                        prev.push_str("\n\n");
                        prev.push_str(&text);
                    }
                    _ => {
                        last_assistant_text = Some(text);
                    }
                }
            }
            if let Some(call) = params.runtime.router().build_tool_call(item) {
                tool_calls.push(call);
            }
        }
        if !unfinished || !tool_calls.is_empty() {
            if last_assistant_text.is_some() {
                last_seen_assistant_text = last_assistant_text.clone();
            }
            params.history.lock().await.record_items(response.items);
        }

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
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::BudgetExhausted),
            };
        }

        if tool_calls.is_empty() {
            if params.cancel.is_cancelled() {
                continue 'steps;
            }
            let stop = if let Some(goal) = goal.as_mut().filter(|g| g.pending()) {
                let Some(stop) = goal.no_progress() else {
                    continue 'steps;
                };
                Some(stop)
            } else {
                None
            };
            for hook in &hooks {
                if hook.continue_after_answer(step).await {
                    if let Some(goal) = &mut goal {
                        goal.reset_observation();
                    }
                    continue 'steps;
                }
            }
            if let Some(stop) = stop {
                return stop_goal(stop, total_usage, tool_calls_count, turn_reasoning.finish()).await;
            }
            if let Some(ref msg) = last_assistant_text {
                for hook in &hooks {
                    hook.on_accepted_step_text(step, msg).await;
                }
                if params.emit_agent_messages {
                    emit(EventMsg::AgentMessage {
                        message: msg.clone(),
                        role: None,
                    });
                }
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
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: None,
            };
        }

        if let Some(ref msg) = last_assistant_text {
            for hook in &hooks {
                hook.on_accepted_step_text(step, msg).await;
            }
            if params.emit_agent_messages {
                emit(EventMsg::AgentMessage {
                    message: msg.clone(),
                    role: None,
                });
            }
        }

        tool_calls_count = tool_calls_count.saturating_add(tool_calls.len());
        let batch_results = params
            .runtime
            .execute_batch(tool_calls, step_ctx)
            .await;

        // Observe authoritative state before receipt hooks add unique IDs,
        // then pair every call and persist the step before any goal stop.
        let goal_stop = if let Some(goal) = &mut goal {
            let plan = if batch_results.iter().any(|(call, result)| {
                call.name == "update_plan" && result.success
            }) {
                Some(tool_ctx.plan_state.lock().await)
            } else {
                None
            };
            goal.observe(&batch_results, plan.as_deref().and_then(Option::as_ref))
        } else {
            None
        };

        let mut output_items = Vec::with_capacity(batch_results.len());
        for (call, mut result) in batch_results {
            if let Some(ref valid_ids) = tool_ctx.valid_receipt_ids
                && let Ok(mut set) = valid_ids.write()
            {
                // Record failed call/artifact IDs too so `emit_milestone(status="blocked")`
                // can cite the real failing tool observation as evidence.
                set.insert(call.call_id.clone());
                if let Some(art_ref) = result
                    .metadata
                    .get("raw_artifact_ref")
                    .and_then(serde_json::Value::as_str)
                {
                    set.insert(art_ref.to_owned());
                }
                if result.success
                    && let Some(work_id) = result
                        .metadata
                        .get("work_id")
                        .and_then(serde_json::Value::as_str)
                {
                    set.insert(work_id.to_owned());
                }
            }
            let mut footers = String::new();
            for hook in &hooks {
                if let Some(footer) = hook.on_tool_result(step, &call, &result).await
                    && !footer.trim().is_empty()
                {
                    let previous = if footers.is_empty() { &result.content } else { &footers };
                    if !previous.is_empty() && !previous.ends_with('\n') {
                        footers.push('\n');
                    }
                    footers.push_str(&footer);
                }
            }
            result.content.push_str(&footers);
            let payload = ToolOutputPayload::with_attachments(
                result.content,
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

        params.history.lock().await.record_items(output_items);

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
                reasoning_text: turn_reasoning.finish(),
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
        if let Some(stop) = goal_stop {
            for hook in &hooks {
                if hook.continue_after_answer(step).await {
                    if let Some(goal) = &mut goal {
                        goal.reset_observation();
                    }
                    continue 'steps;
                }
            }
            return stop_goal(stop, total_usage, tool_calls_count, turn_reasoning.finish()).await;
        }
        if early_stop && !goal.as_ref().is_some_and(goal::Goal::pending) {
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
                reasoning_text: turn_reasoning.finish(),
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
        reasoning_text: turn_reasoning.finish(),
        usage: total_usage,
        tool_calls_count,
        abort_reason: Some(TurnAbortReason::MaxTurnsReached),
    }
}
