use super::*;
use crate::{ModuleResult, SharedState, StatePatch};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowOutput {
    pub summary: String,
    pub remaining_gaps: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub receipt_ids: Vec<String>,
    pub passed: Option<bool>,
}

impl WorkflowOutput {
    pub(super) fn text(summary: String) -> Self {
        Self {
            summary,
            ..Default::default()
        }
    }

    pub(super) fn combine<'a>(outputs: impl Iterator<Item = &'a Self>) -> Result<Self, String> {
        let mut result = Self::default();
        for item in outputs {
            if !result.summary.is_empty() {
                result.summary.push('\n');
            }
            result.summary.push_str(&item.summary);
            result
                .remaining_gaps
                .extend(item.remaining_gaps.iter().cloned());
            result
                .evidence_ids
                .extend(item.evidence_ids.iter().cloned());
            result.receipt_ids.extend(item.receipt_ids.iter().cloned());
            if let Some(pass) = item.passed {
                result.passed = Some(result.passed.unwrap_or(true) && pass);
            }
        }
        if result.summary.trim().is_empty() {
            return Err("no declared output was produced".into());
        }
        result.receipt_ids.sort();
        result.receipt_ids.dedup();
        result.evidence_ids.sort();
        result.evidence_ids.dedup();
        Ok(result)
    }

    pub(super) fn validate(&self, state: &SharedState) -> Result<(), String> {
        self.validate_with_evidence(state, &BTreeSet::new())
    }

    fn validate_with_evidence(
        &self,
        state: &SharedState,
        pending: &BTreeSet<&str>,
    ) -> Result<(), String> {
        if self.summary.trim().is_empty()
            || self
                .receipt_ids
                .iter()
                .any(|id| !state.runtime_receipts.contains_key(id))
            || self
                .evidence_ids
                .iter()
                .any(|id| !state.evidence.contains_key(id) && !pending.contains(id.as_str()))
        {
            return Err("empty output or unknown receipt/evidence reference".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageRecord {
    pub stage: String,
    /// Set only for an executed leaf, not a skip or a child return.
    pub role: Option<String>,
    pub iteration: usize,
    pub node_ids: Vec<String>,
    /// None is an explicit conditional skip, never a failed tool result.
    pub output: Option<WorkflowOutput>,
    pub finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInvocation {
    pub id: String,
    pub workflow: WorkflowRef,
    pub route_id: String,
    pub parent_id: Option<String>,
    pub parent_stage: Option<String>,
    pub iteration: usize,
    pub depth: usize,
    pub inputs: BTreeMap<String, WorkflowOutput>,
    pub scope: ToolAccessScope,
    pub predecessors: Vec<String>,
    pub steps: Vec<StageRecord>,
    pub status: WorkflowStatus,
    pub output: Option<WorkflowOutput>,
    pub reason: Option<String>,
}

impl WorkflowInvocation {
    pub(super) fn last(&self, stage: &str) -> Option<&StageRecord> {
        self.steps.iter().rev().find(|s| s.stage == stage)
    }
    pub(super) fn result(&self, stage: &str) -> Option<&WorkflowOutput> {
        self.last(stage)?.output.as_ref()
    }
}

/// Runtime-only append operations. An invocation cannot replace the goal or a verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkflowEvent {
    Start {
        invocation: Box<WorkflowInvocation>,
    },
    Step {
        id: String,
        record: StageRecord,
    },
    Finish {
        id: String,
        output: WorkflowOutput,
    },
    Abort {
        id: String,
        reason: String,
        cancelled: bool,
    },
}

impl WorkflowEvent {
    pub(crate) fn submit(self, state: &mut SharedState) -> Result<(), String> {
        let mut result = ModuleResult::runtime("workflow");
        result.goal_hash_assertion = Some(state.goal.immutable_hash.clone());
        result.state_patches.push(StatePatch::Workflow {
            event: Box::new(self),
        });
        state
            .apply_module_result(result)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub(crate) fn validate(&self, state: &SharedState) -> Result<(), String> {
        self.validate_with_evidence(state, &BTreeSet::new())
    }

    /// Only a staged leaf may refer to evidence from its own pending report.
    /// Sibling proposals and all structural transitions remain isolated.
    pub(super) fn validate_with_evidence(
        &self,
        state: &SharedState,
        pending: &BTreeSet<&str>,
    ) -> Result<(), String> {
        let calls = &state.workflow_invocations;
        let active = |id: &String| {
            calls
                .get(id)
                .filter(|c| {
                    c.status == WorkflowStatus::Running && c.route_id == state.active_route_id
                })
                .ok_or_else(|| format!("no active workflow invocation '{id}'"))
        };
        match self {
            Self::Start { invocation: c } => {
                if calls.contains_key(&c.id)
                    || c.route_id != state.active_route_id
                    || !c.steps.is_empty()
                    || c.status != WorkflowStatus::Running
                    || c.output.is_some()
                    || c.reason.is_some()
                {
                    return Err("invalid or duplicate invocation".into());
                }
                if let Some(parent) = &c.parent_id {
                    let parent = active(parent)?;
                    if c.depth != parent.depth + 1 || c.parent_stage.is_none() {
                        return Err("invalid parent link".into());
                    }
                } else if c.depth != 1 {
                    return Err("invalid entry depth".into());
                }
                for value in c.inputs.values() {
                    value.validate(state)?;
                }
            }
            Self::Step { id, record } => {
                let call = active(id)?;
                let prev = call.last(&record.stage);
                if prev.is_some_and(|r| r.finished)
                    || prev.map_or(1, |r| r.iteration + 1) != record.iteration
                {
                    return Err("stage history is append-only".into());
                }
                if record.role.is_some()
                    && (record.output.is_none()
                        || record.node_ids.len() != 1
                        || !state.active_route().is_some_and(|route| {
                            route
                                .plan_nodes
                                .iter()
                                .any(|n| n.node_id == record.node_ids[0])
                        }))
                {
                    return Err("workflow output does not match a dispatched plan node".into());
                }
                if let Some(out) = &record.output {
                    out.validate_with_evidence(state, pending)?;
                }
            }
            Self::Finish { id, output } => {
                active(id)?;
                output.validate(state)?;
                if calls.values().any(|c| {
                    c.parent_id.as_ref() == Some(id) && c.status != WorkflowStatus::Completed
                }) {
                    return Err("unfinished child invocation".into());
                }
            }
            Self::Abort { id, .. } => {
                active(id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply(self, calls: &mut BTreeMap<String, WorkflowInvocation>) {
        match self {
            Self::Start { invocation } => {
                calls.insert(invocation.id.clone(), *invocation);
            }
            Self::Step { id, record } => calls
                .get_mut(&id)
                .expect("validated invocation")
                .steps
                .push(record),
            Self::Finish { id, output } => {
                let c = calls.get_mut(&id).expect("validated invocation");
                c.status = WorkflowStatus::Completed;
                c.output = Some(output);
            }
            Self::Abort {
                id,
                reason,
                cancelled,
            } => {
                let c = calls.get_mut(&id).expect("validated invocation");
                c.status = if cancelled {
                    WorkflowStatus::Cancelled
                } else {
                    WorkflowStatus::Failed
                };
                c.reason = Some(reason);
            }
        }
    }
}
