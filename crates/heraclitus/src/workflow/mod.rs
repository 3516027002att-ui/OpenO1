//! Version-pinned work definitions. Only the Heraclitus host advances invocations.
mod invocation;
mod resume;
mod roles;
mod runtime;
pub use invocation::{
    StageRecord, WorkflowEvent, WorkflowInvocation, WorkflowOutput, WorkflowStatus,
};
pub use resume::WorkflowCheckpoint;
pub use roles::{RoleDefinition, RoleRegistry, intersect_scope};
pub(crate) use runtime::WorkflowJob;

use crate::ToolAccessScope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputContract {
    Report,
    ProblemMap,
    Verdict,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRef {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub id: String,
    pub version: u32,
    #[serde(default)]
    pub inputs: BTreeSet<String>,
    pub stages: Vec<WorkflowStage>,
    /// Only these stage outputs cross the return boundary, in declaration order.
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStage {
    pub id: String,
    pub role: Option<String>,
    pub invoke: Option<WorkflowRef>,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputBinding>,
    #[serde(default)]
    pub when: Condition,
    pub repeat: Option<Repeat>,
    pub scope: Option<ToolAccessScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBinding {
    Input(String),
    Stage(String),
    Literal(String),
    FirstAvailable(Vec<String>),
    /// Named initial input, then the preceding iteration's output.
    Feedback(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    #[default]
    Always,
    HasGaps(String),
    NoGaps(String),
    Passed(String),
    Failed(String),
    InputEquals {
        input: String,
        value: String,
    },
    InputHasGaps(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    pub until: ExitCondition,
    pub max_iterations: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitCondition {
    NoGaps,
    Passed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowRegistry(BTreeMap<WorkflowRef, WorkflowDefinition>);

impl WorkflowRegistry {
    pub fn register(&mut self, definition: WorkflowDefinition) -> Result<(), String> {
        definition.validate()?;
        let key = definition.reference();
        if self.0.contains_key(&key) {
            return Err(format!("duplicate workflow {}@{}", key.id, key.version));
        }
        self.0.insert(key, definition);
        Ok(())
    }

    pub fn resolve(&self, key: &WorkflowRef) -> Result<&WorkflowDefinition, String> {
        self.0
            .get(key)
            .ok_or_else(|| format!("unknown workflow {}@{}", key.id, key.version))
    }

    pub fn iter(&self) -> impl Iterator<Item = &WorkflowDefinition> {
        self.0.values()
    }

    /// Independent capabilities; not an implicit pipeline.
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        for (id, role) in [
            ("Investigation", "Investigator"),
            ("Analysis", "Investigator"),
            ("Design", "Architect"),
            ("Implementation", "Implementer"),
            ("Verification", "Verifier"),
            ("Synthesis", "Synthesizer"),
        ] {
            let definition = WorkflowDefinition {
                id: id.into(),
                version: 1,
                inputs: BTreeSet::from(["task".into()]),
                stages: vec![WorkflowStage {
                    id: "run".into(),
                    role: Some(role.into()),
                    invoke: None,
                    objective: format!("{id}: address the supplied task."),
                    inputs: BTreeMap::from([("task".into(), InputBinding::Input("task".into()))]),
                    depends_on: vec![],
                    when: Condition::Always,
                    repeat: None,
                    scope: None,
                }],
                outputs: vec!["run".into()],
            };
            registry
                .register(definition)
                .expect("valid builtin workflow");
        }
        registry
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "_-.".contains(c))
}

impl WorkflowDefinition {
    pub fn reference(&self) -> WorkflowRef {
        WorkflowRef {
            id: self.id.clone(),
            version: self.version,
        }
    }
    fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.id)
            || self.version == 0
            || self.stages.is_empty()
            || self.outputs.is_empty()
            || self.inputs.iter().any(|s| !valid_name(s))
        {
            return Err(format!(
                "{}: expected a name, positive version, stages and outputs",
                self.id
            ));
        }
        let ids: BTreeSet<_> = self.stages.iter().map(|s| &s.id).collect();
        if ids.len() != self.stages.len()
            || self.outputs.iter().any(|id| !ids.contains(id))
            || self.outputs.iter().collect::<BTreeSet<_>>().len() != self.outputs.len()
        {
            return Err(format!(
                "{}: duplicate stage/output or undefined output",
                self.id
            ));
        }
        for s in &self.stages {
            let err = |why: &str| format!("{}.{}: {why}", self.id, s.id);
            if !valid_name(&s.id) || s.role.is_some() == s.invoke.is_some() {
                return Err(err(
                    "expected a named stage with exactly one role or invoke",
                ));
            }
            if s.repeat
                .as_ref()
                .is_some_and(|r| !(1..=256).contains(&r.max_iterations))
            {
                return Err(err("max_iterations must be in 1..=256"));
            }
            if s.depends_on.iter().any(|d| !ids.contains(d))
                || s.depends_on.iter().collect::<BTreeSet<_>>().len() != s.depends_on.len()
            {
                return Err(err("unknown or duplicate dependency"));
            }
            let dep = |d: &String| s.depends_on.contains(d);
            let valid_when = match &s.when {
                Condition::Always => true,
                Condition::HasGaps(d)
                | Condition::NoGaps(d)
                | Condition::Passed(d)
                | Condition::Failed(d) => dep(d),
                Condition::InputEquals { input, .. } | Condition::InputHasGaps(input) => {
                    self.inputs.contains(input)
                }
            };
            if !valid_when {
                return Err(err(
                    "condition must reference a declared input or dependency",
                ));
            }
            for (key, source) in &s.inputs {
                let valid = match source {
                    InputBinding::Literal(_) => true,
                    InputBinding::Input(i) => self.inputs.contains(i),
                    InputBinding::Feedback(i) => s.repeat.is_some() && self.inputs.contains(i),
                    InputBinding::Stage(d) => dep(d),
                    InputBinding::FirstAvailable(ds) => !ds.is_empty() && ds.iter().all(dep),
                };
                if !valid || !valid_name(key) {
                    return Err(err(&format!("invalid input binding '{key}'")));
                }
            }
        }
        let mut done = BTreeSet::new();
        while done.len() < ids.len() {
            let before = done.len();
            for s in &self.stages {
                if s.depends_on.iter().all(|d| done.contains(d)) {
                    done.insert(&s.id);
                }
            }
            if before == done.len() {
                return Err(format!("{}: cyclic stage dependencies", self.id));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkflowLimits {
    pub max_depth: usize,
    pub max_steps: usize,
}
impl Default for WorkflowLimits {
    fn default() -> Self {
        Self {
            max_depth: 8,
            max_steps: 256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    entry: WorkflowRef,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    #[serde(default)]
    workflows: Vec<WorkflowDefinition>,
    #[serde(default)]
    roles: Vec<RoleDefinition>,
    #[serde(default)]
    limits: WorkflowLimits,
    scope: Option<ToolAccessScope>,
}

/// Immutable after linking: a run cannot silently switch a definition or version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRuntime {
    workflows: WorkflowRegistry,
    roles: RoleRegistry,
    entry: WorkflowRef,
    inputs: BTreeMap<String, String>,
    limits: WorkflowLimits,
    scope: Option<ToolAccessScope>,
}

impl WorkflowRuntime {
    pub fn from_json(json: &str) -> Result<Self, String> {
        let bundle: Bundle = serde_json::from_str(json).map_err(|e| e.to_string())?;
        Self::link(
            bundle,
            RoleRegistry::with_builtins(),
            WorkflowRegistry::with_builtins(),
        )
    }

    fn link(
        bundle: Bundle,
        mut roles: RoleRegistry,
        mut workflows: WorkflowRegistry,
    ) -> Result<Self, String> {
        for role in bundle.roles {
            roles.register(role)?;
        }
        for def in bundle.workflows {
            workflows.register(def)?;
        }
        Self::new(
            workflows,
            roles,
            bundle.entry,
            bundle.inputs,
            bundle.limits,
            bundle.scope,
        )
    }

    pub fn new(
        workflows: WorkflowRegistry,
        roles: RoleRegistry,
        entry: WorkflowRef,
        inputs: BTreeMap<String, String>,
        limits: WorkflowLimits,
        scope: Option<ToolAccessScope>,
    ) -> Result<Self, String> {
        if !(1..=32).contains(&limits.max_depth) || !(1..=4096).contains(&limits.max_steps) {
            return Err("max_depth must be in 1..=32 and max_steps in 1..=4096".into());
        }
        let root = workflows.resolve(&entry)?;
        if !root.inputs.iter().eq(inputs.keys()) || inputs.values().any(|s| s.trim().is_empty()) {
            return Err(format!(
                "{}: entry inputs must match {:?}",
                root.id, root.inputs
            ));
        }
        for def in workflows.iter() {
            for stage in &def.stages {
                if let Some(role) = &stage.role {
                    let role = roles
                        .get(role)
                        .ok_or_else(|| format!("{}.{}: unknown role '{role}'", def.id, stage.id))?;
                    if matches!(
                        stage.repeat.as_ref().map(|r| r.until),
                        Some(ExitCondition::Passed)
                    ) && role.output != OutputContract::Verdict
                    {
                        return Err(format!(
                            "{}.{}: until passed requires a verdict or sub-workflow",
                            def.id, stage.id
                        ));
                    }
                }
                if let Some(key) = &stage.invoke {
                    let child = workflows.resolve(key)?;
                    if !child.inputs.iter().eq(stage.inputs.keys()) {
                        return Err(format!(
                            "{}.{}: expected input names {:?}",
                            def.id, stage.id, child.inputs
                        ));
                    }
                }
            }
        }
        // Removing conditional edges must leave an acyclic call graph.
        let mut linked = BTreeSet::new();
        while linked.len() < workflows.0.len() {
            let before = linked.len();
            for (key, def) in &workflows.0 {
                if def
                    .stages
                    .iter()
                    .filter(|s| matches!(s.when, Condition::Always))
                    .filter_map(|s| s.invoke.as_ref())
                    .all(|k| linked.contains(k))
                {
                    linked.insert(key);
                }
            }
            if linked.len() == before {
                return Err("recursive workflow without conditional exit".into());
            }
        }
        Ok(Self {
            workflows,
            roles,
            entry,
            inputs,
            limits,
            scope,
        })
    }

    /// The planner sees the entry topology, not nested inputs or private role prompts.
    pub(crate) fn planning_brief(&self) -> String {
        let definition = &self.workflows.0[&self.entry];
        let stages = definition
            .stages
            .iter()
            .map(|s| {
                let target = s
                    .role
                    .as_deref()
                    .or_else(|| s.invoke.as_ref().map(|k| k.id.as_str()))
                    .unwrap_or_default();
                format!(
                    "{} [{}] depends on {:?}: {}",
                    s.id, target, s.depends_on, s.objective
                )
            })
            .collect::<Vec<_>>();
        format!(
            "Selected workflow {}@{}. Identify genuinely independent branches for DelegationGate; use the corresponding stage IDs.\n{}",
            definition.id,
            definition.version,
            stages.join("\n")
        )
    }

    pub fn workflows(&self) -> &WorkflowRegistry {
        &self.workflows
    }
    pub fn roles(&self) -> &RoleRegistry {
        &self.roles
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_are_immutable_and_the_six_capabilities_are_independent() {
        let mut registry = WorkflowRegistry::with_builtins();
        assert_eq!(registry.iter().count(), 6);
        let first = WorkflowRef {
            id: "Design".into(),
            version: 1,
        };
        let mut second = registry.resolve(&first).unwrap().clone();
        assert!(registry.register(second.clone()).is_err());
        second.version = 2;
        second.stages[0].objective = "another design".into();
        registry.register(second.clone()).unwrap();
        assert_ne!(
            registry.resolve(&first).unwrap().stages[0].objective,
            registry.resolve(&second.reference()).unwrap().stages[0].objective
        );
        for def in registry.iter() {
            assert_eq!(def.stages.len(), 1);
        }
    }

    #[test]
    fn linking_rejects_cycles_unbound_references_and_ambiguous_stages() {
        for stages in [
            json!([{"id":"a","role":"missing"}]),
            json!([{"id":"a","role":"Investigator","depends_on":["b"]},{"id":"b","role":"Reviewer","depends_on":["a"]}]),
            json!([{"id":"a","invoke":{"id":"custom","version":1}}]),
            json!([{"id":"a","invoke":{"id":"Design","version":2}}]),
            json!([{"id":"a","invoke":{"id":"Design","version":1}}]),
            json!([{"id":"a","role":"Verifier","invoke":{"id":"custom","version":1}}]),
            json!([{"id":"a","role":"Investigator","inputs":{"private":{"stage":"b"}}},{"id":"b","role":"Reviewer"}]),
            json!([{"id":"a","role":"Investigator","repeat":{"until":"no_gaps","max_iterations":0}}]),
            json!([{"id":"a","role":"Investigator","when":{"has_gaps":"unknown"}}]),
        ] {
            let json = json!({"entry":{"id":"custom","version":1},"workflows":[{"id":"custom","version":1,"stages":stages,"outputs":["a"]}]});
            assert!(
                WorkflowRuntime::from_json(&json.to_string()).is_err(),
                "{json}"
            );
        }
    }

    #[test]
    fn a_role_name_does_not_grant_verdict_access() {
        let mut role = RoleDefinition::new("MyReviewer", crate::WorkerArchetype::Investigator);
        role.output = OutputContract::Verdict;
        assert!(RoleRegistry::default().register(role).is_err());
    }

    #[test]
    fn workers_cannot_rewrite_invocation_history() {
        use crate::{ModuleProducer, RolePolicyTable, StatePatch, WorkerArchetype};
        let patch = StatePatch::Workflow {
            event: Box::new(WorkflowEvent::Abort {
                id: "wf_1".into(),
                reason: "bypass".into(),
                cancelled: true,
            }),
        };
        for arch in [
            WorkerArchetype::Planner,
            WorkerArchetype::Implementer,
            WorkerArchetype::Verifier,
        ] {
            assert!(RolePolicyTable::check_patch(ModuleProducer::Worker(arch), &patch).is_err());
        }
    }
}
