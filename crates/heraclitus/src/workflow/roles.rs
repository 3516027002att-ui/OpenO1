//! 可复用角色声明。角色不能扩张父调用或 Worker archetype 的权限。
use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use openo1_apply_patch::normalize_lexical;
use serde::Deserialize;
use serde::Serialize;

use super::OutputContract;
use crate::types::ToolAccessScope;
use crate::types::WorkerArchetype;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleDefinition {
    pub id: String,
    pub archetype: WorkerArchetype,
    pub prompt: String,
    pub scope: ToolAccessScope,
    pub model: Option<String>,
    pub output: OutputContract,
}

impl RoleDefinition {
    pub fn new(id: impl Into<String>, archetype: WorkerArchetype) -> Self {
        Self {
            id: id.into(),
            archetype,
            prompt: archetype_prompt(archetype).to_string(),
            scope: archetype_scope(archetype),
            model: None,
            output: output_contract(archetype),
        }
    }

    /// 同时受父调用、角色声明和 archetype 的基础策略限制。
    /// 最终派发仍须执行运行时策略及工具级访问检查。
    pub fn effective_scope(&self, parent: &ToolAccessScope) -> ToolAccessScope {
        intersect_scope(
            &intersect_scope(parent, &self.scope),
            &archetype_scope(self.archetype),
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleRegistry {
    roles: BTreeMap<String, RoleDefinition>,
}

impl RoleRegistry {
    pub fn with_builtins() -> Self {
        use WorkerArchetype::*;
        let mut roles = BTreeMap::new();
        for (id, archetype) in [
            ("Planner", Planner),
            ("Investigator", Investigator),
            ("Implementer", Implementer),
            ("Verifier", Verifier),
            ("AdversarialCritic", AdversarialCritic),
            ("MathProver", MathProver),
            ("Synthesizer", Synthesizer),
            ("Architect", Investigator),
            ("Reviewer", AdversarialCritic),
        ] {
            let mut role = RoleDefinition::new(id, archetype);
            match id {
                "Architect" => {
                    role.prompt =
                        "分析架构约束、接口和取舍，形成可验证的问题分解与设计依据。".into();
                }
                "Reviewer" => {
                    role.prompt =
                        "独立审查候选结果，报告缺陷、反例与证据缺口；不得签发验证通过结论。".into();
                }
                _ => {}
            }
            roles.insert(id.to_string(), role);
        }
        Self { roles }
    }

    pub fn register(&mut self, role: RoleDefinition) -> Result<(), String> {
        if !super::valid_name(&role.id) {
            return Err(format!("invalid role id: {}", role.id));
        }
        if role.output != output_contract(role.archetype)
            || role.prompt.trim().is_empty()
            || role.model.as_ref().is_some_and(|m| m.trim().is_empty())
        {
            return Err(format!(
                "invalid prompt, model or output contract for '{}'",
                role.id
            ));
        }
        if self.roles.contains_key(&role.id) {
            return Err(format!("duplicate role: {}", role.id));
        }
        self.roles.insert(role.id.clone(), role);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&RoleDefinition> {
        self.roles.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &RoleDefinition> {
        self.roles.values()
    }
}

fn output_contract(archetype: WorkerArchetype) -> OutputContract {
    match archetype {
        WorkerArchetype::Planner => OutputContract::ProblemMap,
        WorkerArchetype::Verifier => OutputContract::Verdict,
        WorkerArchetype::Synthesizer => OutputContract::Summary,
        _ => OutputContract::Report,
    }
}

fn archetype_scope(archetype: WorkerArchetype) -> ToolAccessScope {
    match archetype {
        WorkerArchetype::Implementer => ToolAccessScope::for_implementer(Vec::new()),
        WorkerArchetype::Verifier => ToolAccessScope::for_verifier(true),
        WorkerArchetype::AdversarialCritic => {
            let mut scope = ToolAccessScope::for_verifier(true);
            scope.allowed_tools.remove("submit_verification_verdict");
            scope.allowed_tools.insert("submit_worker_report".into());
            scope
        }
        WorkerArchetype::Planner
        | WorkerArchetype::Investigator
        | WorkerArchetype::MathProver
        | WorkerArchetype::Synthesizer => ToolAccessScope::tier0_read_only(),
    }
}

fn archetype_prompt(archetype: WorkerArchetype) -> &'static str {
    match archetype {
        WorkerArchetype::Planner => "分解问题，列出依赖、证据需求与验证路径，提交问题图。",
        WorkerArchetype::Investigator => "调查事实并提供可复核的来源、证据与剩余缺口。",
        WorkerArchetype::Implementer => "在授权范围内实现变更，报告测试结果与剩余风险。",
        WorkerArchetype::Verifier => "独立核验候选结果与实际证据，按契约提交验证结论。",
        WorkerArchetype::AdversarialCritic => {
            "审查假设与候选结果，寻找反例和证据缺口，不签发验证结论。"
        }
        WorkerArchetype::MathProver => "提出数学证明或反例，区分形式证明、符号恒等式与数值样本。",
        WorkerArchetype::Synthesizer => "综合已验证的证据，明确未解决事项与不确定性。",
    }
}

/// 空 writable_paths 表示不限制；不相交的集合必须转为只读，不能返回空集后误当作无限制。
/// 路径按组件求交，不接受父目录穿越；限制路径时不允许全局写 shell。
pub fn intersect_scope(parent: &ToolAccessScope, requested: &ToolAccessScope) -> ToolAccessScope {
    let parent_paths = checked_paths(&parent.writable_paths);
    let requested_paths = checked_paths(&requested.writable_paths);
    let mut denied = parent_paths.is_none() || requested_paths.is_none();
    let mut paths = Vec::new();
    if let (Some(a), Some(b)) = (&parent_paths, &requested_paths) {
        if a.is_empty() {
            paths.extend(b.iter().cloned());
        } else if b.is_empty() {
            paths.extend(a.iter().cloned());
        } else {
            for p in a {
                for r in b {
                    if contains(p, r) {
                        paths.push(r.clone());
                    } else if contains(r, p) {
                        paths.push(p.clone());
                    }
                }
            }
            denied = paths.is_empty();
        }
    }
    paths.sort();
    paths.dedup();

    let read_only = parent.read_only_only || requested.read_only_only || denied;
    let path_restricted = !parent.writable_paths.is_empty() || !requested.writable_paths.is_empty();
    let verification_shell = read_only
        && !denied
        && !path_restricted
        && parent.allow_verification_shell
        && requested.allow_verification_shell;
    let mut tools = parent
        .allowed_tools
        .intersection(&requested.allowed_tools)
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if denied || path_restricted || (read_only && !verification_shell) {
        tools.remove("shell_command");
        tools.remove("exec_command");
    }
    ToolAccessScope {
        allowed_tools: tools,
        writable_paths: paths,
        read_only_only: read_only,
        allow_verification_shell: verification_shell,
        execution_tier: parent.execution_tier.min(requested.execution_tier),
    }
}

fn checked_paths(paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
    paths
        .iter()
        .map(|path| {
            if path.as_os_str().is_empty()
                || path.components().any(|c| matches!(c, Component::ParentDir))
                || (!path.is_absolute()
                    && path
                        .components()
                        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir)))
            {
                return None;
            }
            let normalized = normalize_lexical(path);
            Some(if normalized.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                normalized
            })
        })
        .collect()
}

fn contains(root: &Path, path: &Path) -> bool {
    if root == Path::new(".") {
        return !path.is_absolute();
    }
    root.is_absolute() == path.is_absolute() && path.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_and_registration_respect_roles() {
        let mut registry = RoleRegistry::with_builtins();
        assert_eq!(registry.iter().count(), 9);
        assert_eq!(
            registry.get("Planner").unwrap().output,
            OutputContract::ProblemMap
        );
        assert_eq!(
            registry.get("Verifier").unwrap().output,
            OutputContract::Verdict
        );
        assert_eq!(
            registry.get("Synthesizer").unwrap().output,
            OutputContract::Summary
        );
        let reviewer = registry.get("Reviewer").unwrap();
        assert_eq!(reviewer.archetype, WorkerArchetype::AdversarialCritic);
        assert_eq!(reviewer.output, OutputContract::Report);
        assert!(
            !reviewer
                .scope
                .allowed_tools
                .contains("submit_verification_verdict")
        );
        assert!(registry.register(reviewer.clone()).is_err());
        assert!(
            registry
                .register(RoleDefinition::new("  ", WorkerArchetype::Planner))
                .is_err()
        );
        registry
            .register(RoleDefinition::new("Custom", WorkerArchetype::Investigator))
            .unwrap();
        assert!(registry.get("Custom").is_some());
        assert!(RoleRegistry::default().get("Planner").is_none());
    }

    #[test]
    fn scopes_narrow_paths_and_never_grant_global_shell() {
        let parent = ToolAccessScope::for_implementer(vec![PathBuf::from("src")]);
        let requested = ToolAccessScope::for_implementer(vec![
            PathBuf::from("src/module"),
            PathBuf::from("other"),
        ]);
        let result = intersect_scope(&parent, &requested);
        assert_eq!(result.writable_paths, vec![PathBuf::from("src/module")]);
        assert!(!result.read_only_only);
        assert!(!result.allowed_tools.contains("shell_command"));
        assert!(!result.allowed_tools.contains("exec_command"));
        let disjoint = intersect_scope(
            &parent,
            &ToolAccessScope::for_implementer(vec![PathBuf::from("other")]),
        );
        assert!(disjoint.read_only_only);
        assert!(!disjoint.allowed_tools.contains("shell_command"));
        let unrestricted = ToolAccessScope::for_implementer(Vec::new());
        assert_eq!(
            intersect_scope(&parent, &unrestricted).writable_paths,
            parent.writable_paths
        );
    }

    #[test]
    fn traversal_fails_closed_and_verification_shell_is_not_an_escalation() {
        let parent = ToolAccessScope::for_implementer(vec![PathBuf::from("src")]);
        let bad = ToolAccessScope::for_implementer(vec![PathBuf::from("src/../secret")]);
        let result = intersect_scope(&parent, &bad);
        assert!(result.read_only_only);
        assert!(!result.allow_verification_shell);
        let verifier = ToolAccessScope::for_verifier(true);
        assert!(intersect_scope(&verifier, &verifier).allow_verification_shell);
        let no_shell = ToolAccessScope::for_verifier(false);
        let restricted = intersect_scope(&verifier, &no_shell);
        assert!(!restricted.allow_verification_shell);
        assert!(!restricted.allowed_tools.contains("shell_command"));
        let mut scoped_verifier = verifier.clone();
        scoped_verifier.writable_paths.push(PathBuf::from("src"));
        assert!(!intersect_scope(&verifier, &scoped_verifier).allow_verification_shell);
    }

    #[test]
    fn custom_role_cannot_upgrade_archetype_or_parent() {
        let mut role = RoleDefinition::new("Reviewer", WorkerArchetype::AdversarialCritic);
        role.scope = ToolAccessScope::for_implementer(Vec::new());
        role.scope
            .allowed_tools
            .insert("submit_verification_verdict".into());
        let result = role.effective_scope(&ToolAccessScope::for_implementer(Vec::new()));
        assert!(result.read_only_only);
        assert!(!result.allowed_tools.contains("submit_verification_verdict"));
        assert!(!result.allowed_tools.contains("apply_patch"));
        let mut parent = ToolAccessScope::tier0_read_only();
        parent.execution_tier = crate::types::ExecutionTier::Tier0DirectTool;
        assert!(
            role.effective_scope(&parent)
                .allowed_tools
                .is_subset(&parent.allowed_tools)
        );
    }
}
