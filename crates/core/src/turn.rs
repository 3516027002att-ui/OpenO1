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

    /// Called when `loop(action="continue", answer=...)` explicitly delivers a
    /// standalone answer that must survive collapse rules and later aborts.
    async fn on_delivered_answer(&self, _step: usize, _text: &str) {}

    /// Drains any pending user instructions that supersede a proposed
    /// `loop(action="finish")`, returning formatted user messages to append
    /// AFTER the `loop` tool output so call/output pairing remains intact.
    async fn take_pending_after_answer(&self, _step: usize) -> Vec<String> {
        Vec::new()
    }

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

#[derive(Default)]
struct LoopState {
    delivered_answers: Vec<String>,
    valid_delivery: bool,
}

impl LoopState {
    fn delivered_only(&self) -> Option<String> {
        (self.valid_delivery && !self.delivered_answers.is_empty())
            .then(|| self.delivered_answers.join("\n\n"))
    }

    fn combined_with(&self, tail: Option<&str>) -> Option<String> {
        let Some(prefix) = self.delivered_only() else {
            return tail.map(str::to_owned);
        };
        match tail.filter(|t| !t.trim().is_empty()) {
            Some(t) => Some(format!("{prefix}\n\n{t}")),
            None => Some(prefix),
        }
    }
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
    let mut loop_state = LoopState::default();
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
                last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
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
            let p0_item = h.p0_prompt_item(crate::MAX_P0_STATE_BYTES);
            let p0_tokens = p0_item
                .as_ref()
                .map_or(0, |item| crate::ContextManager::estimate_prompt_tokens(std::slice::from_ref(item)));
            let q_tokens = question_idx
                .and_then(|idx| h.items().get(idx))
                .map_or(0, |item| crate::ContextManager::estimate_prompt_tokens(std::slice::from_ref(item)));
            let reserved = p0_tokens.saturating_add(q_tokens);
            h.compact_if_needed_with_reserved(params.max_history_tokens, 12, reserved);
            let mut input = h.for_prompt();
            let mut insert_at = usize::from(h.compaction_view().is_some());
            if let Some(p0) = p0_item {
                input.insert(insert_at, p0);
                insert_at += 1;
            }
            if let (Some(idx), Some(view)) = (question_idx, h.compaction_view())
                && idx < view.compacted_through_idx
            {
                input.insert(insert_at, h.items()[idx].clone());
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

        let input_len_before_hooks = req.input.len();
        for hook in &hooks {
            hook.before_model_step(step, &mut req).await;
        }
        if req.input.len() > input_len_before_hooks
            && req.input[input_len_before_hooks..]
                .iter()
                .any(|item| matches!(item, ResponseItem::Message { role: Role::User, .. }))
        {
            // A newly injected user instruction supersedes any earlier delivered answer.
            loop_state.valid_delivery = false;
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
                last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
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

        let prefix_len_bytes = req.instructions.len();
        let prefix_hash = fnv1a_64(req.instructions.as_bytes());
        let tools_count = req.tools.len();
        let history_items = req.input.len();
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
                    last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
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
                    last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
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
        tracing::info!(
            target: "openo1.cache_telemetry",
            scope_id = %tool_ctx.scope_id,
            turn_id = %turn_id,
            step,
            model = %params.model,
            input_tokens = response.usage.input_tokens,
            output_tokens = response.usage.output_tokens,
            cached_input_tokens = ?response.usage.cached_input_tokens,
            cache_reported_input_tokens = response.usage.cache_reported_input_tokens,
            hit_rate = ?response.usage.cache_hit_rate(),
            coverage = ?response.usage.cache_coverage(),
            prefix_len_bytes,
            prefix_hash = %format_args!("{prefix_hash:016x}"),
            tools_count,
            history_items,
            "model step cache telemetry"
        );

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
        let loop_enabled = params
            .runtime
            .router()
            .handler(openo1_tools::handlers::LOOP_TOOL_NAME)
            .is_some()
            && step_ctx.permits_intent_tool(openo1_tools::handlers::LOOP_TOOL_NAME);
        let loop_count = if loop_enabled {
            tool_calls
                .iter()
                .filter(|c| c.name == openo1_tools::handlers::LOOP_TOOL_NAME)
                .count()
        } else {
            0
        };
        let has_loop = loop_count > 0;
        let has_non_loop = tool_calls.len() > loop_count;
        let is_loop_only = has_loop && !has_non_loop;

        if !unfinished || !tool_calls.is_empty() {
            if last_assistant_text.is_some() && !is_loop_only {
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
                last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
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
                    loop_state.valid_delivery = false;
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
            let final_message = loop_state.combined_with(last_assistant_text.as_deref());
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnComplete {
                    turn_id: turn_id.clone(),
                    last_agent_message: final_message.clone(),
                    usage: total_usage,
                    tool_calls_count,
                });
            }
            return TurnOutcome {
                completed: true,
                last_agent_message: final_message,
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: None,
            };
        }

        if !is_loop_only
            && let Some(ref msg) = last_assistant_text
        {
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
        let goal_was_pending = goal.as_ref().is_some_and(goal::Goal::pending);
        let mut delivered_answer_to_emit: Option<String> = None;
        let mut pending_after: Vec<String> = Vec::new();
        let mut loop_finished = false;
        let batch_results = if !has_loop {
            params
                .runtime
                .execute_batch(tool_calls, Arc::clone(&step_ctx))
                .await
        } else {
            let total = tool_calls.len();
            let mut loop_slots = Vec::with_capacity(loop_count);
            let mut other_indices = Vec::with_capacity(total.saturating_sub(loop_count));
            let mut other_calls = Vec::with_capacity(total.saturating_sub(loop_count));
            for (idx, call) in tool_calls.into_iter().enumerate() {
                if call.name == openo1_tools::handlers::LOOP_TOOL_NAME {
                    loop_slots.push((idx, call));
                } else {
                    other_indices.push(idx);
                    other_calls.push(call);
                }
            }
            let mut ordered: Vec<Option<(ToolCall, ToolResult)>> = vec![None; total];
            if !other_calls.is_empty() {
                let other_results = params
                    .runtime
                    .execute_batch(other_calls, Arc::clone(&step_ctx))
                    .await;
                for (idx, pair) in other_indices.into_iter().zip(other_results) {
                    ordered[idx] = Some(pair);
                }
            }
            let plan_still_pending = goal_was_pending
                || (goal.is_some()
                    && tool_ctx.plan_state.lock().await.as_ref().is_some_and(|p| {
                        p.plan
                            .iter()
                            .any(|item| item.status != openo1_protocol::StepStatus::Completed)
                    }));
            let access_err = step_ctx.access_policy.as_ref().and_then(|policy| {
                policy
                    .check_concurrency_access(
                        openo1_tools::handlers::LOOP_TOOL_NAME,
                        &openo1_tools::ConcurrencyDomain::InternalStateOnly,
                        false,
                        &step_ctx.cwd,
                    )
                    .err()
            });
            for (idx, call) in loop_slots {
                emit(EventMsg::ToolCallBegin {
                    call_id: call.call_id.clone(),
                    tool_name: call.name.clone(),
                    arguments_preview: String::new(),
                });
                let result = if params.cancel.is_cancelled() {
                    ToolResult::err("Tool call aborted: turn interrupted")
                } else if let Some(ref reason) = access_err {
                    ToolResult::err_with_blocker(
                        format!("Tool access denied by scope: {reason}"),
                        openo1_protocol::BlockerSource::PermissionPolicy,
                    )
                } else if loop_count > 1 {
                    ToolResult::err(
                        "Only one loop control call is allowed per batch; none were applied.",
                    )
                } else {
                    match openo1_tools::handlers::parse_loop_args(&call.payload) {
                        Err(msg) => ToolResult::err(msg),
                        Ok(parsed) => match parsed.action {
                            openo1_tools::handlers::LoopAction::Continue => {
                                if let Some(answer) = parsed.answer {
                                    if plan_still_pending {
                                        ToolResult::err(
                                            "Cannot deliver an answer while /goal plan has unfinished steps.",
                                        )
                                    } else if params.cancel.is_cancelled() {
                                        ToolResult::err("Turn cancelled before answer delivery.")
                                    } else {
                                        delivered_answer_to_emit = Some(answer);
                                        ToolResult::ok_with_metadata(
                                            "Answer delivered. Continuing.",
                                            serde_json::json!({
                                                "loop": { "action": "continue", "has_answer": true }
                                            }),
                                        )
                                    }
                                } else {
                                    ToolResult::ok_with_metadata(
                                        "Continuing.",
                                        serde_json::json!({
                                            "loop": { "action": "continue", "has_answer": false }
                                        }),
                                    )
                                }
                            }
                            openo1_tools::handlers::LoopAction::Finish => {
                                if has_non_loop {
                                    ToolResult::err(
                                        "Cannot call loop(action=\"finish\") in the same batch as other tool calls; wait for their results first.",
                                    )
                                } else if plan_still_pending {
                                    ToolResult::err(
                                        "Cannot call loop(action=\"finish\") while /goal plan has unfinished steps.",
                                    )
                                } else if !loop_state.valid_delivery
                                    || loop_state.delivered_answers.is_empty()
                                {
                                    ToolResult::err(
                                        "Cannot call loop(action=\"finish\") without a currently valid answer delivered via loop(action=\"continue\", answer=...) in this turn.",
                                    )
                                } else {
                                    for hook in &hooks {
                                        let items = hook.take_pending_after_answer(step).await;
                                        if !items.is_empty() {
                                            pending_after.extend(items);
                                        }
                                    }
                                    if !pending_after.is_empty() {
                                        loop_state.valid_delivery = false;
                                        if let Some(goal) = &mut goal {
                                            goal.reset_observation();
                                        }
                                        ToolResult::err(
                                            "New user instructions arrived; the previously delivered answer is no longer final. Address the new instructions before finishing.",
                                        )
                                    } else if params.cancel.is_cancelled() {
                                        ToolResult::err("Turn cancelled; finish was not applied.")
                                    } else {
                                        loop_finished = true;
                                        ToolResult::ok_with_metadata(
                                            "Loop finished.",
                                            serde_json::json!({
                                                "loop": { "action": "finish" }
                                            }),
                                        )
                                    }
                                }
                            }
                        },
                    }
                };
                emit(EventMsg::ToolCallEnd {
                    call_id: call.call_id.clone(),
                    tool_name: call.name.clone(),
                    success: result.success,
                    duration_ms: 0,
                    output_preview: result.content.clone(),
                    display_meta: None,
                });
                ordered[idx] = Some((call, result));
            }
            ordered.into_iter().flatten().collect()
        };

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

        // Emit explicitly delivered answers AFTER tool receipts so live stream order
        // matches persisted `metadata.timeline` order and stays atomic with the
        // `ToolResult::ok("Answer delivered. Continuing.")` receipt already emitted.
        if let Some(answer) = delivered_answer_to_emit {
            for hook in &hooks {
                hook.on_delivered_answer(step, &answer).await;
            }
            if params.emit_agent_messages {
                emit(EventMsg::AgentMessage {
                    message: answer.clone(),
                    role: Some(openo1_protocol::TimelineTextRole::Answer),
                });
            }
            loop_state.delivered_answers.push(answer);
            loop_state.valid_delivery = true;
        }

        {
            let mut history = params.history.lock().await;
            history.record_items(output_items);
            for msg in pending_after.iter() {
                history.record_item(ResponseItem::message(Role::User, msg.clone()));
            }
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
                last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
                reasoning_text: turn_reasoning.finish(),
                usage: total_usage,
                tool_calls_count,
                abort_reason: Some(TurnAbortReason::Interrupted),
            };
        }

        if !pending_after.is_empty() {
            for hook in &hooks {
                let _ = hook.should_stop_after_step(step).await;
            }
            continue 'steps;
        }

        if loop_finished {
            let mut continue_for_hook = false;
            for hook in &hooks {
                if hook.continue_after_answer(step).await {
                    continue_for_hook = true;
                }
            }
            if continue_for_hook {
                loop_state.valid_delivery = false;
                if let Some(goal) = &mut goal {
                    goal.reset_observation();
                }
                continue 'steps;
            }
            if !goal.as_ref().is_some_and(goal::Goal::pending) {
                let final_message = loop_state.delivered_only();
                if let Some(ref msg) = final_message {
                    // Align warm in-memory context (Chat branch_slot & Work checkpoint)
                    // with reloaded history, where the delivered answer is an Assistant message.
                    params
                        .history
                        .lock()
                        .await
                        .record_item(ResponseItem::message(Role::Assistant, msg.clone()));
                }
                if params.emit_turn_lifecycle {
                    emit(EventMsg::TurnComplete {
                        turn_id: turn_id.clone(),
                        last_agent_message: final_message.clone(),
                        usage: total_usage,
                        tool_calls_count,
                    });
                }
                return TurnOutcome {
                    completed: true,
                    last_agent_message: final_message,
                    reasoning_text: turn_reasoning.finish(),
                    usage: total_usage,
                    tool_calls_count,
                    abort_reason: None,
                };
            }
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
                    loop_state.valid_delivery = false;
                    if let Some(goal) = &mut goal {
                        goal.reset_observation();
                    }
                    continue 'steps;
                }
            }
            return stop_goal(stop, total_usage, tool_calls_count, turn_reasoning.finish()).await;
        }
        if early_stop && !goal.as_ref().is_some_and(goal::Goal::pending) {
            let final_message = loop_state.delivered_only().or(last_seen_assistant_text);
            if params.emit_turn_lifecycle {
                emit(EventMsg::TurnComplete {
                    turn_id: turn_id.clone(),
                    last_agent_message: final_message.clone(),
                    usage: total_usage,
                    tool_calls_count,
                });
            }
            return TurnOutcome {
                completed: true,
                last_agent_message: final_message,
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
        last_agent_message: loop_state.delivered_only().or(last_seen_assistant_text),
        reasoning_text: turn_reasoning.finish(),
        usage: total_usage,
        tool_calls_count,
        abort_reason: Some(TurnAbortReason::MaxTurnsReached),
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
