use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::LazyLock;

use openo1_protocol::OrchestrationProfileKind;
use openo1_tools::sha256_hex;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;

use crate::state::FinalCandidate;
use crate::state::SharedState;
use crate::types::BlockerSeverity;
use crate::types::EvidenceKind;
use crate::types::MathProofLevel;
use crate::types::ProblemMap;
use crate::types::TaskKind;
use crate::types::VerificationMode;
use crate::types::WorkerArchetype;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateDecision {
    pub gate_name: String,
    pub passed: bool,
    pub score_bps: u16,
    pub reason: String,
    #[serde(default)]
    pub missing_items: Vec<String>,
}

/// Swarm and Pro execute the declared branches. Registered workflows own their graph.
pub(crate) fn uses_branch_plan(state: &SharedState) -> bool {
    matches!(state.profile.kind, OrchestrationProfileKind::Pro | OrchestrationProfileKind::Swarm)
        && state.workflow_checkpoint.is_none()
}

/// Indices refer to the original declaration order. Keep the ready queue
/// ordered even when several predecessors finish in an arbitrary order.
pub(crate) struct BranchGraph {
    incoming: Vec<usize>,
    successors: Vec<Vec<usize>>,
    ready: BTreeSet<usize>,
    order: Vec<usize>,
    remaining: usize,
}

impl BranchGraph {
    pub(crate) fn checked(map: &ProblemMap) -> Result<Self, String> {
        let branches = &map.independent_branches;
        let mut ids = HashMap::with_capacity(branches.len());
        for (index, branch) in branches.iter().enumerate() {
            let id = branch.branch_id.as_str();
            if id.trim().is_empty() {
                return Err(format!(
                    "independent_branches[{index}] has a blank branch_id"
                ));
            }
            if ids.insert(id, index).is_some() {
                return Err(format!("duplicate branch_id '{id}'"));
            }
            if !matches!(
                branch.archetype,
                WorkerArchetype::Implementer
                    | WorkerArchetype::Investigator
                    | WorkerArchetype::MathProver
            ) {
                return Err(format!(
                    "branch '{id}' requires an execution archetype (implementer, investigator or math_prover)"
                ));
            }
        }
        let mut successors = vec![Vec::new(); branches.len()];
        let mut incoming = Vec::with_capacity(branches.len());
        let mut roots = Vec::new();
        for (index, branch) in branches.iter().enumerate() {
            incoming.push(branch.depends_on.len());
            if branch.depends_on.is_empty() {
                roots.push(index);
            }
            for dependency in &branch.depends_on {
                let Some(&parent) = ids.get(dependency.as_str()) else {
                    return Err(format!(
                        "branch '{}' depends on unknown branch '{dependency}'",
                        branch.branch_id
                    ));
                };
                successors[parent].push(index);
            }
        }

        // Validate *every* component before dispatching even a single root.
        // Kahn's algorithm also handles long chains without recursive calls.
        let mut counts = incoming.clone();
        let mut queue = roots.clone();
        let mut next = 0;
        while let Some(&parent) = queue.get(next) {
            next += 1;
            for &child in &successors[parent] {
                counts[child] -= 1;
                if counts[child] == 0 {
                    queue.push(child);
                }
            }
        }
        if let Some(index) = counts.iter().position(|&count| count != 0) {
            return Err(format!(
                "cycle in depends_on blocks branch '{}'",
                branches[index].branch_id
            ));
        }
        Ok(Self {
            incoming,
            successors,
            ready: roots.into_iter().collect(),
            order: queue,
            remaining: branches.len(),
        })
    }

    /// Checkpoint entries can arrive in any order. A stale predecessor
    /// invalidates its descendants even if they have matching old reports.
    pub(crate) fn restore(
        &mut self,
        reports: &mut [Option<usize>],
        cancelled: &[bool],
    ) -> Result<(), String> {
        for index in std::mem::take(&mut self.order) {
            if !self.ready.contains(&index) {
                reports[index] = None;
            } else if reports[index].is_some() {
                self.finish(index, true)?;
            } else if cancelled[index] && self.successors[index].is_empty() {
                // A user-initiated resume may retry a cancelled prerequisite,
                // but its dependents must still wait for a new report.
                self.finish(index, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn ready(&self) -> impl Iterator<Item = usize> + '_ {
        self.ready.iter().copied()
    }

    pub(crate) fn is_finished(&self, index: usize) -> bool {
        self.incoming[index] == 0 && !self.ready.contains(&index)
    }

    pub(crate) fn finished(&self) -> bool {
        self.remaining == 0
    }

    /// Only an admitted report unlocks successors. A cancelled independent
    /// sibling can be omitted, but cannot substitute for a prerequisite.
    pub(crate) fn finish(&mut self, index: usize, completed: bool) -> Result<(), String> {
        if !self.ready.contains(&index) {
            return Err("分支尚未就绪，或已被重复接纳。".into());
        }
        if !completed && !self.successors[index].is_empty() {
            return Err("用户取消了后续任务依赖的分支，已停止派发。".into());
        }
        self.ready.remove(&index);
        self.remaining -= 1;
        for &child in &self.successors[index] {
            self.incoming[child] -= 1;
            if self.incoming[child] == 0 {
                self.ready.insert(child);
            }
        }
        Ok(())
    }
}

/// Gate 1: Blocks non-trivial tasks from bypassing explicit problem structuring.
pub struct DecompositionGate;

impl DecompositionGate {
    pub fn evaluate(state: &SharedState) -> GateDecision {
        let Some(map) = &state.problem_map else {
            return GateDecision {
                gate_name: "decomposition_gate".to_string(),
                passed: false,
                score_bps: 0,
                reason: "ProblemMap is required before executing a non-trivial task".to_string(),
                missing_items: vec!["problem_map".to_string()],
            };
        };

        let mut missing = Vec::new();
        if map.objectives.is_empty() {
            missing.push("objectives".to_string());
        }
        if map.evidence_needs.is_empty() {
            missing.push("evidence_needs".to_string());
        }
        if state.goal.verification_mode != VerificationMode::NoneRequired
            && map.verification_needs.is_empty()
        {
            missing.push("verification_needs".to_string());
        }
        if map.independent_branches.len() <= 1
            && map
                .single_branch_justification
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            missing.push("independent_branches or single_branch_justification".to_string());
        }
        if state.is_swarm()
            && let Err(error) = crate::swarm::validate_team(map)
        {
            missing.push(error);
        } else if uses_branch_plan(state)
            && let Err(error) = BranchGraph::checked(map)
        {
            missing.push(error);
        }

        if missing.is_empty() {
            GateDecision {
                gate_name: "decomposition_gate".to_string(),
                passed: true,
                score_bps: 10_000,
                reason: format!(
                    "ProblemMap valid ({} objectives, {} branches, {} verification needs)",
                    map.objectives.len(),
                    map.independent_branches.len(),
                    map.verification_needs.len()
                ),
                missing_items: Vec::new(),
            }
        } else {
            GateDecision {
                gate_name: "decomposition_gate".to_string(),
                passed: false,
                score_bps: 2500,
                reason: format!("Invalid ProblemMap: {}", missing.join(", ")),
                missing_items: missing,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchingPressure {
    pub score_bps: u16,
    pub independent_branch_count: usize,
    pub competing_hypotheses_count: usize,
    pub distinct_archetype_count: usize,
    pub requires_independent_verifier: bool,
    pub factors: Vec<String>,
}

impl BranchingPressure {
    pub fn compute(map: &ProblemMap, verification_mode: VerificationMode) -> Self {
        let mut score: u32 = 0;
        let mut factors = Vec::new();

        let branch_count = map.independent_branches.len();
        if branch_count >= 2 {
            let add = ((branch_count.min(4) - 1) as u32) * 2500;
            score += add;
            factors.push(format!("{branch_count} independent branches (+{add}bps)"));
        }

        let hyp_count = map.hypotheses.len();
        if hyp_count >= 2 {
            let add = ((hyp_count.min(3) - 1) as u32) * 1500;
            score += add;
            factors.push(format!("{hyp_count} competing hypotheses (+{add}bps)"));
        }

        let archetypes: BTreeSet<WorkerArchetype> = map
            .independent_branches
            .iter()
            .map(|b| b.archetype)
            .collect();
        if archetypes.len() >= 2 {
            score += 1500;
            factors.push(format!(
                "{} distinct worker domains (+1500bps)",
                archetypes.len()
            ));
        }

        let requires_verifier = verification_mode != VerificationMode::NoneRequired
            || !map.verification_needs.is_empty();
        if requires_verifier {
            score += 1500;
            factors.push("independent verification required (+1500bps)".to_string());
        }

        if !map.risks.is_empty() {
            score += 1000;
            factors.push(format!("{} explicit risks (+1000bps)", map.risks.len()));
        }

        Self {
            score_bps: u16::try_from(score.min(10_000)).unwrap_or(10_000),
            independent_branch_count: branch_count,
            competing_hypotheses_count: hyp_count,
            distinct_archetype_count: archetypes.len(),
            requires_independent_verifier: requires_verifier,
            factors,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DelegationPlan {
    SingleWorker {
        archetype: WorkerArchetype,
        requires_independent_verifier: bool,
        reason: String,
    },
    FanOut {
        branch_ids: Vec<String>,
        max_parallel: usize,
        requires_independent_verifier: bool,
        reason: String,
    },
}

/// Gate 2: Converts ProblemMap + BranchingPressure + Budget headroom into execution topology.
pub struct DelegationGate;

impl DelegationGate {
    pub fn evaluate(state: &SharedState) -> (GateDecision, DelegationPlan) {
        if state.is_boost()
            && let Some(session) = state.boost.as_deref()
        {
            let role = crate::BoostRoute::from_goal(&state.goal).specialist();
            return (
                GateDecision {
                    gate_name: "delegation_gate".into(),
                    passed: role.is_some(),
                    score_bps: if role.is_some() { 10_000 } else { 0 },
                    reason: if role.is_some() {
                        session.reason.clone()
                    } else {
                        "当前任务没有可用的专员路线，已停止派发。".into()
                    },
                    missing_items: Vec::new(),
                },
                DelegationPlan::SingleWorker {
                    archetype: role.unwrap_or(WorkerArchetype::Investigator),
                    requires_independent_verifier: true,
                    reason: session.reason.clone(),
                },
            );
        }
        let Some(map) = &state.problem_map else {
            return (
                GateDecision {
                    gate_name: "delegation_gate".to_string(),
                    passed: false,
                    score_bps: 0,
                    reason: "cannot evaluate delegation without ProblemMap".to_string(),
                    missing_items: vec!["problem_map".to_string()],
                },
                DelegationPlan::SingleWorker {
                    archetype: default_archetype_for(state.goal.task_kind),
                    requires_independent_verifier: state.goal.verification_mode
                        != VerificationMode::NoneRequired,
                    reason: "missing problem map fallback".to_string(),
                },
            );
        };

        let pressure = BranchingPressure::compute(map, state.goal.verification_mode);
        let avail_tokens = state
            .budget
            .available_tokens_for(WorkerArchetype::Implementer);
        let avail_calls = state
            .budget
            .available_tool_calls_for(WorkerArchetype::Implementer);

        // Only expand to multi-worker fan-out when independent branches exist, pressure
        // exceeds threshold, AND remaining non-verifier budget justifies parallel execution.
        let has_budget_headroom = avail_tokens >= 4_000 && avail_calls >= 4;
        if pressure.score_bps >= state.profile.branching_threshold_bps
            && map.independent_branches.len() >= 2
            && has_budget_headroom
        {
            let branch_ids: Vec<String> = map
                .independent_branches
                .iter()
                .map(|b| b.branch_id.clone())
                .collect();
            let max_parallel = branch_ids
                .len()
                .min(state.profile.max_parallel_workers.max(1));
            let reason = format!(
                "branching pressure {}bps >= threshold {}bps with {} independent branches",
                pressure.score_bps,
                state.profile.branching_threshold_bps,
                branch_ids.len()
            );
            (
                GateDecision {
                    gate_name: "delegation_gate".to_string(),
                    passed: true,
                    score_bps: pressure.score_bps,
                    reason: reason.clone(),
                    missing_items: Vec::new(),
                },
                DelegationPlan::FanOut {
                    branch_ids,
                    max_parallel,
                    requires_independent_verifier: pressure.requires_independent_verifier,
                    reason,
                },
            )
        } else {
            let archetype = map
                .independent_branches
                .first()
                .map(|b| b.archetype)
                .unwrap_or_else(|| default_archetype_for(state.goal.task_kind));
            let reason = if !has_budget_headroom && map.independent_branches.len() >= 2 {
                "budget headroom insufficient for multi-worker fan-out; serializing to single worker"
                    .to_string()
            } else {
                format!(
                    "branching pressure {}bps below threshold {}bps or single branch",
                    pressure.score_bps, state.profile.branching_threshold_bps
                )
            };
            (
                GateDecision {
                    gate_name: "delegation_gate".to_string(),
                    passed: true,
                    score_bps: pressure.score_bps,
                    reason: reason.clone(),
                    missing_items: Vec::new(),
                },
                DelegationPlan::SingleWorker {
                    archetype,
                    requires_independent_verifier: pressure.requires_independent_verifier,
                    reason,
                },
            )
        }
    }
}

fn default_archetype_for(kind: TaskKind) -> WorkerArchetype {
    match kind {
        TaskKind::Coding | TaskKind::Mixed => WorkerArchetype::Implementer,
        TaskKind::Investigation | TaskKind::DeepResearch => WorkerArchetype::Investigator,
        TaskKind::MathProof => WorkerArchetype::MathProver,
    }
}

/// Two-stage repeat protection: Stage 1 soft warning, Stage 2 hard block forcing pivot/fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoRepeatDecision {
    Allow,
    SoftWarn {
        signature_hash: String,
        prior_occurrences: usize,
        warning: String,
    },
    HardBlockForcePivot {
        signature_hash: String,
        prior_occurrences: usize,
        reason: String,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoRepeatGuard {
    seen_signatures: Vec<String>,
}

impl NoRepeatGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signature_for(route_hypothesis: &str, target_action: &str) -> String {
        let normalized = format!(
            "{}::{}",
            route_hypothesis.trim().to_ascii_lowercase(),
            target_action.trim().to_ascii_lowercase()
        );
        sha256_hex(normalized.as_bytes())
    }

    pub fn check_and_record(
        &mut self,
        signature_hash: &str,
        state: &SharedState,
    ) -> NoRepeatDecision {
        let in_negative_memory = state
            .negative_memory
            .iter()
            .filter(|e| e.signature_hash == signature_hash)
            .count();
        let in_guard = self
            .seen_signatures
            .iter()
            .filter(|s| s.as_str() == signature_hash)
            .count();
        let prior = in_negative_memory + in_guard;

        self.seen_signatures.push(signature_hash.to_string());

        match prior {
            0 => NoRepeatDecision::Allow,
            1 => NoRepeatDecision::SoftWarn {
                signature_hash: signature_hash.to_string(),
                prior_occurrences: prior,
                warning: "Action/route signature already attempted once; must change hypothesis or evidence source before retrying".to_string(),
            },
            _ => NoRepeatDecision::HardBlockForcePivot {
                signature_hash: signature_hash.to_string(),
                prior_occurrences: prior,
                reason: "Repeated failed route/action signature blocked by two-stage NoRepeatGuard; forcing RepairPlanner or ForkNewRoute".to_string(),
            },
        }
    }
}

/// Objective progress snapshot tracked across rounds (never trusts prose self-reports).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressMetricSnapshot {
    pub round: usize,
    pub verified_evidence_count: usize,
    pub unique_receipt_count: usize,
    pub resolved_blocker_count: usize,
    pub workspace_fingerprint: String,
    pub passing_verdict_count: usize,
}

impl ProgressMetricSnapshot {
    pub fn capture(round: usize, state: &SharedState) -> Self {
        let fp = state
            .active_route()
            .map(|r| r.latest_workspace_fingerprint.clone())
            .unwrap_or_default();
        let resolved_blockers = state.blockers.values().filter(|b| b.resolved).count();
        let passing_verdicts = state
            .verdicts
            .iter()
            .filter(|v| v.passed && !v.stale)
            .count();
        Self {
            round,
            verified_evidence_count: state.evidence.len(),
            unique_receipt_count: state.runtime_receipts.len(),
            resolved_blocker_count: resolved_blockers,
            workspace_fingerprint: fp,
            passing_verdict_count: passing_verdicts,
        }
    }

    pub fn progressed_over(&self, older: &Self) -> bool {
        self.verified_evidence_count > older.verified_evidence_count
            || self.resolved_blocker_count > older.resolved_blocker_count
            || self.passing_verdict_count > older.passing_verdict_count
            || self.workspace_fingerprint != older.workspace_fingerprint
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagnationDetector {
    history: Vec<ProgressMetricSnapshot>,
}

impl StagnationDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, snap: ProgressMetricSnapshot) {
        self.history.push(snap);
    }

    pub fn is_stagnated(&self, window: usize) -> bool {
        let win = window.max(2);
        if self.history.len() < win {
            return false;
        }
        let recent = &self.history[self.history.len() - win..];
        let baseline = &recent[0];
        let latest = &recent[recent.len() - 1];
        !latest.progressed_over(baseline)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReorganizationAction {
    ProceedToSynthesis,
    Continue {
        guidance: Option<String>,
    },
    InvokeRepairPlanner {
        route_id: String,
        blocker_ids: Vec<String>,
        guidance: String,
    },
    ForkNewRoute {
        parent_route_id: String,
        new_hypothesis: String,
        archive_diff_artifact_id: Option<String>,
        rollback_to_snapshot_id: String,
    },
    TerminateForBudget {
        reason: String,
    },
}

/// Gate 3: Dynamically adapts workflow on failure, contradiction, repeat, or stagnation.
pub struct ReorganizationGate;

impl ReorganizationGate {
    pub fn evaluate(
        state: &SharedState,
        proposed_signature: Option<&str>,
        no_repeat: &mut NoRepeatGuard,
        stagnation: &StagnationDetector,
    ) -> (GateDecision, ReorganizationAction) {
        // Check if active route already passes verification and has no critical blockers.
        let term = TerminationGate::evaluate_readiness(state);
        if term.passed {
            return (
                GateDecision {
                    gate_name: "reorganization_gate".to_string(),
                    passed: true,
                    score_bps: 10_000,
                    reason: "Active route verified and ready for synthesis".to_string(),
                    missing_items: Vec::new(),
                },
                ReorganizationAction::ProceedToSynthesis,
            );
        }

        // Check budget exhaustion before attempting more work
        if state.budget.is_wall_time_exhausted()
            || state
                .budget
                .available_tokens_for(WorkerArchetype::Implementer)
                == 0
        {
            let reason = "non-verifier execution budget exhausted; preserving verifier reserve for honest wrap-up".to_string();
            return (
                GateDecision {
                    gate_name: "reorganization_gate".to_string(),
                    passed: false,
                    score_bps: 0,
                    reason: reason.clone(),
                    missing_items: vec!["execution_budget".to_string()],
                },
                ReorganizationAction::TerminateForBudget { reason },
            );
        }

        let active_route_id = state.active_route_id.clone();
        let active_route = state.active_route();
        let base_snapshot = active_route
            .map(|r| r.base_snapshot_id.clone())
            .unwrap_or_default();
        let latest_diff_art = active_route.and_then(|r| r.diff_artifact_ids.last().cloned());

        // 1. Two-stage NoRepeatGuard
        if let Some(sig) = proposed_signature {
            match no_repeat.check_and_record(sig, state) {
                NoRepeatDecision::Allow => {}
                NoRepeatDecision::SoftWarn { warning, .. } => {
                    return (
                        GateDecision {
                            gate_name: "reorganization_gate".to_string(),
                            passed: true,
                            score_bps: 6000,
                            reason: warning.clone(),
                            missing_items: Vec::new(),
                        },
                        ReorganizationAction::Continue {
                            guidance: Some(warning),
                        },
                    );
                }
                NoRepeatDecision::HardBlockForcePivot { reason, .. } => {
                    let forks_used = state.routes.len().saturating_sub(1);
                    if forks_used < state.profile.max_route_forks {
                        return (
                            GateDecision {
                                gate_name: "reorganization_gate".to_string(),
                                passed: false,
                                score_bps: 2000,
                                reason: reason.clone(),
                                missing_items: vec!["new_hypothesis_route".to_string()],
                            },
                            ReorganizationAction::ForkNewRoute {
                                parent_route_id: active_route_id,
                                new_hypothesis: format!(
                                    "Alternative route after repeat block: {reason}"
                                ),
                                archive_diff_artifact_id: latest_diff_art,
                                rollback_to_snapshot_id: base_snapshot,
                            },
                        );
                    }
                    return (
                        GateDecision {
                            gate_name: "reorganization_gate".to_string(),
                            passed: false,
                            score_bps: 2000,
                            reason: reason.clone(),
                            missing_items: vec!["repair_plan".to_string()],
                        },
                        ReorganizationAction::InvokeRepairPlanner {
                            route_id: active_route_id,
                            blocker_ids: unresolved_blocker_ids(state),
                            guidance: reason,
                        },
                    );
                }
            }
        }

        // 2. Objective StagnationDetector
        if stagnation.is_stagnated(state.profile.stagnation_window) {
            let reason = format!(
                "Objective stagnation detected over last {} rounds without new evidence, resolved blockers, or workspace progress",
                state.profile.stagnation_window
            );
            let forks_used = state.routes.len().saturating_sub(1);
            if forks_used < state.profile.max_route_forks {
                return (
                    GateDecision {
                        gate_name: "reorganization_gate".to_string(),
                        passed: false,
                        score_bps: 2500,
                        reason: reason.clone(),
                        missing_items: vec!["fork_new_route".to_string()],
                    },
                    ReorganizationAction::ForkNewRoute {
                        parent_route_id: active_route_id,
                        new_hypothesis: "Forked route to escape objective stagnation".to_string(),
                        archive_diff_artifact_id: latest_diff_art,
                        rollback_to_snapshot_id: base_snapshot,
                    },
                );
            }
            return (
                GateDecision {
                    gate_name: "reorganization_gate".to_string(),
                    passed: false,
                    score_bps: 2500,
                    reason: reason.clone(),
                    missing_items: vec!["repair_plan".to_string()],
                },
                ReorganizationAction::InvokeRepairPlanner {
                    route_id: active_route_id,
                    blocker_ids: unresolved_blocker_ids(state),
                    guidance: reason,
                },
            );
        }

        // 3. Failed verdict or unresolved high/critical blockers -> RepairPlanner
        let latest_verdict_failed = state
            .latest_valid_verdict_for(&active_route_id)
            .is_some_and(|v| !v.passed || !v.workspace_remained_clean);
        let severe_blockers = unresolved_gate_blocker_ids(state);

        if latest_verdict_failed || !severe_blockers.is_empty() {
            let reason = if latest_verdict_failed {
                "Latest verification verdict failed or dirtied workspace; invoking RepairPlanner"
                    .to_string()
            } else {
                format!(
                    "{} unresolved high/critical blockers; invoking RepairPlanner",
                    severe_blockers.len()
                )
            };
            return (
                GateDecision {
                    gate_name: "reorganization_gate".to_string(),
                    passed: false,
                    score_bps: 4000,
                    reason: reason.clone(),
                    missing_items: severe_blockers.clone(),
                },
                ReorganizationAction::InvokeRepairPlanner {
                    route_id: active_route_id,
                    blocker_ids: severe_blockers,
                    guidance: reason,
                },
            );
        }

        (
            GateDecision {
                gate_name: "reorganization_gate".to_string(),
                passed: true,
                score_bps: 7500,
                reason: "Progressing normally; continuing execution/verification cycle".to_string(),
                missing_items: Vec::new(),
            },
            ReorganizationAction::Continue { guidance: None },
        )
    }
}

fn unresolved_blocker_ids(state: &SharedState) -> Vec<String> {
    state
        .blockers
        .values()
        .filter(|b| !b.resolved)
        .map(|b| b.blocker_id.clone())
        .collect()
}

fn unresolved_gate_blocker_ids(state: &SharedState) -> Vec<String> {
    let delegated = state.is_boost();
    state
        .blockers
        .values()
        .filter(|b| {
            !b.resolved
                && if delegated {
                    b.route_id == state.active_route_id
                } else {
                    matches!(
                        b.severity,
                        BlockerSeverity::High | BlockerSeverity::Critical
                    )
                }
        })
        .map(|b| b.blocker_id.clone())
        .collect()
}

/// Gate 4: Prevents premature completion without verified fingerprint & clean workspace.
pub struct TerminationGate;

impl TerminationGate {
    /// Checks whether the active route has satisfied verification & evidence preconditions.
    pub fn evaluate_readiness(state: &SharedState) -> GateDecision {
        let mut missing = Vec::new();
        let Some(route) = state.active_route() else {
            return GateDecision {
                gate_name: "termination_gate".to_string(),
                passed: false,
                score_bps: 0,
                reason: "no active route exists".to_string(),
                missing_items: vec!["active_route".to_string()],
            };
        };

        if state.workflow_invocations.values().any(|call| {
            call.route_id == route.route_id && call.status != crate::WorkflowStatus::Completed
        }) {
            missing.push("unfinished or unsuccessful workflow invocation".to_string());
        }
        if state.is_boost() {
            match state.specialist_report() {
                None => missing.push("缺少本轮专员报告与回执归属。".into()),
                Some(report) => missing.extend(report.remaining_gaps.iter().cloned()),
            }
            if let Some(session) = state.boost.as_deref()
                && session.delivered < session.steering.len()
            {
                missing.push("有新的用户要求待专员处理。".into());
            }
            if let Some(verdict) = state.latest_valid_verdict_for(&route.route_id) {
                missing.extend(verdict.blocking_issues.iter().cloned());
            }
        }
        let severe_blockers = unresolved_gate_blocker_ids(state);
        if !severe_blockers.is_empty() {
            missing.push(format!(
                "unresolved blockers: {}",
                severe_blockers.join(", ")
            ));
        }

        // Check for unaddressed counterexamples against active route or recorded claims
        let check = state.latest_valid_verdict_for(&route.route_id);
        let has_counterexample = state.active_counterexamples().any(|ev| {
            !state.is_boost()
                || !check.is_some_and(|v| {
                    v.passed
                        && v.checked_criteria
                            .contains(&format!("counterexample:{}", ev.evidence_id))
                })
        });
        if has_counterexample {
            missing.push("unaddressed counterexample against active route".to_string());
        }

        let mut explicit_criteria = state.goal.explicit_criteria_ids();
        if let Some(session) = state.boost.as_deref() {
            explicit_criteria.extend((1..=session.steering.len()).map(|n| format!("update_{n}")));
        }

        if state.goal.verification_mode != VerificationMode::NoneRequired {
            match state.latest_valid_verdict_for(&route.route_id) {
                None => {
                    missing.push("non-stale independent VerificationVerdict".to_string());
                }
                Some(verdict) => {
                    if !verdict.passed {
                        missing.push(format!("verification failed: {}", verdict.summary));
                    }
                    if verdict.verified_workspace_fingerprint != route.latest_workspace_fingerprint
                    {
                        missing.push(format!(
                            "workspace fingerprint drift: verified '{}' != current '{}'",
                            verdict.verified_workspace_fingerprint,
                            route.latest_workspace_fingerprint
                        ));
                    }
                    if !verdict.workspace_remained_clean {
                        missing.push(
                            "verification dirtied workspace (workspace_remained_clean=false)"
                                .to_string(),
                        );
                    }
                    if route.author_worker_ids.contains(&verdict.verifier_id) {
                        missing.push("verifier must be independent of route authors".to_string());
                    }
                    for crit in &explicit_criteria {
                        if !verdict.checked_criteria.contains(crit) {
                            missing.push(format!("unchecked explicit criterion '{crit}'"));
                        }
                    }
                    if !verdict.missing_criteria.is_empty() {
                        missing.push(format!(
                            "verdict reported missing criteria: {}",
                            verdict.missing_criteria.join(", ")
                        ));
                    }
                    if state.goal.verification_mode == VerificationMode::FormalOrSymbolic
                        || (state.goal.task_kind == TaskKind::MathProof
                            && state.goal.verification_mode == VerificationMode::Hybrid)
                    {
                        let has_formal_or_symbolic = verdict.evidence_ids.iter().any(|eid| {
                            state.evidence.get(eid).is_some_and(|ev| {
                                matches!(
                                    ev.kind,
                                    EvidenceKind::MathVerification {
                                        level: MathProofLevel::FormalProof
                                            | MathProofLevel::SymbolicIdentity,
                                        ..
                                    }
                                )
                            })
                        });
                        if !has_formal_or_symbolic {
                            missing.push(
                                "FormalOrSymbolic mode requires FormalProof or SymbolicIdentity evidence"
                                    .to_string(),
                            );
                        }
                    }
                }
            }
        }

        if missing.is_empty() {
            let score = state
                .latest_valid_verdict_for(&route.route_id)
                .map(|v| v.score_bps)
                .unwrap_or(10_000);
            GateDecision {
                gate_name: "termination_gate".to_string(),
                passed: true,
                score_bps: score,
                reason: "All explicit criteria, clean workspace verification, and fingerprint invariants satisfied".to_string(),
                missing_items: Vec::new(),
            }
        } else {
            GateDecision {
                gate_name: "termination_gate".to_string(),
                passed: false,
                score_bps: 0,
                reason: format!("TerminationGate blocked: {}", missing.join("; ")),
                missing_items: missing,
            }
        }
    }

    pub fn evaluate_final(state: &SharedState) -> GateDecision {
        let readiness = Self::evaluate_readiness(state);
        if !readiness.passed {
            return readiness;
        }
        let Some(candidate) = &state.final_candidate else {
            return GateDecision {
                gate_name: "termination_gate".to_string(),
                passed: false,
                score_bps: 0,
                reason: "missing synthesized FinalCandidate".to_string(),
                missing_items: vec!["final_candidate".to_string()],
            };
        };
        let post_synth = PostSynthesisVerifierGate::evaluate(state, candidate);
        if !post_synth.passed {
            return post_synth;
        }
        readiness
    }
}

/// Post-Synthesis VerifierGate: ensures synthesized final answer only cites real
/// runtime receipts/evidence and matches the verified workspace fingerprint.
pub struct PostSynthesisVerifierGate;

/// Ordinary Boost can reuse a specialist's worker ID across dispatches. Only
/// the approved verdict carries the checked subset for this publication.
/// Never reconstruct this set from the worker ID or the global receipt log.
struct ApprovedCitations<'a> {
    receipts: HashSet<&'a str>,
    evidence: HashSet<&'a str>,
}

impl<'a> ApprovedCitations<'a> {
    fn current(state: &'a SharedState, candidate: &FinalCandidate) -> Option<Self> {
        let route = state.active_route()?;
        let report = state.specialist_report()?;
        let verdict = state.latest_valid_verdict_for(&route.route_id)?;
        if candidate.route_id != route.route_id
            || report.route_id != route.route_id
            || !state.boost.as_ref()?.verified
            || report.node_id != format!("r{}_single", state.current_round.checked_sub(1)?)
            || !verdict.passed
            || !verdict.workspace_remained_clean
            || verdict.verified_workspace_fingerprint != route.latest_workspace_fingerprint
            || !verdict.blocking_issues.is_empty()
            || !verdict.missing_criteria.is_empty()
        {
            return None;
        }
        Some(Self {
            receipts: verdict.receipt_ids.iter().map(String::as_str).collect(),
            evidence: verdict.evidence_ids.iter().map(String::as_str).collect(),
        })
    }

    fn check_markers(&self, state: &SharedState, answer: &str, issues: &mut Vec<String>) {
        // Evidence IDs are model-selected. Explicit markers can name any ID,
        // while arbitrary bare words in prose must not become citations.
        static MARKER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\[(?:runtime_)?(evidence|receipt)_id\s*[:=：]\s*([^\]\r\n]*)\]")
                .expect("valid citation marker")
        });
        for captures in MARKER.captures_iter(answer) {
            let id = captures[2].trim();
            let allowed = if captures[1].eq_ignore_ascii_case("evidence") {
                self.evidence.contains(id) && state.evidence.contains_key(id)
            } else {
                self.receipts.contains(id) && state.runtime_receipts.contains_key(id)
            };
            if !allowed {
                issues.push("交付正文引用了本轮未核验的证据或回执编号。".into());
                return;
            }
        }
        static BARE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:^|[^A-Za-z0-9_])((?:ev_|(?:v_)?r[0-9]+_)[A-Za-z0-9_-]+)")
                .expect("valid evidence token")
        });
        for captures in BARE.captures_iter(answer) {
            let id = &captures[1];
            if !self.evidence.contains(id) || !state.evidence.contains_key(id) {
                issues.push("交付正文引用了本轮未核验的证据编号。".into());
                break;
            }
        }
    }
}

impl PostSynthesisVerifierGate {
    pub fn evaluate(state: &SharedState, candidate: &FinalCandidate) -> GateDecision {
        let mut issues = Vec::new();
        if candidate.answer_markdown.trim().is_empty() {
            issues.push("synthesized answer is empty".to_string());
        }

        if let Some(route) = state.routes.get(&candidate.route_id)
            && candidate.workspace_fingerprint_at_synthesis != route.latest_workspace_fingerprint
        {
            issues.push(format!(
                "workspace drifted after synthesis ('{}' != '{}')",
                candidate.workspace_fingerprint_at_synthesis, route.latest_workspace_fingerprint
            ));
        }

        let approved = if state.is_boost() {
            let approved = ApprovedCitations::current(state, candidate);
            if let Some(scope) = &approved {
                scope.check_markers(state, &candidate.answer_markdown, &mut issues);
            } else {
                issues.push("缺少当前路线、本轮专员报告对应的通过判决。".into());
            }
            approved
        } else {
            None
        };
        let valid_receipt = |rid: &str| {
            state.runtime_receipts.get(rid).is_some_and(|receipt| {
                approved.as_ref().is_none_or(|scope| {
                    scope.receipts.contains(rid)
                        && receipt.receipt_id == rid
                        && receipt.run_id == state.run_id
                })
            })
        };
        for rid in &candidate.cited_receipt_ids {
            if !valid_receipt(rid) {
                if state.is_boost() {
                    issues.push(format!("交付引用的回执 {rid} 未经本轮核验。"));
                    continue;
                }
                issues.push(format!("fabricated cited_receipt_id '{rid}'"));
            }
        }
        for eid in &candidate.cited_evidence_ids {
            if approved
                .as_ref()
                .is_some_and(|scope| !scope.evidence.contains(eid.as_str()))
            {
                issues.push(format!("交付引用的证据 {eid} 未经本轮核验。"));
            } else if !state.evidence.contains_key(eid) {
                issues.push(format!("unknown cited_evidence_id '{eid}'"));
            }
        }

        // Scan inline `[runtime_receipt_id: ...]` mentions in answer_markdown to prevent fabrication.
        static RECEIPT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"rcpt_[A-Za-z0-9_-]+").expect("valid runtime receipt reference")
        });
        for m in RECEIPT.find_iter(&candidate.answer_markdown) {
            let rid = m.as_str();
            if !valid_receipt(rid) {
                issues.push(if state.is_boost() {
                    format!("交付正文引用的回执 {rid} 未经本轮核验。")
                } else {
                    format!("fabricated inline receipt reference '{rid}'")
                });
            }
        }

        if issues.is_empty() {
            GateDecision {
                gate_name: "post_synthesis_verifier_gate".to_string(),
                passed: true,
                score_bps: 10_000,
                reason: "Synthesized answer citations and workspace fingerprint verified"
                    .to_string(),
                missing_items: Vec::new(),
            }
        } else {
            GateDecision {
                gate_name: "post_synthesis_verifier_gate".to_string(),
                passed: false,
                score_bps: 0,
                reason: format!("Post-synthesis VerifierGate failed: {}", issues.join("; ")),
                missing_items: issues,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use openo1_protocol::OrchestrationProfileKind;

    use super::*;
    use crate::budget::EffectiveBudget;
    use crate::state::ModuleResult;
    use crate::state::StatePatch;
    use crate::types::CriterionOrigin;
    use crate::types::ExecutionReceipt;
    use crate::types::GoalCriterion;
    use crate::types::ImmutableGoal;
    use crate::types::IndependentBranchSpec;
    use crate::types::OrchestrationProfile;
    use crate::types::VerificationVerdict;

    fn make_coding_state() -> SharedState {
        let goal = ImmutableGoal::new(
            "g1",
            "Refactor lock manager and verify tests",
            TaskKind::Coding,
            VerificationMode::CodeAndTests,
            vec![GoalCriterion {
                id: "c_tests".into(),
                description: "cargo test passes".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        SharedState::new(
            "run-g1",
            goal,
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost),
            EffectiveBudget::default(),
            "fp_1",
        )
    }

    #[test]
    fn decomposition_and_delegation_gates_drive_fanout() {
        let mut state = make_coding_state();
        assert!(!DecompositionGate::evaluate(&state).passed);

        let mut plan_res = ModuleResult::worker(WorkerArchetype::Planner, "planner_1");
        plan_res.state_patches.push(StatePatch::SetProblemMap {
            problem_map: ProblemMap {
                objectives: vec!["refactor lock manager".into()],
                unknowns: vec!["deadlock risk".into()],
                hypotheses: vec!["sorted locks".into(), "worktree isolation".into()],
                evidence_needs: vec!["unit tests".into()],
                dependencies: vec![],
                independent_branches: vec![
                    IndependentBranchSpec {
                        branch_id: "b1".into(),
                        title: "inspect callers".into(),
                        objective: "audit lock callers".into(),
                        archetype: WorkerArchetype::Investigator,
                        target_paths: vec![],
                        depends_on: vec![],
                    },
                    IndependentBranchSpec {
                        branch_id: "b2".into(),
                        title: "implement locks".into(),
                        objective: "write path lock manager".into(),
                        archetype: WorkerArchetype::Implementer,
                        target_paths: vec![],
                        depends_on: vec![],
                    },
                ],
                verification_needs: vec!["cargo test".into()],
                risks: vec!["concurrent lock inversion".into()],
                single_branch_justification: None,
            },
        });
        state.apply_module_result(plan_res).unwrap();
        assert!(DecompositionGate::evaluate(&state).passed);

        let (gate, plan) = DelegationGate::evaluate(&state);
        assert!(gate.passed);
        assert!(matches!(plan, DelegationPlan::FanOut { .. }));
    }

    #[test]
    fn reorg_gate_enforces_two_stage_no_repeat_and_stagnation_fork() {
        let state = make_coding_state();
        let mut guard = NoRepeatGuard::new();
        let mut stag = StagnationDetector::new();

        let sig = NoRepeatGuard::signature_for("hyp_a", "run_cargo_test");
        // 1st attempt -> Allow
        let (_, a1) = ReorganizationGate::evaluate(&state, Some(&sig), &mut guard, &stag);
        assert!(matches!(
            a1,
            ReorganizationAction::Continue { guidance: None }
        ));

        // 2nd attempt -> SoftWarn
        let (_, a2) = ReorganizationGate::evaluate(&state, Some(&sig), &mut guard, &stag);
        assert!(matches!(
            a2,
            ReorganizationAction::Continue { guidance: Some(_) }
        ));

        // 3rd attempt -> HardBlock -> ForkNewRoute with rollback snapshot!
        let (_, a3) = ReorganizationGate::evaluate(&state, Some(&sig), &mut guard, &stag);
        assert!(matches!(
            a3,
            ReorganizationAction::ForkNewRoute {
                rollback_to_snapshot_id,
                ..
            } if rollback_to_snapshot_id == "fp_1"
        ));

        // Stagnation without repeat triggers ForkNewRoute
        let mut fresh_guard = NoRepeatGuard::new();
        stag.record(ProgressMetricSnapshot::capture(0, &state));
        stag.record(ProgressMetricSnapshot::capture(1, &state));
        let (_, a4) = ReorganizationGate::evaluate(&state, None, &mut fresh_guard, &stag);
        assert!(matches!(a4, ReorganizationAction::ForkNewRoute { .. }));
    }

    #[test]
    fn termination_and_post_synthesis_gates_block_dirty_workspace_drift_and_fake_receipts() {
        let mut state = make_coding_state();
        state.record_runtime_receipt(ExecutionReceipt {
            receipt_id: "rcpt_real".into(),
            run_id: "run-g1".into(),
            worker_id: "ver_1".into(),
            call_id: "c1".into(),
            tool_name: "shell_command".into(),
            success: true,
            exit_code: Some(0),
            command: Some("cargo test".into()),
            workdir: Some(".".into()),
            workspace_fingerprint_after: Some("fp_1".into()),
            workspace_remained_clean: Some(true),
            raw_output_artifact_id: None,
            output_sha256: "h".into(),
            recorded_at_ms: 1,
        });

        // Dirty workspace verdict fails TerminationGate
        let mut dirty_v = ModuleResult::worker(WorkerArchetype::Verifier, "ver_1");
        dirty_v
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v_dirty".into(),
                    verifier_id: "ver_1".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_1".into(),
                    workspace_remained_clean: false,
                    checked_criteria: vec!["c_tests".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_real".into()],
                    summary: "passed but left files".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        state.apply_module_result(dirty_v).unwrap();
        assert!(!TerminationGate::evaluate_readiness(&state).passed);

        // Clean verdict passes readiness
        let mut clean_v = ModuleResult::worker(WorkerArchetype::Verifier, "ver_1");
        clean_v
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v_clean".into(),
                    verifier_id: "ver_1".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_1".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c_tests".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_real".into()],
                    summary: "all tests passed cleanly".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        state.apply_module_result(clean_v).unwrap();
        assert!(TerminationGate::evaluate_readiness(&state).passed);

        // Post-synthesis gate catches fabricated inline receipt reference!
        let fake_candidate = FinalCandidate {
            route_id: "route_main".into(),
            synthesizer_id: "synth_1".into(),
            answer_markdown: "Done! Verified via rcpt_fabricated_999.".into(),
            cited_receipt_ids: vec!["rcpt_real".into()],
            cited_evidence_ids: vec![],
            workspace_fingerprint_at_synthesis: "fp_1".into(),
        };
        assert!(!PostSynthesisVerifierGate::evaluate(&state, &fake_candidate).passed);

        let real_candidate = FinalCandidate {
            route_id: "route_main".into(),
            synthesizer_id: "synth_1".into(),
            answer_markdown: "Done! Verified via rcpt_real.".into(),
            cited_receipt_ids: vec!["rcpt_real".into()],
            cited_evidence_ids: vec![],
            workspace_fingerprint_at_synthesis: "fp_1".into(),
        };
        assert!(PostSynthesisVerifierGate::evaluate(&state, &real_candidate).passed);
    }
}
