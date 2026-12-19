use super::*;
use crate::tree::PendingReasoningChain;
use crate::{
    BudgetSlice, DelegationPlan, ModuleResult, SharedState, SpawnPolicyEngine, WorkPacket,
};
use openo1_protocol::SandboxPolicy;

/// A projection of the current frontier, never an independently running task.
pub(crate) struct WorkflowJob {
    pub call: String,
    pub stage: String,
    pub role: RoleDefinition,
    pub nested: bool,
    pub dependencies: Vec<String>,
    pub packet: WorkPacket,
}

/// Holds only this group's proposals. Workspace publication may refresh the
/// route fingerprint, but it cannot advance the workflow or reasoning tree.
pub(crate) struct PendingWorkflowGroup {
    results: Vec<ModuleResult>,
    steps: Vec<WorkflowEvent>,
    chain: PendingReasoningChain,
}

impl PendingWorkflowGroup {
    pub(crate) fn commit(self, state: &mut SharedState) -> Result<(), String> {
        // Revalidate worker invariants against the published workspace. After
        // that atomic batch succeeds, no fallible transition remains.
        state
            .apply_module_results(self.results)
            .map_err(|e| e.to_string())?;
        self.chain.commit(state.reasoning_tree_mut());
        for step in self.steps {
            step.apply(&mut state.workflow_invocations);
        }
        Ok(())
    }
}

impl WorkflowInvocation {
    pub(super) fn enabled(&self, cond: &Condition) -> bool {
        match cond {
            Condition::Always => true,
            Condition::HasGaps(s) => self.result(s).is_some_and(|v| !v.remaining_gaps.is_empty()),
            Condition::NoGaps(s) => self.result(s).is_some_and(|v| v.remaining_gaps.is_empty()),
            Condition::Passed(s) => self.result(s).and_then(|v| v.passed) == Some(true),
            Condition::Failed(s) => self.result(s).and_then(|v| v.passed) == Some(false),
            Condition::InputHasGaps(s) => !self.inputs[s].remaining_gaps.is_empty(),
            Condition::InputEquals { input, value } => self.inputs[input].summary == *value,
        }
    }

    pub(super) fn bind(
        &self,
        s: &WorkflowStage,
    ) -> Result<BTreeMap<String, WorkflowOutput>, String> {
        s.inputs
            .iter()
            .map(|(name, source)| {
                let value = match source {
                    InputBinding::Input(key) => self.inputs.get(key).cloned(),
                    InputBinding::Feedback(key) => {
                        self.result(&s.id).or_else(|| self.inputs.get(key)).cloned()
                    }
                    InputBinding::Stage(id) => self.result(id).cloned(),
                    InputBinding::FirstAvailable(ids) => {
                        ids.iter().find_map(|id| self.result(id)).cloned()
                    }
                    InputBinding::Literal(text) => Some(WorkflowOutput::text(text.clone())),
                }
                .ok_or_else(|| {
                    format!("{}.{}: missing binding for {name}", self.workflow.id, s.id)
                })?;
                Ok((name.clone(), value))
            })
            .collect()
    }

    pub(super) fn dependencies(&self, s: &WorkflowStage) -> Vec<String> {
        if let Some(last) = self.last(&s.id) {
            return last.node_ids.clone();
        }
        if s.depends_on.is_empty() {
            return self.predecessors.clone();
        }
        s.depends_on
            .iter()
            .filter_map(|id| self.last(id))
            .flat_map(|step| step.node_ids.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

impl WorkflowStage {
    pub(super) fn scope_in(&self, parent: &ToolAccessScope) -> ToolAccessScope {
        self.scope
            .as_ref()
            .map_or_else(|| parent.clone(), |s| intersect_scope(parent, s))
    }

    pub(super) fn finished(&self, output: Option<&WorkflowOutput>) -> bool {
        match (&self.repeat, output) {
            (Some(r), Some(value)) => match r.until {
                ExitCondition::NoGaps => value.remaining_gaps.is_empty(),
                ExitCondition::Passed => value.passed == Some(true),
            },
            _ => true,
        }
    }

    fn prepare_record(
        &self,
        call: &WorkflowInvocation,
        node_ids: Vec<String>,
        output: Option<WorkflowOutput>,
    ) -> (StageRecord, Option<String>) {
        let iteration = call.last(&self.id).map_or(1, |s| s.iteration + 1);
        let finished = self.finished(output.as_ref());
        let limit = (!finished
            && self
                .repeat
                .as_ref()
                .is_some_and(|r| iteration >= r.max_iterations))
        .then(|| {
            format!(
                "{}.{}: iteration limit reached without satisfying exit condition",
                call.id, self.id
            )
        });
        let record = StageRecord {
            stage: self.id.clone(),
            role: output.as_ref().and(self.role.clone()),
            iteration,
            node_ids,
            output,
            finished,
        };
        (record, limit)
    }
}

impl WorkflowRuntime {
    pub(super) fn entry_scope(&self, sandbox: &SandboxPolicy) -> ToolAccessScope {
        let mut ceiling = ToolAccessScope::for_implementer(vec![]);
        ceiling
            .allowed_tools
            .extend(ToolAccessScope::tier0_read_only().allowed_tools);
        ceiling
            .allowed_tools
            .extend(ToolAccessScope::for_verifier(true).allowed_tools);
        ceiling.allow_verification_shell = true;
        if matches!(sandbox, SandboxPolicy::ReadOnly) {
            ceiling.read_only_only = true;
            ceiling.allowed_tools.remove("apply_patch");
        }
        self.scope
            .as_ref()
            .map_or_else(|| ceiling.clone(), |s| intersect_scope(&ceiling, s))
    }

    pub(crate) fn start(
        &self,
        state: &mut SharedState,
        sandbox: &SandboxPolicy,
    ) -> Result<String, String> {
        let scope = self.entry_scope(sandbox);
        let id = format!("wf_{}", state.workflow_invocations.len() + 1);
        let invocation = WorkflowInvocation {
            id: id.clone(),
            workflow: self.entry.clone(),
            route_id: state.active_route_id.clone(),
            parent_id: None,
            parent_stage: None,
            depth: 1,
            iteration: 1,
            scope,
            inputs: self
                .inputs
                .iter()
                .map(|(k, v)| (k.clone(), WorkflowOutput::text(v.clone())))
                .collect(),
            predecessors: vec![],
            steps: vec![],
            status: WorkflowStatus::Running,
            output: None,
            reason: None,
        };
        WorkflowEvent::Start {
            invocation: Box::new(invocation),
        }
        .submit(state)?;
        if let Some(checkpoint) = &mut state.workflow_checkpoint {
            checkpoint.current_root = Some(id.clone());
            checkpoint.accepted_workspace_fingerprint = None;
        }
        Ok(id)
    }

    pub(crate) fn record(
        &self,
        state: &mut SharedState,
        id: &str,
        stage: &str,
        node_ids: Vec<String>,
        output: Option<WorkflowOutput>,
    ) -> Result<(), String> {
        let call = &state.workflow_invocations[id];
        let def = self.workflows.resolve(&call.workflow)?;
        let stage = def
            .stages
            .iter()
            .find(|s| s.id == stage)
            .ok_or("unknown stage")?;
        let (record, limit) = stage.prepare_record(call, node_ids, output);
        WorkflowEvent::Step {
            id: id.to_string(),
            record,
        }
        .submit(state)?;
        limit.map_or(Ok(()), Err)
    }

    /// Reduce only structural transitions. A role always returns to the host for
    /// delegation, budget reservation, lease acquisition and actual execution.
    pub(crate) fn next_batch(
        &self,
        state: &mut SharedState,
        root: &str,
        plan: &DelegationPlan,
        guidance: Option<&str>,
    ) -> Result<Vec<WorkflowJob>, String> {
        let width = match plan {
            DelegationPlan::SingleWorker { .. } => 1,
            DelegationPlan::FanOut { max_parallel, .. } => *max_parallel,
        };
        loop {
            if state.workflow_invocations[root].status == WorkflowStatus::Completed {
                return Ok(vec![]);
            }
            let mut jobs = Vec::new();
            let active: Vec<_> = state
                .workflow_invocations
                .values()
                .filter(|c| c.status == WorkflowStatus::Running)
                .map(|c| c.id.clone())
                .collect();
            let mut changed = false;
            let mut used = state
                .workflow_invocations
                .values()
                .map(|c| {
                    c.steps.len()
                        + usize::from(c.parent_id.is_some() && c.status == WorkflowStatus::Running)
                })
                .sum::<usize>();
            for id in active {
                let call = state.workflow_invocations[&id].clone();
                let def = self.workflows.resolve(&call.workflow)?;
                let done = |s: &str| call.last(s).is_some_and(|r| r.finished);
                if def.stages.iter().all(|s| done(&s.id)) {
                    let output =
                        WorkflowOutput::combine(def.outputs.iter().filter_map(|s| call.result(s)))?;
                    WorkflowEvent::Finish {
                        id: id.clone(),
                        output: output.clone(),
                    }
                    .submit(state)?;
                    if let (Some(parent), Some(stage)) = (call.parent_id, call.parent_stage) {
                        let nodes = call
                            .steps
                            .into_iter()
                            .flat_map(|s| s.node_ids)
                            .collect::<BTreeSet<_>>();
                        self.record(
                            state,
                            &parent,
                            &stage,
                            nodes.into_iter().collect(),
                            Some(output),
                        )?;
                    }
                    changed = true;
                    continue;
                }
                for stage in &def.stages {
                    if done(&stage.id) || !stage.depends_on.iter().all(|s| done(s)) {
                        continue;
                    }
                    let iteration = call.last(&stage.id).map_or(1, |s| s.iteration + 1);
                    if stage.invoke.is_some()
                        && state.workflow_invocations.values().any(|child| {
                            child.parent_id.as_ref() == Some(&id)
                                && child.parent_stage.as_ref() == Some(&stage.id)
                                && child.iteration == iteration
                        })
                    {
                        continue;
                    }
                    used += 1;
                    if used > self.limits.max_steps {
                        return Err("workflow step limit exhausted".into());
                    }
                    let dependencies = call.dependencies(stage);
                    if !call.enabled(&stage.when) {
                        self.record(state, &id, &stage.id, dependencies, None)?;
                        changed = true;
                        continue;
                    }
                    let inputs = call.bind(stage)?;
                    let scope = stage.scope_in(&call.scope);
                    if let Some(key) = &stage.invoke {
                        if call.depth >= self.limits.max_depth {
                            return Err(format!("{}: recursion depth limit reached", stage.id));
                        }
                        let child = WorkflowInvocation {
                            id: format!("wf_{}", state.workflow_invocations.len() + 1),
                            workflow: key.clone(),
                            route_id: call.route_id.clone(),
                            parent_id: Some(id.clone()),
                            parent_stage: Some(stage.id.clone()),
                            depth: call.depth + 1,
                            iteration,
                            scope,
                            inputs,
                            predecessors: dependencies,
                            steps: vec![],
                            status: WorkflowStatus::Running,
                            output: None,
                            reason: None,
                        };
                        WorkflowEvent::Start {
                            invocation: Box::new(child),
                        }
                        .submit(state)?;
                        changed = true;
                        continue;
                    }
                    let role = self
                        .roles
                        .get(stage.role.as_deref().unwrap_or_default())
                        .ok_or("unlinked role")?;
                    // Local verification never races another stage's mutations.
                    if role.output == OutputContract::Verdict && !jobs.is_empty() {
                        return Ok(jobs);
                    }
                    let mut tool_scope = role.effective_scope(&scope);
                    let terminal = match role.output {
                        OutputContract::Report => Some("submit_worker_report"),
                        OutputContract::ProblemMap => Some("submit_problem_map"),
                        OutputContract::Verdict => Some("submit_verification_verdict"),
                        OutputContract::Summary => None,
                    };
                    tool_scope
                        .allowed_tools
                        .retain(|t| !t.starts_with("submit_") || Some(t.as_str()) == terminal);
                    if let Some(tool) = terminal
                        && !tool_scope.allowed_tools.contains(tool)
                    {
                        return Err(format!("{}: scope excludes required {tool}", stage.id));
                    }
                    if tool_scope.read_only_only {
                        tool_scope.allowed_tools.remove("apply_patch");
                    }
                    let nested = call.parent_id.is_some();
                    let mut constraints = vec![format!("Role {}: {}", role.id, role.prompt)];
                    if let Some(tool) = terminal {
                        constraints.push(format!("Output contract: call {tool} exactly once."));
                    } else {
                        constraints.push("Output contract: return a non-empty text summary of the supplied inputs. This is not final acceptance.".into());
                    }
                    if role.output == OutputContract::Verdict {
                        let fp = &state
                            .active_route()
                            .ok_or("no active route")?
                            .latest_workspace_fingerprint;
                        constraints.push(format!(
                            "Local verification only. verified_workspace_fingerprint='{fp}'"
                        ));
                    }
                    if !nested && let Some(g) = guidance {
                        constraints.push(g.into());
                    }
                    let node_id = format!("{id}_{}_{iteration}", stage.id);
                    let packet = WorkPacket {
                        packet_id: format!("pkt_{node_id}"),
                        run_id: state.run_id.clone(),
                        route_id: call.route_id.clone(),
                        node_id,
                        archetype: role.archetype,
                        objective: if stage.objective.is_empty() {
                            format!("{}: {}", def.id, stage.id)
                        } else {
                            stage.objective.clone()
                        },
                        constraints,
                        tool_scope,
                        budget_slice: BudgetSlice {
                            max_tokens: 24000,
                            max_tool_calls: 12,
                            max_steps: state.profile.default_worker_step_limit,
                        },
                        spawn_policy: SpawnPolicyEngine::decide(
                            role.archetype,
                            &call.route_id,
                            None,
                        ),
                        context_brief: serde_json::to_string(&inputs).map_err(|e| e.to_string())?,
                        required_receipts: true,
                    };
                    jobs.push(WorkflowJob {
                        call: id.clone(),
                        stage: stage.id.clone(),
                        nested,
                        role: role.clone(),
                        dependencies,
                        packet,
                    });
                    if jobs.len() >= width || role.output == OutputContract::Verdict {
                        return Ok(jobs);
                    }
                }
            }
            if !jobs.is_empty() {
                return Ok(jobs);
            }
            if !changed {
                return Err("workflow has no ready stage".into());
            }
        }
    }

    /// Validate every leaf before the host attributes snapshot changes or
    /// publishes isolated writes. Group order is dispatch order, never arrival
    /// order, and sibling proposals cannot satisfy one another's references.
    pub(crate) fn prepare_group(
        &self,
        state: &mut SharedState,
        proposals: Vec<(&WorkflowJob, WorkflowOutput, Option<ModuleResult>)>,
    ) -> Result<PendingWorkflowGroup, String> {
        state
            .validate_module_results(
                proposals
                    .iter()
                    .filter_map(|(_, _, result)| result.as_ref()),
            )
            .map_err(|e| e.to_string())?;
        let mut results = Vec::with_capacity(proposals.len());
        let mut steps = Vec::with_capacity(proposals.len());
        let mut limits = Vec::with_capacity(proposals.len());
        for (job, output, result) in proposals {
            let call = state
                .workflow_invocations
                .get(&job.call)
                .ok_or("unknown invocation")?;
            let stage = self
                .workflows
                .resolve(&call.workflow)?
                .stages
                .iter()
                .find(|s| s.id == job.stage)
                .ok_or("unknown stage")?;
            let (record, limit) =
                stage.prepare_record(call, vec![job.packet.node_id.clone()], Some(output));
            if call.id != job.call
                || stage.role.as_ref() != Some(&job.role.id)
                || self.roles.get(&job.role.id) != Some(&job.role)
                || job.packet.node_id != format!("{}_{}_{}", call.id, stage.id, record.iteration)
                || !call.enabled(&stage.when)
                || !stage
                    .depends_on
                    .iter()
                    .all(|dep| call.last(dep).is_some_and(|s| s.finished))
                || job.dependencies != call.dependencies(stage)
            {
                return Err("workflow leaf does not match its active stage".into());
            }
            let step = WorkflowEvent::Step {
                id: job.call.clone(),
                record,
            };
            let pending = result
                .iter()
                .flat_map(|r| &r.evidence)
                .map(|item| item.evidence_id.as_str())
                .collect();
            step.validate_with_evidence(state, &pending)?;
            limits.push(limit);
            steps.push(step);
            results.extend(result);
        }
        let chain = state
            .reasoning_tree()
            .prepare_active_chain(
                &state.active_route_id,
                steps.iter().map(|step| {
                    let WorkflowEvent::Step { record, .. } = step else {
                        unreachable!()
                    };
                    (
                        record.node_ids[0].as_str(),
                        format!(
                            "{}: {}",
                            record.role.as_ref().expect("validated role"),
                            record.stage
                        ),
                        record
                            .output
                            .as_ref()
                            .expect("validated output")
                            .evidence_ids
                            .as_slice(),
                    )
                }),
            )
            .map_err(|e| e.to_string())?;
        if limits.iter().any(Option::is_some) {
            // Preserve bounded-loop diagnostics without accepting any proposal
            // or leaving dangling references to this rejected group's evidence.
            let mut failure = None;
            for (mut step, limit) in steps.into_iter().zip(limits) {
                let Some(reason) = limit else { continue };
                failure.get_or_insert(reason);
                let WorkflowEvent::Step { record, .. } = &mut step else {
                    unreachable!()
                };
                if let Some(output) = &mut record.output {
                    output
                        .evidence_ids
                        .retain(|key| state.evidence.contains_key(key));
                }
                step.apply(&mut state.workflow_invocations);
            }
            return Err(failure.expect("at least one exhausted leaf"));
        }
        Ok(PendingWorkflowGroup {
            results,
            steps,
            chain,
        })
    }
}
