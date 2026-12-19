//! A checkpoint pins the linked definitions, including built-ins. Re-link from
//! empty registries so a restart cannot silently load a newer prompt or model.
use super::*;
use crate::{PlanNodeStatus, ResumeError, SharedState, WorkCheckpoint};
use openo1_protocol::SandboxPolicy;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCheckpoint {
    bundle: Bundle,
    sandbox: SandboxPolicy,
    pub(crate) current_root: Option<String>,
    // Only a serialized failure stopped for workspace review permits retry.
    // Historical negative memory never authorizes a different failed call.
    pub(crate) review_root: Option<String>,
    /// Workspace after the last accepted group, before a later failed writer
    /// can change it. An older checkpoint cannot attest to this boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) accepted_workspace_fingerprint: Option<String>,
}

impl WorkflowRuntime {
    pub(crate) fn checkpoint(&self, sandbox: &SandboxPolicy) -> WorkflowCheckpoint {
        WorkflowCheckpoint {
            bundle: Bundle {
                entry: self.entry.clone(),
                inputs: self.inputs.clone(),
                workflows: self.workflows.iter().cloned().collect(),
                roles: self.roles.iter().cloned().collect(),
                limits: self.limits.clone(),
                scope: self.scope.clone(),
            },
            sandbox: sandbox.clone(),
            current_root: None,
            review_root: None,
            accepted_workspace_fingerprint: None,
        }
    }
}

impl WorkCheckpoint {
    /// Run before publishing Running, and repeat against the engine's own load.
    pub fn resume_workflow(&self) -> Result<Option<Arc<WorkflowRuntime>>, ResumeError> {
        let Self::Orchestrated(state) = self else {
            return Ok(None);
        };
        let Some(saved) = &state.workflow_checkpoint else {
            if state.workflow_invocations.is_empty() {
                return Ok(None);
            }
            return Err(ResumeError::InvalidWorkflow {
                reason: "旧检查点缺少原工作流定义，无法确认阶段和权限。请新建任务。".into(),
            });
        };
        saved
            .restore(state)
            .map(|runtime| Some(Arc::new(runtime)))
            .map_err(|reason| ResumeError::InvalidWorkflow { reason })
    }

    pub fn check_workflow_sandbox(&self, sandbox: &SandboxPolicy) -> Result<(), ResumeError> {
        if let Self::Orchestrated(state) = self
            && let Some(saved) = &state.workflow_checkpoint
            && &saved.sandbox != sandbox
        {
            return Err(ResumeError::InvalidWorkflow {
                reason: "沙箱权限已变化，无法按照原工作流的权限继续执行。".into(),
            });
        }
        Ok(())
    }
}

type Children<'a> = BTreeMap<(String, String, usize), &'a WorkflowInvocation>;

impl WorkflowRuntime {
    fn validate_history(
        &self,
        state: &SharedState,
        call: &WorkflowInvocation,
        children: &mut Children<'_>,
    ) -> Result<(), String> {
        let def = self.workflows.resolve(&call.workflow)?;
        let mut prior = call.clone();
        prior.steps.clear();
        let mut leaves = BTreeSet::new();
        for record in &call.steps {
            let stage = def
                .stages
                .iter()
                .find(|s| s.id == record.stage)
                .ok_or("未知工作流阶段。")?;
            let last = prior.last(&stage.id);
            if last.is_some_and(|r| r.finished)
                || record.iteration != last.map_or(1, |r| r.iteration + 1)
                || !stage
                    .depends_on
                    .iter()
                    .all(|d| prior.last(d).is_some_and(|r| r.finished))
                || record.output.is_some() != prior.enabled(&stage.when)
                || record.finished != stage.finished(record.output.as_ref())
                || (!record.finished
                    && stage
                        .repeat
                        .as_ref()
                        .is_some_and(|r| record.iteration >= r.max_iterations))
                || record.role != record.output.as_ref().and(stage.role.clone())
            {
                return Err(format!(
                    "{}.{} 的条件、依赖或迭代记录无效。",
                    call.id, stage.id
                ));
            }
            if let Some(output) = &record.output {
                output.validate(state)?;
                if let Some(role) = &stage.role {
                    prior.bind(stage)?;
                    let role = self.roles.get(role).ok_or("工作流阶段缺少角色。")?;
                    let node = format!("{}_{}_{}", call.id, stage.id, record.iteration);
                    let worker = format!("w_{}_{}", role.archetype.as_str(), node);
                    let route = &state.routes[&call.route_id];
                    if record.node_ids.as_slice() != [node.as_str()]
                        || !route.plan_nodes.iter().any(|p| {
                            p.node_id == node
                                && p.status == PlanNodeStatus::Completed
                                && p.assigned_archetype == role.archetype
                                && p.depends_on == prior.dependencies(stage)
                        })
                        || !output.matches_leaf(state, role, &call.route_id, &node, &worker)
                    {
                        return Err(format!("{node} 的阶段结果与执行记录不一致。"));
                    }
                    leaves.insert(node);
                } else {
                    let child = children
                        .remove(&(call.id.clone(), stage.id.clone(), record.iteration))
                        .ok_or("工作流阶段缺少子调用。")?;
                    prior.validate_child(stage, child)?;
                    let nodes: BTreeSet<_> = child.steps.iter().flat_map(|s| &s.node_ids).collect();
                    if child.output.as_ref() != Some(output)
                        || !nodes.into_iter().eq(&record.node_ids)
                    {
                        return Err(format!("{} 的返回结果与父阶段不一致。", child.id));
                    }
                }
            } else if record.node_ids != prior.dependencies(stage) {
                return Err("跳过阶段的依赖记录无效。".into());
            }
            prior.steps.push(record.clone());
        }
        // A dropped stage record must never cause an acknowledged write to be
        // scheduled a second time, even if the remaining prefix looks valid.
        let prefix = format!("{}_", call.id);
        if state.routes[&call.route_id].plan_nodes.iter().any(|p| {
            p.status == PlanNodeStatus::Completed
                && p.node_id.starts_with(&prefix)
                && !leaves.contains(&p.node_id)
        }) {
            return Err(format!("{} 缺少已完成的阶段记录。", call.id));
        }
        for stage in &def.stages {
            if call.last(&stage.id).is_some_and(|r| r.finished) {
                continue;
            }
            if call.status == WorkflowStatus::Completed {
                return Err(format!("{} 仍有未完成的阶段。", call.id));
            }
            let iteration = call.last(&stage.id).map_or(1, |r| r.iteration + 1);
            if let Some(child) = children.remove(&(call.id.clone(), stage.id.clone(), iteration)) {
                call.validate_child(stage, child)?;
                if child.status == WorkflowStatus::Completed {
                    return Err(format!("{} 已完成但没有记录返回结果。", child.id));
                }
            }
        }
        if let Some(output) = &call.output
            && &WorkflowOutput::combine(def.outputs.iter().filter_map(|s| call.result(s)))?
                != output
        {
            return Err(format!("{} 的输出与声明不符。", call.id));
        }
        Ok(())
    }
}

impl WorkflowInvocation {
    fn validate_child(&self, stage: &WorkflowStage, child: &Self) -> Result<(), String> {
        if stage.invoke.as_ref() != Some(&child.workflow)
            || !stage
                .depends_on
                .iter()
                .all(|d| self.last(d).is_some_and(|r| r.finished))
            || !self.enabled(&stage.when)
            || self.bind(stage)? != child.inputs
            || stage.scope_in(&self.scope) != child.scope
            || self.dependencies(stage) != child.predecessors
        {
            return Err(format!("{} 与父阶段定义不一致。", child.id));
        }
        Ok(())
    }
}

impl WorkflowOutput {
    fn matches_leaf(
        &self,
        state: &SharedState,
        role: &RoleDefinition,
        route: &str,
        node: &str,
        worker: &str,
    ) -> bool {
        match role.output {
            OutputContract::Report => {
                self.passed.is_none()
                    && state.reports.iter().any(|r| {
                        r.worker_id == worker
                            && r.route_id == route
                            && r.node_id == node
                            && r.archetype == role.archetype
                            && r.summary == self.summary
                            && r.remaining_gaps == self.remaining_gaps
                            && r.receipt_ids == self.receipt_ids
                            && r.evidence_ids == self.evidence_ids
                    })
            }
            OutputContract::Verdict => state.verdicts.iter().any(|v| {
                v.verifier_id == worker
                    && v.route_id == route
                    && v.stale
                    && Some(v.passed) == self.passed
                    && v.summary == self.summary
                    && v.blocking_issues == self.remaining_gaps
                    && v.receipt_ids == self.receipt_ids
                    && v.evidence_ids == self.evidence_ids
            }),
            OutputContract::ProblemMap => {
                self.passed.is_none()
                    && self.evidence_ids.is_empty()
                    && self.receipt_ids.is_empty()
                    && serde_json::from_str::<crate::ProblemMap>(&self.summary).is_ok_and(|map| {
                        map.unknowns == self.remaining_gaps
                            && !map.objectives.is_empty()
                            && !map.evidence_needs.is_empty()
                    })
            }
            OutputContract::Summary => self == &Self::text(self.summary.clone()),
        }
    }
}

impl WorkflowCheckpoint {
    fn restore(&self, state: &SharedState) -> Result<WorkflowRuntime, String> {
        let runtime = WorkflowRuntime::link(
            self.bundle.clone(),
            RoleRegistry::default(),
            WorkflowRegistry::default(),
        )?;
        let calls = &state.workflow_invocations;
        let mut children = Children::new();
        let mut latest = None;
        let mut roots = 0;
        let mut steps = 0;
        if state.active_route().is_none() {
            return Err("工作流缺少当前路线。".into());
        }
        // The host allocates contiguous IDs in creation order. A parent must
        // precede every child, which also eliminates cycles and detached calls.
        for n in 1..=calls.len() {
            let id = format!("wf_{n}");
            let call = calls.get(&id).ok_or("工作流调用记录不连续。")?;
            if call.id != id
                || !state.routes.contains_key(&call.route_id)
                || call.depth > runtime.limits.max_depth
                || !runtime
                    .workflows
                    .resolve(&call.workflow)?
                    .inputs
                    .iter()
                    .eq(call.inputs.keys())
            {
                return Err(format!("{id} 的工作流版本、输入、深度或路线无效。"));
            }
            for value in call.inputs.values() {
                value.validate(state)?;
            }
            steps += call.steps.len();
            let complete = call.status == WorkflowStatus::Completed;
            let stopped = matches!(
                call.status,
                WorkflowStatus::Cancelled | WorkflowStatus::Failed
            );
            if complete != call.output.is_some()
                || stopped != call.reason.is_some()
                || (call.status == WorkflowStatus::Running
                    && call.route_id != state.active_route_id)
            {
                return Err(format!("{id} 的调用状态与输出不一致。"));
            }
            match (&call.parent_id, &call.parent_stage) {
                (None, None) => {
                    roots += 1;
                    latest = Some(call.id.as_str());
                    if call.workflow != runtime.entry
                        || call.depth != 1
                        || call.iteration != 1
                        || !call.predecessors.is_empty()
                        || call.scope != runtime.entry_scope(&self.sandbox)
                        || !runtime.inputs.iter().all(|(key, value)| {
                            call.inputs.get(key) == Some(&WorkflowOutput::text(value.clone()))
                        })
                        || (!complete
                            && call.route_id == state.active_route_id
                            && self.current_root.as_ref() != Some(&call.id))
                    {
                        return Err(format!("{id} 与原工作流入口不一致。"));
                    }
                }
                (Some(parent_id), Some(stage)) => {
                    let parent = calls.get(parent_id).ok_or("找不到工作流父调用。")?;
                    if !parent_id
                        .strip_prefix("wf_")
                        .and_then(|v| v.parse::<usize>().ok())
                        .is_some_and(|p| p < n)
                        || call.route_id != parent.route_id
                        || call.depth != parent.depth.saturating_add(1)
                        || (!complete && call.status != parent.status)
                        || children
                            .insert((parent_id.clone(), stage.clone(), call.iteration), call)
                            .is_some()
                    {
                        return Err(format!("{id} 的父调用关系无效。"));
                    }
                    steps += usize::from(!complete);
                }
                _ => return Err(format!("{id} 的父调用信息不完整。")),
            }
            if steps > runtime.limits.max_steps {
                return Err("工作流步骤超出原定义上限。".into());
            }
        }
        if let Some(id) = &self.current_root {
            let root = calls.get(id).ok_or("找不到当前工作流入口。")?;
            if latest != Some(id.as_str())
                || root.route_id != state.active_route_id
                || (root.status == WorkflowStatus::Failed)
                    != (self.review_root.as_ref() == Some(id))
                || (self.review_root.is_some() && self.review_root.as_ref() != Some(id))
                || (roots != state.current_round.saturating_add(1)
                    && !(roots == state.current_round && root.status == WorkflowStatus::Completed))
            {
                return Err("工作流入口与当前轮次不匹配，或失败阶段不允许重试。".into());
            }
        } else if self.review_root.is_some() || roots != state.current_round {
            return Err("缺少当前轮次的工作流入口。".into());
        }
        for call in calls.values() {
            runtime.validate_history(state, call, &mut children)?;
        }
        if !children.is_empty() {
            return Err("存在无法对应父阶段的工作流调用。".into());
        }
        Ok(runtime)
    }

    /// restore() already proved every unfinished invocation on this route
    /// descends from current_root, and that any failed root is retryable.
    pub(crate) fn reactivate(state: &mut SharedState) {
        let Some(saved) = &mut state.workflow_checkpoint else {
            return;
        };
        if saved.current_root.is_none() {
            return;
        }
        saved.review_root = None;
        for call in state.workflow_invocations.values_mut() {
            if call.route_id == state.active_route_id && call.status != WorkflowStatus::Completed {
                call.status = WorkflowStatus::Running;
                call.reason = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EffectiveBudget, ImmutableGoal, OrchestrationProfile, TaskKind, VerificationMode,
        WorkerArchetype,
    };
    use openo1_protocol::OrchestrationProfileKind;

    #[test]
    fn first_checkpoint_recovers_linked_roles_and_model_before_any_invocation() {
        let mut state = SharedState::new(
            "workflow",
            ImmutableGoal::new(
                "goal",
                "inspect",
                TaskKind::Investigation,
                VerificationMode::CitationAndEvidence,
                vec![],
            ),
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro),
            EffectiveBudget::default(),
            "baseline",
        );
        let mut legacy = serde_json::to_value(&state).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("workflow_checkpoint");
        let legacy =
            WorkCheckpoint::Orchestrated(Box::new(serde_json::from_value(legacy).unwrap()));
        assert_eq!(legacy.resume_workflow().unwrap(), None);
        let mut role = RoleDefinition::new("Observer", WorkerArchetype::Investigator);
        role.prompt = "Use the frozen project-specific instructions.".into();
        role.model = Some("original-model".into());
        let def = serde_json::json!({
            "entry":{"id":"custom","version":1},
            "roles":[role],
            "workflows":[{
                "id":"custom","version":1,
                "stages":[{"id":"read","role":"Observer"}],
                "outputs":["read"]
            }]
        });
        let runtime = WorkflowRuntime::from_json(&def.to_string()).unwrap();
        state.workflow_checkpoint = Some(Box::new(runtime.checkpoint(&SandboxPolicy::ReadOnly)));
        let bytes = serde_json::to_vec(&state).unwrap();
        let saved = WorkCheckpoint::Orchestrated(Box::new(serde_json::from_slice(&bytes).unwrap()));
        let restored = saved.resume_workflow().unwrap().unwrap();
        assert_eq!(*restored, runtime);
        assert_eq!(restored.roles.get("Observer"), Some(&role));
        assert!(
            saved
                .check_workflow_sandbox(&SandboxPolicy::ReadOnly)
                .is_ok()
        );
        assert!(
            saved
                .check_workflow_sandbox(&SandboxPolicy::default())
                .is_err()
        );
    }
}
