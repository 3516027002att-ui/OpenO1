use std::sync::Arc;

use tokio::task::JoinSet;

use crate::context::ToolContext;
use crate::locks::ResourceCoordinator;
use crate::locks::WorkspaceLockManager;
use crate::router::ToolRouter;
use crate::spec::ToolCall;
use crate::spec::ToolResult;

/// Upper bound for concurrently executing calls in one model-emitted batch.
///
/// Capability-specific coordinators still enforce their own limits. This bound
/// prevents a very large model batch from creating an unbounded Tokio task set.
const MAX_IN_FLIGHT_TOOL_CALLS: usize = 32;

#[derive(Clone)]
pub struct ToolCallRuntime {
    router: Arc<ToolRouter>,
    lock_manager: Arc<WorkspaceLockManager>,
}

impl ToolCallRuntime {
    pub fn new(router: Arc<ToolRouter>) -> Self {
        Self {
            router,
            lock_manager: Arc::new(WorkspaceLockManager::new()),
        }
    }

    pub fn with_lock_manager(
        router: Arc<ToolRouter>,
        lock_manager: Arc<WorkspaceLockManager>,
    ) -> Self {
        Self {
            router,
            lock_manager,
        }
    }

    pub fn with_coordinator(
        router: Arc<ToolRouter>,
        coordinator: Arc<ResourceCoordinator>,
    ) -> Self {
        Self {
            router,
            lock_manager: Arc::new(WorkspaceLockManager::from_coordinator(coordinator)),
        }
    }

    pub fn router(&self) -> &Arc<ToolRouter> {
        &self.router
    }

    pub fn lock_manager(&self) -> &Arc<WorkspaceLockManager> {
        &self.lock_manager
    }

    pub fn coordinator(&self) -> &Arc<ResourceCoordinator> {
        self.lock_manager.coordinator()
    }

    /// Executes a batch of tool calls concurrently across Tokio worker threads via `JoinSet`,
    /// preserving non-blocking approval-before-lock across sibling calls while returning results
    /// in exact deterministic original `call_idx` order (preserving LLM Prefix Cache stability).
    pub async fn execute_batch(
        &self,
        calls: Vec<ToolCall>,
        context: Arc<ToolContext>,
    ) -> Vec<(ToolCall, ToolResult)> {
        if calls.is_empty() {
            return Vec::new();
        }

        let mut shared_ctx = context.permission_snapshot();
        let shared = Arc::make_mut(&mut shared_ctx);
        shared.workspace_locks = Arc::clone(&self.lock_manager);
        // Concurrent replacements of the same goal plan cannot be ordered
        // by task completion. Reject the conflict and keep the existing plan.
        let goal = shared.work_intent == Some(openo1_protocol::WorkIntent::Goal);
        let plan_count = if goal {
            calls.iter().filter(|c| c.name == "update_plan").count()
        } else {
            0
        };
        let terminal = |name: &str| {
            matches!(
                name,
                "submit_worker_report" | "submit_problem_map" | "submit_verification_verdict"
            )
        };
        let withhold_submission = goal
            && calls.iter().any(|c| terminal(&c.name))
            && (plan_count != 0
                || shared.plan_state.lock().await.as_ref().is_some_and(|plan| {
                    plan.plan
                        .iter()
                        .any(|step| step.status != openo1_protocol::StepStatus::Completed)
                }));

        let total = calls.len();
        let fallback_calls = calls.clone();
        let mut join_set: JoinSet<(usize, ToolCall, ToolResult)> = JoinSet::new();
        let mut calls_iter = calls.into_iter().enumerate();
        let mut in_flight = 0usize;

        let spawn_one = |join_set: &mut JoinSet<(usize, ToolCall, ToolResult)>,
                         idx: usize,
                         call: ToolCall| {
            let router = Arc::clone(&self.router);
            let ctx = Arc::clone(&shared_ctx);
            join_set.spawn(async move {
                    if ctx.cancel_token.is_cancelled() {
                        return (
                            idx,
                            call,
                            ToolResult::err("Tool call aborted: turn interrupted"),
                        );
                    }
                    if plan_count > 1 && call.name == "update_plan" {
                        return (
                            idx,
                            call,
                            ToolResult::err("Send a single update_plan per batch. Conflicting plan updates were not applied."),
                        );
                    }
                    if withhold_submission && terminal(&call.name) {
                        return (
                            idx,
                            call,
                            ToolResult::err("Finish all plan steps before submitting a report. Submit in a separate batch after the plan update succeeds."),
                        );
                    }
                    let result = router.dispatch(call.clone(), ctx).await;
                    (idx, call, result)
                });
        };

        while in_flight < MAX_IN_FLIGHT_TOOL_CALLS {
            let Some((idx, call)) = calls_iter.next() else {
                break;
            };
            spawn_one(&mut join_set, idx, call);
            in_flight += 1;
        }

        let mut ordered_slots: Vec<Option<(ToolCall, ToolResult)>> = vec![None; total];
        while let Some(joined) = join_set.join_next().await {
            in_flight = in_flight.saturating_sub(1);
            if let Ok((idx, call, result)) = joined
                && idx < ordered_slots.len()
            {
                ordered_slots[idx] = Some((call, result));
            }

            if let Some((idx, call)) = calls_iter.next() {
                spawn_one(&mut join_set, idx, call);
                in_flight += 1;
            }
        }

        ordered_slots
            .into_iter()
            .zip(fallback_calls)
            .map(|(slot, fallback_call)| {
                slot.unwrap_or_else(|| {
                    (
                        fallback_call,
                        ToolResult::err("Fatal error: tool execution task panicked or aborted"),
                    )
                })
            })
            .collect()
    }
}
