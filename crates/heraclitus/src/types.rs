use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use openo1_apply_patch::is_within_allowed_roots;
use openo1_apply_patch::resolve_target_path;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::OrchestrationProfileKind;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::ExecutionTier as CapabilityExecutionTier;
use openo1_tools::MutationDomain;
use openo1_tools::ToolAccessPolicy;
use openo1_tools::sha256_hex;
use serde::Deserialize;
use serde::Serialize;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Coding,
    Investigation,
    MathProof,
    DeepResearch,
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMode {
    NoneRequired,
    CitationAndEvidence,
    CodeAndTests,
    FormalOrSymbolic,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionOrigin {
    UserExplicit,
    Derived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCriterion {
    pub id: String,
    pub description: String,
    pub origin: CriterionOrigin,
    pub required_for_completion: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImmutableGoal {
    pub goal_id: String,
    pub raw_prompt: String,
    pub task_kind: TaskKind,
    pub verification_mode: VerificationMode,
    pub criteria: Vec<GoalCriterion>,
    pub immutable_hash: String,
}

impl ImmutableGoal {
    pub fn new(
        goal_id: impl Into<String>,
        raw_prompt: impl Into<String>,
        task_kind: TaskKind,
        verification_mode: VerificationMode,
        criteria: Vec<GoalCriterion>,
    ) -> Self {
        let goal_id = goal_id.into();
        let raw_prompt = raw_prompt.into();
        let hash = compute_goal_hash(
            &goal_id,
            &raw_prompt,
            task_kind,
            verification_mode,
            &criteria,
        );
        Self {
            goal_id,
            raw_prompt,
            task_kind,
            verification_mode,
            criteria,
            immutable_hash: hash,
        }
    }

    pub fn verify_integrity(&self) -> bool {
        self.immutable_hash
            == compute_goal_hash(
                &self.goal_id,
                &self.raw_prompt,
                self.task_kind,
                self.verification_mode,
                &self.criteria,
            )
    }

    pub fn explicit_criteria_ids(&self) -> Vec<String> {
        self.criteria
            .iter()
            .filter(|c| c.origin == CriterionOrigin::UserExplicit && c.required_for_completion)
            .map(|c| c.id.clone())
            .collect()
    }
}

fn compute_goal_hash(
    goal_id: &str,
    raw_prompt: &str,
    task_kind: TaskKind,
    verification_mode: VerificationMode,
    criteria: &[GoalCriterion],
) -> String {
    let payload = serde_json::json!({
        "goal_id": goal_id,
        "raw_prompt": raw_prompt,
        "task_kind": task_kind,
        "verification_mode": verification_mode,
        "criteria": criteria,
    });
    sha256_hex(payload.to_string().as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestrationProfile {
    pub kind: OrchestrationProfileKind,
    pub allow_fast_path_for_trivial: bool,
    /// Branching pressure threshold in basis points (0..=10000).
    pub branching_threshold_bps: u16,
    /// Locked reserve share for independent verification & synthesis (0..=10000).
    pub verifier_reserve_bps: u16,
    pub max_parallel_workers: usize,
    pub max_reorg_rounds: usize,
    pub max_route_forks: usize,
    pub default_worker_step_limit: usize,
    pub stagnation_window: usize,
}

impl OrchestrationProfile {
    pub fn for_kind(kind: OrchestrationProfileKind) -> Self {
        match kind {
            OrchestrationProfileKind::Standard => Self {
                kind,
                allow_fast_path_for_trivial: true,
                branching_threshold_bps: 7500,
                verifier_reserve_bps: 2000,
                max_parallel_workers: 2,
                max_reorg_rounds: 2,
                max_route_forks: 1,
                default_worker_step_limit: 16,
                stagnation_window: 3,
            },
            OrchestrationProfileKind::Boost => Self {
                kind,
                allow_fast_path_for_trivial: true,
                branching_threshold_bps: 6500,
                verifier_reserve_bps: 2500,
                max_parallel_workers: 1,
                max_reorg_rounds: 3,
                max_route_forks: 1,
                default_worker_step_limit: 24,
                stagnation_window: 2,
            },
            OrchestrationProfileKind::Workflow => Self {
                kind,
                allow_fast_path_for_trivial: true,
                branching_threshold_bps: 7500,
                verifier_reserve_bps: 2000,
                max_parallel_workers: crate::dynamic_workflow::default_max_concurrent_agents(),
                max_reorg_rounds: 2,
                max_route_forks: 1,
                default_worker_step_limit: 24,
                stagnation_window: 3,
            },
            OrchestrationProfileKind::Swarm => Self {
                kind,
                allow_fast_path_for_trivial: false,
                branching_threshold_bps: 0,
                verifier_reserve_bps: 2500,
                max_parallel_workers: crate::dynamic_workflow::default_max_concurrent_agents(),
                max_reorg_rounds: 3,
                max_route_forks: 1,
                default_worker_step_limit: 24,
                stagnation_window: 2,
            },
            OrchestrationProfileKind::Pro => Self {
                kind,
                allow_fast_path_for_trivial: false,
                branching_threshold_bps: 3500,
                verifier_reserve_bps: 3000,
                max_parallel_workers: 4,
                max_reorg_rounds: 6,
                max_route_forks: 4,
                default_worker_step_limit: 32,
                stagnation_window: 3,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerArchetype {
    Planner,
    Investigator,
    Implementer,
    Verifier,
    AdversarialCritic,
    MathProver,
    Synthesizer,
}

impl WorkerArchetype {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Investigator => "investigator",
            Self::Implementer => "implementer",
            Self::Verifier => "verifier",
            Self::AdversarialCritic => "adversarial_critic",
            Self::MathProver => "math_prover",
            Self::Synthesizer => "synthesizer",
        }
    }

    pub const fn env_suffix(self) -> &'static str {
        match self {
            Self::Planner => "PLANNER",
            Self::Investigator => "INVESTIGATOR",
            Self::Implementer => "IMPLEMENTER",
            Self::Verifier => "VERIFIER",
            Self::AdversarialCritic => "ADVERSARIAL_CRITIC",
            Self::MathProver => "MATH_PROVER",
            Self::Synthesizer => "SYNTHESIZER",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationPhase {
    Intake,
    FastPath,
    Decomposition,
    Delegation,
    Execution,
    Verification,
    Reorganization,
    Synthesis,
    PostSynthesisCheck,
    Completed,
    Aborted,
}

impl OrchestrationPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Intake => "intake",
            Self::FastPath => "fast_path",
            Self::Decomposition => "decomposition",
            Self::Delegation => "delegation",
            Self::Execution => "execution",
            Self::Verification => "verification",
            Self::Reorganization => "reorganization",
            Self::Synthesis => "synthesis",
            Self::PostSynthesisCheck => "post_synthesis_check",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTier {
    Tier0DirectTool,
    Tier1Isolate,
    Tier2EphemeralContainer,
    Tier3Persistent,
}

/// Explicit product-level Work execution tier decoupled from internal prompt complexity scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkExecutionTier {
    /// Follow profile heuristics (trivial -> FastPathSingleAgent, non-trivial -> HeraclitusOrchestrated).
    #[default]
    Auto,
    /// Explicit Standard single-agent Work loop (with full capabilities, budget, ledger, and checkpointing).
    Standard,
    /// Explicit Boost report-style coordinator + one specialist path.
    Boost,
    Swarm,
    /// Explicit Pro multi-agent / Heraclitus Runtime Gates orchestration.
    Pro,
}

/// Mid-run user injection (steering guidance + optional uploaded artifact IDs) served by `/v1/works/:id/inject`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injection_id: Option<String>,
    pub message: String,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    #[serde(default)]
    pub external_ref_ids: Vec<String>,
    #[serde(default)]
    pub target_worker_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WorkspaceIsolationMode {
    ReadOnlyShared,
    DisjointPathLeases {
        leased_paths: Vec<PathBuf>,
    },
    GitWorktree {
        worktree_path: PathBuf,
        branch_name: String,
    },
    SnapshotSerialized {
        snapshot_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanNodeStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
    /// Explicit worker cancellation in an otherwise admitted Pro group.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanNode {
    pub node_id: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub assigned_archetype: WorkerArchetype,
    #[serde(default)]
    pub target_paths: Vec<PathBuf>,
    pub status: PlanNodeStatus,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStatus {
    Active,
    Verified,
    Rejected,
    Archived,
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteContext {
    pub route_id: String,
    pub parent_route_id: Option<String>,
    pub hypothesis: String,
    pub base_snapshot_id: String,
    pub latest_workspace_fingerprint: String,
    pub isolation_mode: WorkspaceIsolationMode,
    pub status: RouteStatus,
    #[serde(default)]
    pub author_worker_ids: BTreeSet<String>,
    #[serde(default)]
    pub plan_nodes: Vec<PlanNode>,
    #[serde(default)]
    pub diff_artifact_ids: Vec<String>,
    pub rejection_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndependentBranchSpec {
    pub branch_id: String,
    pub title: String,
    pub objective: String,
    pub archetype: WorkerArchetype,
    #[serde(default)]
    pub target_paths: Vec<PathBuf>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemMap {
    pub objectives: Vec<String>,
    pub unknowns: Vec<String>,
    pub hypotheses: Vec<String>,
    pub evidence_needs: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub independent_branches: Vec<IndependentBranchSpec>,
    pub verification_needs: Vec<String>,
    #[serde(default)]
    pub risks: Vec<String>,
    /// Required explanation if `independent_branches` has <= 1 branch.
    #[serde(default)]
    pub single_branch_justification: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum SpawnPolicy {
    ContinueSameWorker {
        worker_id: String,
    },
    PromoteWithContextFork {
        parent_worker_id: String,
        from_item_idx: usize,
    },
    SpawnFreshWorker {
        archetype: WorkerArchetype,
    },
    SpawnIndependentVerifier {
        route_id: String,
    },
    StopAndReplace {
        worker_id: String,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolAccessScope {
    pub allowed_tools: BTreeSet<String>,
    #[serde(default)]
    pub writable_paths: Vec<PathBuf>,
    pub read_only_only: bool,
    pub allow_verification_shell: bool,
    pub execution_tier: ExecutionTier,
}

impl ToolAccessScope {
    pub fn tier0_read_only() -> Self {
        let allowed_tools = [
            "read_file",
            "list_dir",
            "grep_files",
            "submit_problem_map",
            "submit_worker_report",
            "report_progress",
            "escalate_blocker",
            "report_capability_gap",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        Self {
            allowed_tools,
            writable_paths: Vec::new(),
            read_only_only: true,
            allow_verification_shell: false,
            execution_tier: ExecutionTier::Tier0DirectTool,
        }
    }

    pub fn for_implementer(writable_paths: Vec<PathBuf>) -> Self {
        let allowed_tools = [
            "read_file",
            "list_dir",
            "grep_files",
            "apply_patch",
            "exec_command",
            "shell_command",
            "update_plan",
            "submit_worker_report",
            "report_progress",
            "escalate_blocker",
            "report_capability_gap",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        Self {
            allowed_tools,
            writable_paths,
            read_only_only: false,
            allow_verification_shell: false,
            execution_tier: ExecutionTier::Tier0DirectTool,
        }
    }

    pub fn for_verifier(allow_verification_shell: bool) -> Self {
        let mut allowed_tools: BTreeSet<String> = [
            "read_file",
            "list_dir",
            "grep_files",
            "submit_verification_verdict",
            "report_progress",
            "escalate_blocker",
            "report_capability_gap",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if allow_verification_shell {
            allowed_tools.insert("shell_command".to_string());
            allowed_tools.insert("exec_command".to_string());
        }
        Self {
            allowed_tools,
            writable_paths: Vec::new(),
            read_only_only: true,
            allow_verification_shell,
            execution_tier: ExecutionTier::Tier0DirectTool,
        }
    }

    /// Extends `allowed_tools` with tools from enabled capabilities in `capabilities` that
    /// are permitted by `policy`, `max_tier`, and this scope's `read_only_only` / `writable_paths`
    /// restrictions (so Work runs with `workspace`, `shell`, `web`, `browser`, `computer_use`, `math`).
    pub fn extend_with_capabilities(
        &mut self,
        capabilities: &CapabilityRegistry,
        policy: &CapabilityPolicy,
        max_tier: CapabilityExecutionTier,
    ) {
        let reg = capabilities.build_tool_registry(policy, max_tier, None);
        for name in reg.names() {
            if self.read_only_only {
                if is_read_only_capability_tool(&name, policy) {
                    self.allowed_tools.insert(name);
                }
            } else {
                // Path-restricted implementers still cannot invoke global workspace shell tools.
                if !self.writable_paths.is_empty()
                    && matches!(name.as_str(), "shell_command" | "exec_command")
                {
                    continue;
                }
                if is_tool_permitted_by_policy(&name, policy) {
                    self.allowed_tools.insert(name);
                }
            }
        }
    }
}

fn is_read_only_capability_tool(tool_name: &str, policy: &CapabilityPolicy) -> bool {
    match tool_name {
        "read_file" | "list_dir" | "grep_files" => policy.allow_workspace_read,
        "web_search" | "web_fetch" => policy.allow_web_read,
        "browser_open_tab"
        | "browser_navigate"
        | "browser_dom_snapshot"
        | "browser_screenshot"
        | "browser_scroll"
        | "browser_close_tab" => policy.allow_browser_read,
        "desktop_screenshot" | "desktop_list_windows" | "desktop_ui_tree" => {
            policy.allow_desktop_screen_read
        }
        "math_eval" => policy.allow_math,
        _ => false,
    }
}

pub(crate) fn is_tool_permitted_by_policy(tool_name: &str, policy: &CapabilityPolicy) -> bool {
    match tool_name {
        "read_file" | "list_dir" | "grep_files" | "update_plan" => policy.allow_workspace_read,
        "apply_patch" => policy.allow_workspace_write,
        "shell_command" | "exec_command" => policy.allow_shell,
        "web_search" | "web_fetch" => policy.allow_web_read,
        "browser_open_tab"
        | "browser_navigate"
        | "browser_dom_snapshot"
        | "browser_screenshot"
        | "browser_scroll"
        | "browser_close_tab" => policy.allow_browser_read || policy.allow_browser_interact,
        "browser_click" | "browser_type" => policy.allow_browser_interact,
        "desktop_screenshot" | "desktop_list_windows" | "desktop_ui_tree" => {
            policy.allow_desktop_screen_read || policy.allow_computer_use
        }
        "desktop_click"
        | "desktop_drag"
        | "desktop_type"
        | "desktop_hotkey"
        | "desktop_scroll"
        | "desktop_focus_window" => policy.allow_computer_use,
        "math_eval" => policy.allow_math,
        _ => true,
    }
}

impl ToolAccessPolicy for ToolAccessScope {
    fn check_access(
        &self,
        tool_name: &str,
        domain: &MutationDomain,
        workdir: &Path,
    ) -> Result<(), String> {
        let concurrency_domain =
            ConcurrencyDomain::from_legacy(domain.clone(), workdir.to_path_buf());
        let is_mutating = matches!(
            domain,
            MutationDomain::WorkspacePaths(_) | MutationDomain::WorkspaceGlobal
        );
        self.check_concurrency_access(tool_name, &concurrency_domain, is_mutating, workdir)
    }

    fn check_concurrency_access(
        &self,
        tool_name: &str,
        domain: &ConcurrencyDomain,
        is_mutating: bool,
        workdir: &Path,
    ) -> Result<(), String> {
        if !self.allowed_tools.contains(tool_name) {
            return Err(format!(
                "tool '{tool_name}' is not in worker ToolAccessScope"
            ));
        }
        match domain {
            ConcurrencyDomain::InternalStateOnly
            | ConcurrencyDomain::LocalStoreRead
            | ConcurrencyDomain::NetworkReadOnly { .. }
            | ConcurrencyDomain::DesktopScreenRead
            | ConcurrencyDomain::WorkspaceRead { .. } => Ok(()),
            ConcurrencyDomain::BrowserTab { .. } => {
                if self.read_only_only && is_mutating {
                    Err(format!(
                        "read-only worker scope forbids mutating browser tool '{tool_name}'"
                    ))
                } else {
                    Ok(())
                }
            }
            ConcurrencyDomain::NetworkMutating { .. } => {
                if self.read_only_only {
                    Err(format!(
                        "read-only worker scope forbids mutating network tool '{tool_name}'"
                    ))
                } else {
                    Ok(())
                }
            }
            ConcurrencyDomain::DesktopInputExclusive => {
                if self.read_only_only {
                    Err(format!(
                        "read-only worker scope forbids desktop input tool '{tool_name}'"
                    ))
                } else {
                    Ok(())
                }
            }
            ConcurrencyDomain::WorkspaceWritePaths { paths, .. } => {
                if self.read_only_only {
                    return Err(format!(
                        "read-only worker scope forbids mutating tool '{tool_name}'"
                    ));
                }
                if !self.writable_paths.is_empty() {
                    // A lexical descendant of a leased path must not turn into
                    // a different grant through an intermediate symlink/junction.
                    let mut resolved_roots = Vec::new();
                    for root in &self.writable_paths {
                        let full = workdir.join(root);
                        for ancestor in full
                            .ancestors()
                            .take_while(|p| !p.as_os_str().is_empty() && *p != workdir)
                        {
                            if std::fs::symlink_metadata(ancestor)
                                .is_ok_and(|m| m.file_type().is_symlink())
                            {
                                return Err(format!(
                                    "writable path traverses a link: {}",
                                    root.display()
                                ));
                            }
                        }
                        resolved_roots.push(resolve_target_path(workdir, root));
                    }
                    for p in paths {
                        if !is_within_allowed_roots(p, &resolved_roots) {
                            return Err(format!(
                                "path '{}' is outside leased writable_paths",
                                p.display()
                            ));
                        }
                    }
                }
                Ok(())
            }
            ConcurrencyDomain::WorkspaceGlobal { .. } => {
                if self.read_only_only {
                    if self.allow_verification_shell
                        && matches!(tool_name, "shell_command" | "exec_command")
                    {
                        // VerificationShellPolicy on ToolContext enforces the strict allowlist
                        // and pre/post cleanliness check.
                        Ok(())
                    } else {
                        Err(format!(
                            "read-only worker scope forbids global mutating tool '{tool_name}'"
                        ))
                    }
                } else if !self.writable_paths.is_empty() {
                    Err(format!(
                        "global mutating tool '{tool_name}' cannot be confined to leased paths"
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetSlice {
    pub max_tokens: u64,
    pub max_tool_calls: usize,
    pub max_steps: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkPacket {
    pub packet_id: String,
    pub run_id: String,
    pub route_id: String,
    pub node_id: String,
    pub archetype: WorkerArchetype,
    pub objective: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    pub tool_scope: ToolAccessScope,
    pub budget_slice: BudgetSlice,
    pub spawn_policy: SpawnPolicy,
    pub context_brief: String,
    pub required_receipts: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub receipt_id: String,
    pub run_id: String,
    pub worker_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub command: Option<String>,
    pub workdir: Option<String>,
    pub workspace_fingerprint_after: Option<String>,
    pub workspace_remained_clean: Option<bool>,
    pub raw_output_artifact_id: Option<String>,
    pub output_sha256: String,
    pub recorded_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MathProofLevel {
    FormalProof,
    SymbolicIdentity,
    NumericSample,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceKind {
    FileLineCitation {
        path: PathBuf,
        start_line: usize,
        end_line: usize,
        excerpt_sha256: String,
    },
    CommandReceipt {
        receipt_id: String,
        command: String,
        exit_code: i32,
    },
    PatchDiffReceipt {
        receipt_id: String,
        affected_paths: Vec<PathBuf>,
        diff_artifact_id: Option<String>,
    },
    MathVerification {
        level: MathProofLevel,
        tool: String,
        statement: String,
        artifact_id: Option<String>,
    },
    Counterexample {
        target_hypothesis: String,
        description: String,
        witness: String,
    },
    WebCitation {
        url: String,
        #[serde(default)]
        title: Option<String>,
        fetched_at_ms: u64,
        content_sha256: String,
        #[serde(default)]
        artifact_id: Option<String>,
    },
    VisualObservation {
        source: String,
        artifact_id: String,
        #[serde(default)]
        mime_type: Option<String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        caption: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub evidence_id: String,
    pub receipt_id: Option<String>,
    pub kind: EvidenceKind,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRecord {
    pub claim_id: String,
    pub statement: String,
    #[serde(default)]
    pub supporting_evidence_ids: Vec<String>,
    pub confidence_bps: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockerSeverity {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerRecord {
    pub blocker_id: String,
    pub route_id: String,
    pub description: String,
    pub severity: BlockerSeverity,
    pub resolved: bool,
    pub resolution_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGapRecord {
    pub gap_id: String,
    pub worker_id: String,
    pub requested_capability: String,
    pub current_tier: ExecutionTier,
    pub requested_tier: ExecutionTier,
    pub justification: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NextAction {
    ContinueRoute {
        route_id: String,
        note: String,
    },
    RequestVerification {
        route_id: String,
    },
    InvokeRepair {
        route_id: String,
        reason: String,
    },
    ForkRoute {
        parent_route_id: String,
        hypothesis: String,
    },
    ProposeFinal {
        route_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerReport {
    pub report_id: String,
    pub worker_id: String,
    pub route_id: String,
    pub node_id: String,
    pub archetype: WorkerArchetype,
    pub summary: String,
    #[serde(default)]
    pub claims: Vec<ClaimRecord>,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub receipt_ids: Vec<String>,
    /// Required field: workers must explicitly declare remaining gaps (even if empty `[]`).
    pub remaining_gaps: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<BlockerRecord>,
    #[serde(default)]
    pub proposed_next_actions: Vec<NextAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationVerdict {
    pub verdict_id: String,
    pub verifier_id: String,
    pub route_id: String,
    pub passed: bool,
    /// Fixed-point verification score in basis points (0..=10000).
    pub score_bps: u16,
    pub verified_workspace_fingerprint: String,
    pub workspace_remained_clean: bool,
    #[serde(default)]
    pub checked_criteria: Vec<String>,
    #[serde(default)]
    pub missing_criteria: Vec<String>,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub receipt_ids: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub blocking_issues: Vec<String>,
    #[serde(default)]
    pub stale: bool,
    pub stale_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegativeMemoryEntry {
    pub entry_id: String,
    pub route_id: String,
    pub signature_hash: String,
    pub failure_kind: String,
    pub reason: String,
    pub artifact_id: Option<String>,
    pub recorded_at_ms: u64,
}
