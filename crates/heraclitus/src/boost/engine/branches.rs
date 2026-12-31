//! A Pro execution round may need several batches before independent verification.
//! The graph advances only after ExecutionRound has accepted a whole batch.
use super::*;
use crate::boost::supervisor::WorkerStatus;
use crate::gates::{BranchGraph, uses_branch_plan};
use crate::types::{IndependentBranchSpec, WorkerReport};
use std::collections::HashMap;

#[cfg(test)]
#[path = "branch_tests.rs"]
mod tests;

/// Replanning and acknowledged workspace drift invalidate *all* current
/// results. Keep the historical reports and never reset the Work budget.
pub(super) fn invalidate_current_nodes(state: &SharedState, update: &mut ModuleResult) {
    invalidate_nodes_matching(state, update, |_| true);
}

fn invalidate_nodes_matching(
    state: &SharedState,
    update: &mut ModuleResult,
    mut should_invalidate: impl FnMut(&PlanNode) -> bool,
) {
    if !uses_branch_plan(state) {
        return;
    }
    let prefix = format!("r{}_", state.current_round);
    let Some(route) = state.active_route() else {
        return;
    };
    let nodes: Vec<_> = route
        .plan_nodes
        .iter()
        .filter(|node| {
            node.node_id.starts_with(&prefix)
                && matches!(
                    node.status,
                    PlanNodeStatus::Completed | PlanNodeStatus::Cancelled
                )
                && should_invalidate(node)
        })
        .map(|node| PlanNode {
            status: PlanNodeStatus::Skipped,
            ..node.clone()
        })
        .collect();
    if !nodes.is_empty() {
        update.state_patches.push(StatePatch::UpsertPlanNodes {
            route_id: route.route_id.clone(),
            nodes,
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SwarmBoundary {
    Workers,
    Review,
    Delivery,
}

/// Reuse accepted work outside the affected dependency closure. A late question
/// cannot rerun a cancelled leaf, and a new answer always needs fresh review.
pub(super) async fn revisit(
    team: &Arc<crate::swarm::Runtime>,
    state: &mut SharedState,
    rx: &mut Option<mpsc::UnboundedReceiver<WorkInjection>>,
    boundary: SwarmBoundary,
    seal: Option<&InjectionSeal>,
) -> bool {
    if let Some(rx) = rx {
        loop {
            while let Ok(inj) = rx.try_recv() {
                if inj.injection_id.as_ref().is_some_and(|id| state.consumed_injection_ids.contains(id)) {
                    continue;
                }
                let text = format_injection_text(&inj);
                team.enqueue(inj.target_worker_id.as_deref(), inj.injection_id, text);
            }
            if boundary != SwarmBoundary::Delivery || rx.is_closed() || !team.pending().is_empty() {
                break;
            }
            if let Some(seal) = seal {
                seal(rx);
            } else {
                rx.close();
            }
            if rx.is_closed() && rx.is_empty() {
                break;
            }
        }
    }
    let mut targets = team.followups().await;
    let review_only = boundary != SwarmBoundary::Workers && team.pending().contains("verifier");
    if targets.is_empty() && !review_only {
        return false;
    }
    let saved = state.swarm.as_mut().expect("active Swarm");
    if saved.followups >= state.profile.max_reorg_rounds {
        team.fail("Swarm 多次追问后仍有未处理的新要求，已停止自动重派。".into());
        return true;
    }
    if boundary == SwarmBoundary::Delivery {
        state.current_round = state.current_round.saturating_sub(1);
    }
    let mut update = ModuleResult::runtime("swarm_revisit");
    invalidate_nodes_matching(state, &mut update, |node| {
        node.status == PlanNodeStatus::Completed
            && crate::swarm::branch_name(&node.node_id).is_some_and(|name| targets.remove(name))
    });
    if !targets.is_empty() || state.apply_module_result(update).is_err() {
        team.fail("Swarm 收件人已停止或分工已失效，未将消息转发给其他成员。".into());
        return true;
    }
    state.swarm.as_mut().expect("active Swarm").followups += 1;
    begin_execution_round(state);
    state.round_guidance = Some("Revisit the new request or the updated prerequisite. Inspect current files first. Preserve prior work and do not repeat completed side effects. Submit a fresh report with current evidence.".into());
    true
}

/// A new user instruction must reach an executor, even if every worker had
/// finished just before interruption. Keep explicitly cancelled leaves out.
pub(super) fn apply_resume_guidance(
    state: &mut SharedState,
    guidance: &str,
) -> Result<(), ResumeError> {
    if !uses_branch_plan(state) || guidance.trim().is_empty() {
        return Ok(());
    }
    let plan = DelegationGate::evaluate(state).1;
    let all_done = match BranchQueue::new(state, &plan) {
        Ok(Some(queue)) => queue.graph.finished(),
        Ok(None) => has_single_completion(state, &plan, state.current_round),
        Err(_) => false,
    };
    // Pending workers will receive the new constraint directly. Do not
    // dispatch completed writers a second time just to relay guidance.
    if !all_done {
        return Ok(());
    }
    let mut update = ModuleResult::runtime("resume_guidance");
    invalidate_nodes_matching(state, &mut update, |node| {
        node.status == PlanNodeStatus::Completed
    });
    if !update.state_patches.is_empty() {
        state
            .apply_module_result(update)
            .map_err(|_| ResumeError::CheckpointChanged)?;
        state.round_guidance.get_or_insert_with(String::new).push_str(
            "\nCheck current files before following new guidance. Preserve completed changes unless explicitly superseded. Do not repeat previously applied operations.",
        );
    }
    Ok(())
}

/// A verification verdict covers exactly one set of accepted findings. Even
/// unchanged files do not make an earlier verdict valid for a new round.
pub(super) fn begin_execution_round(state: &mut SharedState) {
    let route_id = &state.active_route_id;
    for verdict in &mut state.verdicts {
        if verdict.route_id == *route_id && !verdict.stale {
            verdict.stale = true;
            verdict.stale_reason = Some("superseded by a new execution round".into());
        }
    }
    if let Some(route) = state.routes.get_mut(route_id)
        && route.status == RouteStatus::Verified
    {
        route.status = RouteStatus::Active;
    }
    state.final_candidate = None;
}

pub(super) struct BranchQueue {
    graph: BranchGraph,
    indices: HashMap<String, usize>,
    reports: Vec<Option<usize>>,
    width: usize,
}

fn node_id(round: usize, branch: &str) -> String {
    format!("r{round}_{branch}")
}

fn objective(text: &str) -> String {
    format!(
        "{text}\nSubmit your structured findings via `submit_worker_report` (with required `remaining_gaps`)."
    )
}

fn dependencies(round: usize, branch: &IndependentBranchSpec) -> Vec<String> {
    branch
        .depends_on
        .iter()
        .map(|id| node_id(round, id))
        .collect()
}

fn matches_report(report: &WorkerReport, route: &str, node: &str, role: WorkerArchetype) -> bool {
    report.route_id == route
        && report.node_id == node
        && report.archetype == role
        && report.worker_id == format!("w_{}_{node}", role.as_str())
        && !report.summary.trim().is_empty()
}

pub(super) fn requires_citation_sources(state: &SharedState) -> bool {
    state.is_boost() || state.is_swarm()
        || (uses_branch_plan(state)
            && state.goal.verification_mode == VerificationMode::CitationAndEvidence)
}

// Older checkpoints cannot prove which dispatch actually generated a read.
// Re-run such investigation nodes, never guess from reused worker IDs.
fn has_sources(state: &SharedState, report: &WorkerReport) -> bool {
    !requires_citation_sources(state) || state.pro_report_sources.contains_key(&report.report_id)
}

/// Historical reports are retained as evidence. Only the current publication
/// for each completed node is input to verification and final synthesis.
pub(super) fn current_reports<'a>(state: &'a SharedState, route: &str) -> Vec<&'a WorkerReport> {
    if state.is_boost() {
        return state
            .specialist_report()
            .filter(|r| r.route_id == route)
            .into_iter()
            .collect();
    }
    if !uses_branch_plan(state) {
        return state
            .reports
            .iter()
            .filter(|r| r.route_id == route)
            .collect();
    }
    let round = if state.phase == OrchestrationPhase::Synthesis {
        state.current_round.saturating_sub(1)
    } else {
        state.current_round
    };
    let prefix = format!("r{round}_");
    let mut completed: HashMap<_, _> = state
        .routes
        .get(route)
        .into_iter()
        .flat_map(|route| &route.plan_nodes)
        .filter(|node| {
            node.status == PlanNodeStatus::Completed && node.node_id.starts_with(&prefix)
        })
        .map(|node| (node.node_id.as_str(), node.assigned_archetype))
        .collect();
    let mut reports = Vec::with_capacity(completed.len());
    for report in state.reports.iter().rev() {
        if completed.is_empty() {
            break;
        }
        if let Some(&role) = completed.get(report.node_id.as_str())
            && matches_report(report, route, &report.node_id, role)
        {
            completed.remove(report.node_id.as_str());
            reports.push(report);
        }
    }
    reports.reverse();
    reports
}

impl BranchQueue {
    /// Persist the same dependency closure we accepted in memory. Otherwise
    /// a second crash after rerunning a stale parent could revive its old child.
    fn invalidate_stale_nodes(&self, state: &mut SharedState) -> Result<(), String> {
        let mut update = ModuleResult::runtime("restore_pro_branches");
        invalidate_nodes_matching(state, &mut update, |node| {
            !self
                .indices
                .get(&node.node_id)
                .is_some_and(|&id| self.graph.is_finished(id))
        });
        if !update.state_patches.is_empty() {
            state
                .apply_module_result(update)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn new(state: &SharedState, plan: &DelegationPlan) -> Result<Option<Self>, String> {
        Self::restore_round(state, plan, state.current_round)
    }

    fn restore_round(
        state: &SharedState,
        plan: &DelegationPlan,
        round: usize,
    ) -> Result<Option<Self>, String> {
        if state.is_boost() {
            return Ok(None);
        }
        let map = state.problem_map.as_ref().ok_or("缺少执行计划。")?;
        let branches = &map.independent_branches;
        if !uses_branch_plan(state) || branches.is_empty() {
            return Ok(None);
        }
        let mut graph = BranchGraph::checked(map)?;
        let mut width = match plan {
            DelegationPlan::SingleWorker { .. } => 1,
            DelegationPlan::FanOut { max_parallel, .. } => *max_parallel,
        }
        .min(state.profile.max_parallel_workers)
        .max(1);
        // Keep a second read-only peer ready even at cap 1. An actual model
        // or tool step must acquire the shared gate, which a parked peer yields.
        if state.is_swarm() && width == 1 && branches.iter().all(|b| b.archetype != WorkerArchetype::Implementer) {
            width = 2;
        }
        let indices: HashMap<_, _> = branches
            .iter()
            .enumerate()
            .map(|(index, branch)| (node_id(round, &branch.branch_id), index))
            .collect();
        let route = state.active_route().ok_or("缺少当前执行路线。")?;
        let mut reports = vec![None; branches.len()];
        for (index, report) in state.reports.iter().enumerate() {
            if let Some(&id) = indices.get(&report.node_id)
                && matches_report(
                    report,
                    &route.route_id,
                    &report.node_id,
                    branches[id].archetype,
                )
            {
                reports[id] = has_sources(state, report).then_some(index);
            }
        }
        let mut accepted = vec![None; branches.len()];
        let mut cancelled = vec![false; branches.len()];
        for node in &route.plan_nodes {
            let Some(&id) = indices.get(&node.node_id) else {
                continue;
            };
            let branch = &branches[id];
            if node.assigned_archetype == branch.archetype
                && node.description == objective(&branch.objective)
                && node.depends_on == dependencies(round, branch)
                && node.target_paths
                    == scope_for_archetype(branch.archetype, &branch.target_paths).writable_paths
            {
                match node.status {
                    PlanNodeStatus::Completed => accepted[id] = reports[id],
                    PlanNodeStatus::Cancelled => cancelled[id] = true,
                    _ => {}
                }
            }
        }
        graph.restore(&mut accepted, &cancelled)?;
        Ok(Some(Self {
            graph,
            indices,
            reports: accepted,
            width,
        }))
    }

    pub(super) fn depends_on(&self, state: &SharedState, node: &str) -> Vec<String> {
        let branch = &state
            .problem_map
            .as_ref()
            .expect("validated branch plan")
            .independent_branches[self.indices[node]];
        dependencies(state.current_round, branch)
    }

    fn accept(
        &mut self,
        state: &SharedState,
        dispatched: &[usize],
        first_report: usize,
        cancelled: impl Fn(&str) -> bool,
    ) -> Result<(), (TurnAbortReason, String)> {
        let branches = &state
            .problem_map
            .as_ref()
            .expect("validated branch plan")
            .independent_branches;
        for (index, report) in state.reports.iter().enumerate().skip(first_report) {
            if let Some(&id) = self.indices.get(&report.node_id)
                && matches_report(
                    report,
                    &state.active_route_id,
                    &report.node_id,
                    branches[id].archetype,
                )
            {
                self.reports[id] = Some(index);
            }
        }
        for &id in dispatched {
            let completed = self.reports[id].is_some();
            if !completed {
                let branch = &branches[id];
                let worker = format!(
                    "w_{}_{}",
                    branch.archetype.as_str(),
                    node_id(state.current_round, &branch.branch_id)
                );
                if !cancelled(&worker) {
                    return Err((
                        TurnAbortReason::VerificationFailed,
                        format!("分支 {} 缺少本批次接纳的执行报告。", branch.branch_id),
                    ));
                }
            }
            self.graph.finish(id, completed).map_err(|message| {
                (
                    if completed {
                        TurnAbortReason::VerificationFailed
                    } else {
                        TurnAbortReason::Interrupted
                    },
                    message,
                )
            })?;
        }
        Ok(())
    }
}

/// current_round advances after reorganization. A restart during synthesis
/// must not replay the preceding verified graph or spend its budget again.
pub(super) fn can_resume_synthesis(state: &SharedState) -> bool {
    let Some(previous) = state.current_round.checked_sub(1) else {
        return false;
    };
    if !uses_branch_plan(state)
        || state.round_guidance.is_some()
        || !matches!(
            state.phase,
            OrchestrationPhase::Reorganization
                | OrchestrationPhase::Synthesis
                | OrchestrationPhase::Aborted
        )
        || !TerminationGate::evaluate_readiness(state).passed
    {
        return false;
    }
    let prefix = format!("r{}_", state.current_round);
    if state.active_route().is_none_or(|route| {
        route
            .plan_nodes
            .iter()
            .any(|node| node.node_id.starts_with(&prefix))
    }) {
        return false;
    }
    let plan = DelegationGate::evaluate(state).1;
    match BranchQueue::restore_round(state, &plan, previous) {
        Ok(Some(queue)) => queue.graph.finished() && queue.reports.iter().any(Option::is_some),
        Ok(None) => has_single_completion(state, &plan, previous),
        Err(_) => false,
    }
}

/// A justified empty branch list delegates the actual goal to one worker.
/// Verify the same identity and assignment invariants as for declared nodes.
fn has_single_completion(state: &SharedState, plan: &DelegationPlan, round: usize) -> bool {
    let DelegationPlan::SingleWorker { archetype, .. } = plan else {
        return false;
    };
    let Some(route) = state.active_route() else {
        return false;
    };
    let id = node_id(round, "single");
    route.plan_nodes.iter().any(|node| {
        node.node_id == id
            && node.status == PlanNodeStatus::Completed
            && node.assigned_archetype == *archetype
            && node.description == objective(&state.goal.raw_prompt)
            && node.depends_on.is_empty()
            && node.target_paths == scope_for_archetype(*archetype, &[]).writable_paths
    }) && state
        .reports
        .iter()
        .rev()
        .find(|report| matches_report(report, &route.route_id, &id, *archetype))
        .is_some_and(|report| has_sources(state, report))
}

fn packet(
    state: &SharedState,
    plan: &DelegationPlan,
    queue: Option<&BranchQueue>,
    index: usize,
    capabilities: &CapabilityRegistry,
    policy: &CapabilityPolicy,
) -> WorkPacket {
    let round = state.current_round;
    let branch = state
        .problem_map
        .as_ref()
        .filter(|_| !state.is_boost())
        .and_then(|map| map.independent_branches.get(index));
    let (node_id, archetype, context_brief) = if let (Some(queue), Some(branch)) = (queue, branch) {
        let node = node_id(round, &branch.branch_id);
        let mut brief = format!("Branch '{}': {}", branch.title, branch.objective);
        for dependency in &branch.depends_on {
            let parent = queue.indices[&node_id(round, dependency)];
            if let Some(report) = queue.reports[parent] {
                let report = &state.reports[report];
                brief.push_str(&format!(
                    "\nPrerequisite {dependency} (report {}): {}",
                    report.report_id, report.summary
                ));
            }
        }
        (node, branch.archetype, brief)
    } else {
        let role = match plan {
            DelegationPlan::SingleWorker { archetype, .. } => *archetype,
            DelegationPlan::FanOut { .. } => branch.expect("fan-out has a branch").archetype,
        };
        (
            node_id(round, "single"),
            role,
            format!("Single-worker execution round {}", round + 1),
        )
    };
    let mut tool_scope =
        scope_for_archetype(archetype, branch.map_or(&[], |b| b.target_paths.as_slice()));
    tool_scope.extend_with_capabilities(capabilities, policy, CapabilityExecutionTier::WorkBoost);
    WorkPacket {
        packet_id: format!("pkt_{node_id}"),
        run_id: state.run_id.clone(),
        route_id: state.active_route_id.clone(),
        node_id,
        archetype,
        objective: if state.is_boost() {
            specialist::task(state)
        } else {
            objective(branch.map_or(&state.goal.raw_prompt, |b| &b.objective))
        },
        // Specialist repair notes are already in the user task. Publishing
        // them as developer constraints would duplicate untrusted content.
        constraints: if state.is_boost() {
            vec![]
        } else {
            state.round_guidance.iter().cloned().collect()
        },
        tool_scope,
        budget_slice: BudgetSlice {
            max_tokens: 24_000,
            max_tool_calls: 12,
            max_steps: state.profile.default_worker_step_limit,
        },
        spawn_policy: if let Some(session) = &state.boost
            && !session.history.items.is_empty()
        {
            SpawnPolicy::ContinueSameWorker {
                worker_id: session.worker_id.clone(),
            }
        } else {
            SpawnPolicyEngine::decide(archetype, &state.active_route_id, None)
        },
        context_brief: if state.is_boost() {
            specialist::instructions(state)
        } else {
            context_brief
        },
        required_receipts: true,
    }
}

type BatchFailure = (TurnAbortReason, String);

fn reserve_batch(
    state: &mut SharedState,
    packets: Vec<WorkPacket>,
) -> Result<Vec<(String, WorkPacket)>, BatchFailure> {
    let mut reserved: Vec<(String, WorkPacket)> = Vec::with_capacity(packets.len());
    for mut packet in packets {
        let slice = &mut packet.budget_slice;
        slice.max_tokens = slice
            .max_tokens
            .min(state.budget.available_tokens_for(packet.archetype));
        slice.max_tool_calls = slice
            .max_tool_calls
            .min(state.budget.available_tool_calls_for(packet.archetype));
        if slice.max_tokens == 0 || slice.max_tool_calls == 0 {
            // Earlier reservations are temporary. Reconsider the unreserved
            // suffix after the workers have committed their actual usage.
            break;
        }
        let id = format!("res_{}", packet.packet_id);
        if let Err(error) = state.budget.reserve(
            id.clone(),
            packet.archetype,
            slice.max_tokens,
            slice.max_tool_calls,
        ) {
            for (previous, _) in &reserved {
                let _ = state.budget.release(previous);
            }
            return Err((
                TurnAbortReason::Error,
                format!("无法预约本批执行预算。{error}"),
            ));
        }
        reserved.push((id, packet));
    }
    if reserved.is_empty() {
        let message = "执行预算不足，剩余分支尚未完成，已保留独立验证预算。";
        state.budget.exhaustion_events.push(message.into());
        return Err((TurnAbortReason::BudgetExhausted, message.into()));
    }
    Ok(reserved)
}

impl<F: Fn(EventMsg)> merge::ExecutionRound<'_, F> {
    fn stop_batch(&self, (reason, message): BatchFailure) -> RunStop {
        (self.emit)(EventMsg::Error { message });
        reason.into()
    }

    pub(super) async fn execute_batches(
        &mut self,
        plan: &DelegationPlan,
        capabilities: &CapabilityRegistry,
        checkpoints: &Option<CheckpointStore>,
    ) -> Result<(), RunStop> {
        let mut queue = BranchQueue::new(self.state, plan)
            .map_err(|message| self.stop_batch((TurnAbortReason::VerificationFailed, message)))?;
        if let Some(queue) = &queue {
            queue
                .invalidate_stale_nodes(self.state)
                .map_err(|message| {
                    self.stop_batch((TurnAbortReason::VerificationFailed, message))
                })?;
        }
        loop {
            if self.cancel.is_cancelled() {
                return Err(TurnAbortReason::Interrupted.into());
            }
            if uses_branch_plan(self.state) || self.state.is_boost() {
                self.state.budget.elapsed_wall_ms = self
                    .state
                    .budget
                    .elapsed_wall_ms
                    .saturating_add(elapsed_wall_delta(self.started, self.state));
                if self.state.budget.is_wall_time_exhausted() {
                    self.state
                        .budget
                        .exhaustion_events
                        .push("execution exceeded wall-time budget".into());
                    return Err(TurnAbortReason::BudgetExhausted.into());
                }
            }
            let mut ready = if let Some(queue) = &queue {
                if queue.graph.finished() {
                    return Ok(());
                }
                queue.graph.ready().take(queue.width).collect::<Vec<_>>()
            } else {
                if uses_branch_plan(self.state)
                    && has_single_completion(self.state, plan, self.state.current_round)
                {
                    return Ok(());
                }
                vec![0]
            };
            if ready.is_empty() {
                return Err(self.stop_batch((
                    TurnAbortReason::VerificationFailed,
                    "尚有未完成分支，但没有可派发的任务。".into(),
                )));
            }
            let packets = ready
                .iter()
                .map(|&index| {
                    packet(
                        self.state,
                        plan,
                        queue.as_ref(),
                        index,
                        capabilities,
                        &self.config.capability_policy,
                    )
                })
                .collect();
            let reserved =
                reserve_batch(self.state, packets).map_err(|failure| self.stop_batch(failure))?;
            ready.truncate(reserved.len());
            let first_report = self.state.reports.len();
            self.execute(reserved, queue.as_ref()).await?;
            if let Some(queue) = &mut queue {
                queue
                    .accept(self.state, &ready, first_report, |worker| {
                        self.supervisor
                            .inspect(worker)
                            .is_some_and(|snapshot| snapshot.status == WorkerStatus::Cancelled)
                    })
                    .map_err(|failure| self.stop_batch(failure))?;
                if let Some(team) = &self.supervisor.swarm {
                    team.accept(&self.state.reports[first_report..]).await
                        .map_err(|error| self.stop_batch((TurnAbortReason::Error, error)))?;
                }
            } else if self.state.is_boost() {
                let report = self.state.reports.get(first_report).ok_or_else(|| {
                    self.stop_batch((
                        TurnAbortReason::VerificationFailed,
                        "专员未提交本轮报告。".into(),
                    ))
                })?;
                if let Some(session) = self.state.boost.as_mut() {
                    session.report_id = Some(report.report_id.clone());
                    session.gaps.clone_from(&report.remaining_gaps);
                }
            } else if !uses_branch_plan(self.state) {
                return Ok(());
            }
            let (wf_u, wf_c) = self.supervisor.take_workflow_usage();
            *self.usage += wf_u;
            *self.calls += wf_c;
            if let Some(parent) = self.wf_parent_usage {
                *parent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = *self.usage;
            }
            self.state.accumulated_usage = *self.usage;
            self.state.accumulated_tool_calls = *self.calls;
            save_orchestrated_checkpoint(checkpoints, self.state, self.injections);
            if queue.is_none() {
                return Ok(());
            }
        }
    }
}
