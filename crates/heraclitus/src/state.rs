use std::collections::BTreeMap;
use std::collections::BTreeSet;

use openo1_protocol::TokenUsage;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::boost::workspace_lease::WorkFileChangeLedger;
use crate::budget::BudgetLedger;
use crate::budget::EffectiveBudget;
use crate::gates::NoRepeatGuard;
use crate::gates::StagnationDetector;
use crate::tree::ReasoningTree;
use crate::types::BlockerRecord;
use crate::types::CapabilityGapRecord;
use crate::types::ClaimRecord;
use crate::types::EvidenceItem;
use crate::types::EvidenceKind;
use crate::types::ExecutionReceipt;
use crate::types::ImmutableGoal;
use crate::types::MathProofLevel;
use crate::types::NegativeMemoryEntry;
use crate::types::NextAction;
use crate::types::OrchestrationPhase;
use crate::types::OrchestrationProfile;
use crate::types::PlanNode;
use crate::types::ProblemMap;
use crate::types::RouteContext;
use crate::types::RouteStatus;
use crate::types::TaskKind;
use crate::types::VerificationMode;
use crate::types::VerificationVerdict;
use crate::types::WorkerArchetype;
use crate::types::WorkerReport;
use crate::types::WorkspaceIsolationMode;

mod batch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleProducer {
    Runtime,
    Worker(WorkerArchetype),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalCandidate {
    pub route_id: String,
    pub synthesizer_id: String,
    pub answer_markdown: String,
    #[serde(default)]
    pub cited_receipt_ids: Vec<String>,
    #[serde(default)]
    pub cited_evidence_ids: Vec<String>,
    pub workspace_fingerprint_at_synthesis: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "patch", rename_all = "snake_case")]
pub enum StatePatch {
    Workflow {
        event: Box<crate::workflow::WorkflowEvent>,
    },
    SetPhase {
        phase: OrchestrationPhase,
        reason: String,
    },
    SetProblemMap {
        problem_map: ProblemMap,
    },
    CreateRoute {
        route: RouteContext,
    },
    UpsertPlanNodes {
        route_id: String,
        nodes: Vec<PlanNode>,
    },
    RecordRouteAuthor {
        route_id: String,
        worker_id: String,
    },
    RecordRouteWorkspaceFingerprint {
        route_id: String,
        new_fingerprint: String,
        diff_artifact_id: Option<String>,
    },
    RejectRoute {
        route_id: String,
        reason: String,
        diff_artifact_id: Option<String>,
    },
    MarkRouteRolledBack {
        route_id: String,
        reason: String,
        restored_fingerprint: String,
    },
    RecordWorkerReport {
        report: WorkerReport,
    },
    SubmitVerificationVerdict {
        verdict: VerificationVerdict,
    },
    ResolveBlocker {
        blocker_id: String,
        resolution_note: String,
    },
    AddNegativeMemory {
        entry: NegativeMemoryEntry,
    },
    RecordCapabilityGap {
        gap: CapabilityGapRecord,
    },
    ProposeFinalCandidate {
        candidate: FinalCandidate,
    },
    /// Explicit negative test / guard variant: any attempt to relax explicit goal criteria fails fast.
    RelaxGoalCriterion {
        criterion_id: String,
    },
    /// Explicit negative test / guard variant: any attempt to erase failed records fails fast.
    EraseFailureHistory {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleResult {
    pub producer: ModuleProducer,
    pub producer_id: String,
    pub goal_hash_assertion: Option<String>,
    #[serde(default)]
    pub state_patches: Vec<StatePatch>,
    #[serde(default)]
    pub claims: Vec<ClaimRecord>,
    #[serde(default)]
    pub evidence: Vec<EvidenceItem>,
    #[serde(default)]
    pub blockers: Vec<BlockerRecord>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub next_actions: Vec<NextAction>,
}

impl ModuleResult {
    pub fn runtime(producer_id: impl Into<String>) -> Self {
        Self {
            producer: ModuleProducer::Runtime,
            producer_id: producer_id.into(),
            goal_hash_assertion: None,
            state_patches: Vec::new(),
            claims: Vec::new(),
            evidence: Vec::new(),
            blockers: Vec::new(),
            artifacts: Vec::new(),
            next_actions: Vec::new(),
        }
    }

    pub fn worker(archetype: WorkerArchetype, worker_id: impl Into<String>) -> Self {
        Self {
            producer: ModuleProducer::Worker(archetype),
            producer_id: worker_id.into(),
            goal_hash_assertion: None,
            state_patches: Vec::new(),
            claims: Vec::new(),
            evidence: Vec::new(),
            blockers: Vec::new(),
            artifacts: Vec::new(),
            next_actions: Vec::new(),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StateInvariantError {
    #[error("invalid workflow event: {0}")]
    Workflow(String),
    #[error("goal immutability violated: {0}")]
    GoalImmutabilityViolation(String),
    #[error("role policy denied {producer:?} from applying patch '{patch_name}': {reason}")]
    RolePermissionDenied {
        producer: ModuleProducer,
        patch_name: &'static str,
        reason: String,
    },
    #[error(
        "self-approval forbidden: worker '{worker_id}' authored route '{route_id}' and cannot verify it"
    )]
    SelfApprovalForbidden { worker_id: String, route_id: String },
    #[error("forged or unknown runtime receipt '{receipt_id}': {reason}")]
    UnauthenticReceipt { receipt_id: String, reason: String },
    #[error("numeric sample cannot satisfy formal/symbolic proof verification: {0}")]
    NumericSampleCannotProve(String),
    #[error("failure preservation violated: {0}")]
    FailurePreservationViolation(String),
    #[error("unknown route '{0}'")]
    UnknownRoute(String),
    #[error("duplicate route '{0}'")]
    DuplicateRoute(String),
    #[error("invalid verification score_bps {0} (must be 0..=10000)")]
    InvalidScoreBps(u16),
    #[error("invalid worker result group: {0}")]
    InvalidWorkerGroup(String),
}

pub struct RolePolicyTable;

impl RolePolicyTable {
    pub fn check_patch(
        producer: ModuleProducer,
        patch: &StatePatch,
    ) -> Result<(), StateInvariantError> {
        let patch_name = patch_variant_name(patch);
        match (producer, patch) {
            (_, StatePatch::RelaxGoalCriterion { criterion_id }) => {
                Err(StateInvariantError::GoalImmutabilityViolation(format!(
                    "attempt to relax or remove goal criterion '{criterion_id}'"
                )))
            }
            (_, StatePatch::EraseFailureHistory { reason }) => {
                Err(StateInvariantError::FailurePreservationViolation(format!(
                    "attempt to erase failure history ({reason})"
                )))
            }
            (ModuleProducer::Runtime, _) => Ok(()),
            (
                ModuleProducer::Worker(WorkerArchetype::Planner),
                StatePatch::SetProblemMap { .. },
            )
            | (
                ModuleProducer::Worker(WorkerArchetype::Planner),
                StatePatch::UpsertPlanNodes { .. },
            ) => Ok(()),
            (
                ModuleProducer::Worker(WorkerArchetype::Verifier),
                StatePatch::SubmitVerificationVerdict { .. } | StatePatch::ResolveBlocker { .. },
            ) => Ok(()),
            (
                ModuleProducer::Worker(WorkerArchetype::AdversarialCritic),
                StatePatch::SubmitVerificationVerdict { verdict },
            ) => {
                if verdict.passed {
                    Err(StateInvariantError::RolePermissionDenied {
                        producer,
                        patch_name,
                        reason: "adversarial critic may emit negative findings, not passing verification verdicts".to_string(),
                    })
                } else {
                    Ok(())
                }
            }
            (
                ModuleProducer::Worker(WorkerArchetype::Synthesizer),
                StatePatch::ProposeFinalCandidate { .. },
            ) => Ok(()),
            (
                ModuleProducer::Worker(_),
                StatePatch::RecordWorkerReport { .. } | StatePatch::RecordCapabilityGap { .. },
            ) => Ok(()),
            _ => Err(StateInvariantError::RolePermissionDenied {
                producer,
                patch_name,
                reason: "producer archetype is not authorized to mutate this state domain"
                    .to_string(),
            }),
        }
    }
}

fn patch_variant_name(patch: &StatePatch) -> &'static str {
    match patch {
        StatePatch::Workflow { .. } => "workflow",
        StatePatch::SetPhase { .. } => "set_phase",
        StatePatch::SetProblemMap { .. } => "set_problem_map",
        StatePatch::CreateRoute { .. } => "create_route",
        StatePatch::UpsertPlanNodes { .. } => "upsert_plan_nodes",
        StatePatch::RecordRouteAuthor { .. } => "record_route_author",
        StatePatch::RecordRouteWorkspaceFingerprint { .. } => "record_route_workspace_fingerprint",
        StatePatch::RejectRoute { .. } => "reject_route",
        StatePatch::MarkRouteRolledBack { .. } => "mark_route_rolled_back",
        StatePatch::RecordWorkerReport { .. } => "record_worker_report",
        StatePatch::SubmitVerificationVerdict { .. } => "submit_verification_verdict",
        StatePatch::ResolveBlocker { .. } => "resolve_blocker",
        StatePatch::AddNegativeMemory { .. } => "add_negative_memory",
        StatePatch::RecordCapabilityGap { .. } => "record_capability_gap",
        StatePatch::ProposeFinalCandidate { .. } => "propose_final_candidate",
        StatePatch::RelaxGoalCriterion { .. } => "relax_goal_criterion",
        StatePatch::EraseFailureHistory { .. } => "erase_failure_history",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedPatchSummary {
    pub patches_applied: usize,
    pub verdicts_invalidated: usize,
    pub new_evidence_count: usize,
}

/// Runtime provenance, separate from the references a model chose to cite.
/// A worker ID can be reused after drift or a restart. A report ID cannot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProReportSources {
    pub(crate) receipt_ids: Vec<String>,
    pub(crate) evidence_ids: Vec<String>,
}

/// Only ordinary delegated Boost runs have a specialist session. The stable
/// worker name is separate from the per-attempt node, receipt and approval IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoostSession {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<openo1_protocol::reasoning::SamplingSnapshot>,
    pub reason: String,
    pub background: String,
    /// Pre-routing checkpoints stored a composite prompt, including memory.
    #[serde(default)]
    pub legacy_prompt: bool,
    #[serde(default)]
    pub restart_required: bool,
    #[serde(default)]
    pub last_restart: Option<String>,
    pub history: crate::store::ContextSnapshot,
    /// Accepted tool state survives compaction and a fresh specialist lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_plan: Option<openo1_protocol::UpdatePlanArgs>,
    pub report_id: Option<String>,
    pub repair_reason: Option<String>,
    pub stop_reason: Option<String>,
    pub gaps: Vec<String>,
    pub stagnant_rounds: usize,
    pub seen_fingerprints: BTreeSet<String>,
    pub seen_evidence: BTreeSet<String>,
    pub resolved_blockers: usize,
    /// Acknowledged on resume but still unresolved until the independent
    /// verifier checks the corresponding blocker against the current work.
    #[serde(default)]
    pub recheck_blockers: BTreeSet<String>,
    pub steering: Vec<String>,
    pub delivered: usize,
    pub verified: bool,
}

impl BoostSession {
    pub fn new(
        goal: &ImmutableGoal,
        reason: String,
        background: String,
        fingerprint: String,
    ) -> Self {
        let role = crate::BoostRoute::from_goal(goal)
            .specialist()
            .unwrap_or(WorkerArchetype::Investigator);
        Self {
            worker_id: format!("w_{}_boost", role.as_str()),
            sampling: None,
            reason,
            background,
            legacy_prompt: false,
            restart_required: false,
            last_restart: None,
            history: Default::default(),
            goal_plan: None,
            report_id: None,
            repair_reason: None,
            stop_reason: None,
            gaps: Vec::new(),
            stagnant_rounds: 0,
            seen_fingerprints: BTreeSet::from([fingerprint]),
            seen_evidence: BTreeSet::new(),
            resolved_blockers: 0,
            recheck_blockers: BTreeSet::new(),
            steering: Vec::new(),
            delivered: 0,
            verified: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedState {
    pub run_id: String,
    pub goal: ImmutableGoal,
    pub profile: OrchestrationProfile,
    pub phase: OrchestrationPhase,
    pub active_route_id: String,
    pub problem_map: Option<ProblemMap>,
    pub routes: BTreeMap<String, RouteContext>,
    /// Private Host cognition tree; NEVER exposed directly in Client `EventMsg`.
    reasoning_tree: ReasoningTree,
    /// Authoritative runtime-issued tool receipts (workers cannot forge entries here).
    pub runtime_receipts: BTreeMap<String, ExecutionReceipt>,
    pub claims: BTreeMap<String, ClaimRecord>,
    pub evidence: BTreeMap<String, EvidenceItem>,
    pub reports: Vec<WorkerReport>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) pro_report_sources: BTreeMap<String, ProReportSources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boost: Option<Box<BoostSession>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) swarm: Option<Box<crate::swarm::Checkpoint>>,
    pub verdicts: Vec<VerificationVerdict>,
    pub blockers: BTreeMap<String, BlockerRecord>,
    pub negative_memory: Vec<NegativeMemoryEntry>,
    pub capability_gaps: Vec<CapabilityGapRecord>,
    pub artifacts: BTreeSet<String>,
    pub pending_next_actions: Vec<NextAction>,
    pub final_candidate: Option<FinalCandidate>,
    pub budget: BudgetLedger,
    pub reorg_rounds: usize,
    pub checkpoint_seq: u64,
    /// Active stop only. Historical negative memory is never an authorization.
    #[serde(default)]
    pub workspace_review_required: bool,
    #[serde(default)]
    pub current_round: usize,
    #[serde(default)]
    pub round_guidance: Option<String>,
    #[serde(default)]
    pub no_repeat_guard: NoRepeatGuard,
    #[serde(default)]
    pub stagnation_detector: StagnationDetector,
    #[serde(default)]
    pub accumulated_usage: TokenUsage,
    #[serde(default)]
    pub accumulated_tool_calls: usize,
    #[serde(default)]
    pub file_change_ledger: WorkFileChangeLedger,
    /// Monotonic Work project authority. AGENTS.md is never checkpointed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) work_project_policy: Option<openo1_protocol::CapabilityPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_checkpoint: Option<Box<crate::workflow::WorkflowCheckpoint>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflow_invocations: BTreeMap<String, crate::workflow::WorkflowInvocation>,
    /// Persisted IDs of mid-run `work_injections` already applied to this orchestrated run,
    /// deduplicated across crash-resume just like `StandardRunCheckpoint::consumed_injection_ids`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_injection_ids: Vec<String>,
}

impl SharedState {
    pub fn new(
        run_id: impl Into<String>,
        goal: ImmutableGoal,
        profile: OrchestrationProfile,
        budget: EffectiveBudget,
        initial_workspace_fingerprint: impl Into<String>,
    ) -> Self {
        let run_id = run_id.into();
        let initial_fp = initial_workspace_fingerprint.into();
        let root_route_id = "route_main".to_string();
        let mut routes = BTreeMap::new();
        routes.insert(
            root_route_id.clone(),
            RouteContext {
                route_id: root_route_id.clone(),
                parent_route_id: None,
                hypothesis: "Primary route for user goal".to_string(),
                base_snapshot_id: initial_fp.clone(),
                latest_workspace_fingerprint: initial_fp,
                isolation_mode: WorkspaceIsolationMode::ReadOnlyShared,
                status: RouteStatus::Active,
                author_worker_ids: BTreeSet::new(),
                plan_nodes: Vec::new(),
                diff_artifact_ids: Vec::new(),
                rejection_reason: None,
            },
        );
        let reasoning_tree = ReasoningTree::new("branch_main", goal.raw_prompt.clone());
        let file_change_ledger = WorkFileChangeLedger::new(run_id.clone());
        Self {
            run_id,
            goal,
            profile,
            phase: OrchestrationPhase::Intake,
            active_route_id: root_route_id,
            problem_map: None,
            routes,
            reasoning_tree,
            runtime_receipts: BTreeMap::new(),
            claims: BTreeMap::new(),
            evidence: BTreeMap::new(),
            reports: Vec::new(),
            pro_report_sources: BTreeMap::new(),
            boost: None,
            swarm: None,
            verdicts: Vec::new(),
            blockers: BTreeMap::new(),
            negative_memory: Vec::new(),
            capability_gaps: Vec::new(),
            artifacts: BTreeSet::new(),
            pending_next_actions: Vec::new(),
            final_candidate: None,
            budget: BudgetLedger::new(budget),
            reorg_rounds: 0,
            checkpoint_seq: 0,
            workspace_review_required: false,
            current_round: 0,
            round_guidance: None,
            no_repeat_guard: NoRepeatGuard::new(),
            stagnation_detector: StagnationDetector::new(),
            accumulated_usage: TokenUsage::default(),
            accumulated_tool_calls: 0,
            file_change_ledger,
            work_project_policy: None,
            workflow_checkpoint: None,
            workflow_invocations: BTreeMap::new(),
            consumed_injection_ids: Vec::new(),
        }
    }

    pub(crate) fn is_swarm(&self) -> bool {
        self.profile.kind == openo1_protocol::OrchestrationProfileKind::Swarm
            && self.workflow_checkpoint.is_none()
    }

    pub fn is_boost(&self) -> bool {
        self.boost.is_some()
            && self.profile.kind == openo1_protocol::OrchestrationProfileKind::Boost
            && self.workflow_checkpoint.is_none()
    }

    pub fn boost_gaps(&self) -> Option<&[String]> {
        self.boost.as_ref().map(|session| session.gaps.as_slice())
    }

    pub(crate) fn specialist_report(&self) -> Option<&WorkerReport> {
        let session = self.boost.as_deref()?;
        let id = session.report_id.as_ref()?;
        self.reports.last().filter(|r| {
            &r.report_id == id
                && r.worker_id == session.worker_id
                && r.route_id == self.active_route_id
                && Some(r.archetype) == crate::BoostRoute::from_goal(&self.goal).specialist()
                && self.pro_report_sources.contains_key(id)
        })
    }

    pub(crate) fn active_counterexamples(&self) -> impl Iterator<Item = &EvidenceItem> {
        let route = self.active_route();
        let single_route = self.is_boost();
        self.evidence.values().filter(move |ev| {
            route.is_some_and(|route| matches!(&ev.kind,
                EvidenceKind::Counterexample { target_hypothesis, .. }
                if single_route || target_hypothesis == &route.hypothesis || target_hypothesis == &route.route_id
                    || self.claims.contains_key(target_hypothesis)))
        })
    }

    pub fn reasoning_tree(&self) -> &ReasoningTree {
        &self.reasoning_tree
    }

    pub fn reasoning_tree_mut(&mut self) -> &mut ReasoningTree {
        &mut self.reasoning_tree
    }

    /// Registers an authoritative runtime-issued execution receipt.
    /// Only the center engine's hook layer calls this.
    pub fn record_runtime_receipt(&mut self, receipt: ExecutionReceipt) {
        if let Some(ref art) = receipt.raw_output_artifact_id {
            self.artifacts.insert(art.clone());
        }
        self.runtime_receipts
            .insert(receipt.receipt_id.clone(), receipt);
    }

    pub fn active_route(&self) -> Option<&RouteContext> {
        self.routes.get(&self.active_route_id)
    }

    pub fn latest_valid_verdict_for(&self, route_id: &str) -> Option<&VerificationVerdict> {
        self.verdicts
            .iter()
            .rev()
            .find(|v| v.route_id == route_id && !v.stale)
    }

    /// Check a result before starting an asynchronous merge. This borrows the
    /// current state only for the check. Applying it revalidates against any
    /// changes that occurred while the merge was in flight.
    pub(crate) fn validate_module_result(
        &self,
        result: &ModuleResult,
    ) -> Result<(), StateInvariantError> {
        self.validate_goal_integrity()?;
        self.validate_result_contents(result)
    }

    fn validate_goal_integrity(&self) -> Result<(), StateInvariantError> {
        // Invariant 1: Goal immutability & integrity
        if !self.goal.verify_integrity() {
            return Err(StateInvariantError::GoalImmutabilityViolation(
                "stored ImmutableGoal hash does not match contents".to_string(),
            ));
        }
        Ok(())
    }

    fn validate_result_contents(&self, result: &ModuleResult) -> Result<(), StateInvariantError> {
        if let Some(ref asserted_hash) = result.goal_hash_assertion
            && asserted_hash != &self.goal.immutable_hash
        {
            return Err(StateInvariantError::GoalImmutabilityViolation(format!(
                "goal_hash_assertion '{asserted_hash}' != '{}'",
                self.goal.immutable_hash
            )));
        }

        // A report on its own needs no temporary author or evidence index.
        // Every receipt must still be checked, even for an overwritten ID.
        let has_verdict = result
            .state_patches
            .iter()
            .any(|patch| matches!(patch, StatePatch::SubmitVerificationVerdict { .. }));
        let requires_proof = self.goal.verification_mode == VerificationMode::FormalOrSymbolic
            || (self.goal.task_kind == TaskKind::MathProof
                && self.goal.verification_mode == VerificationMode::Hybrid);
        let mut incoming_evidence = BTreeMap::new();
        for ev in &result.evidence {
            self.validate_evidence_item(result.producer, ev)?;
            if has_verdict && requires_proof {
                incoming_evidence.insert(ev.evidence_id.as_str(), ev);
            }
        }

        // Pre-validate blockers (Invariant 6: workers cannot overwrite/silence existing unresolved blockers)
        for blocker in &result.blockers {
            self.validate_incoming_blocker(result.producer, blocker)?;
        }

        // Routes and authors become visible in patch order. Borrow original
        // author sets (including those on new routes) and track only changes.
        let mut planned_routes: BTreeMap<&str, (&RouteContext, RouteStatus)> = BTreeMap::new();
        let mut added_authors: BTreeSet<(&str, &str)> = BTreeSet::new();

        for patch in &result.state_patches {
            // Invariant 2: RolePolicyTable
            RolePolicyTable::check_patch(result.producer, patch)?;
            let route_at = |id: &str| {
                planned_routes
                    .get(id)
                    .copied()
                    .or_else(|| self.routes.get(id).map(|route| (route, route.status)))
            };
            let require_route = |id: &str| {
                route_at(id).ok_or_else(|| StateInvariantError::UnknownRoute(id.to_owned()))
            };

            match patch {
                StatePatch::Workflow { event } => {
                    if result.state_patches.len() != 1 {
                        return Err(StateInvariantError::Workflow(
                            "workflow transitions must be atomic".into(),
                        ));
                    }
                    event
                        .validate(self)
                        .map_err(StateInvariantError::Workflow)?;
                }
                StatePatch::CreateRoute { route } => {
                    if route_at(&route.route_id).is_some() {
                        return Err(StateInvariantError::DuplicateRoute(route.route_id.clone()));
                    }
                    planned_routes.insert(&route.route_id, (route, route.status));
                }
                StatePatch::RecordRouteAuthor {
                    route_id,
                    worker_id,
                } => {
                    require_route(route_id)?;
                    if has_verdict {
                        added_authors.insert((route_id, worker_id));
                    }
                }
                StatePatch::RejectRoute { route_id, .. } => {
                    let (route, _) = require_route(route_id)?;
                    planned_routes.insert(route_id, (route, RouteStatus::Rejected));
                }
                StatePatch::MarkRouteRolledBack { route_id, .. } => {
                    let (route, _) = require_route(route_id)?;
                    planned_routes.insert(route_id, (route, RouteStatus::RolledBack));
                }
                StatePatch::UpsertPlanNodes { route_id, .. }
                | StatePatch::RecordRouteWorkspaceFingerprint { route_id, .. } => {
                    require_route(route_id)?;
                }
                StatePatch::RecordWorkerReport { report } => {
                    require_route(&report.route_id)?;
                    if matches!(result.producer, ModuleProducer::Worker(_))
                        && report.worker_id != result.producer_id
                    {
                        return Err(StateInvariantError::RolePermissionDenied {
                            producer: result.producer,
                            patch_name: "record_worker_report",
                            reason: format!(
                                "worker '{}' cannot submit WorkerReport impersonating '{}'",
                                result.producer_id, report.worker_id
                            ),
                        });
                    }
                    for blocker in &report.blockers {
                        self.validate_incoming_blocker(result.producer, blocker)?;
                    }
                    // Invariant 3: every cited receipt in WorkerReport must exist in runtime_receipts
                    for rid in &report.receipt_ids {
                        self.require_authentic_receipt(rid)?;
                    }
                    if has_verdict {
                        added_authors.insert((&report.route_id, &report.worker_id));
                    }
                }
                StatePatch::SubmitVerificationVerdict { verdict } => {
                    if verdict.score_bps > 10_000 {
                        return Err(StateInvariantError::InvalidScoreBps(verdict.score_bps));
                    }
                    let (route, status) = require_route(&verdict.route_id)?;
                    if matches!(result.producer, ModuleProducer::Worker(_))
                        && verdict.verifier_id != result.producer_id
                    {
                        return Err(StateInvariantError::RolePermissionDenied {
                            producer: result.producer,
                            patch_name: "submit_verification_verdict",
                            reason: format!(
                                "verifier producer '{}' cannot submit verdict impersonating '{}'",
                                result.producer_id, verdict.verifier_id
                            ),
                        });
                    }
                    // Invariant 2 (no self-approval): neither verifier_id nor producer_id may be a route author
                    let is_author = |worker: &str| {
                        route.author_worker_ids.contains(worker)
                            || added_authors.contains(&(verdict.route_id.as_str(), worker))
                    };
                    if is_author(&verdict.verifier_id)
                        || (matches!(result.producer, ModuleProducer::Worker(_))
                            && is_author(&result.producer_id))
                    {
                        return Err(StateInvariantError::SelfApprovalForbidden {
                            worker_id: result.producer_id.clone(),
                            route_id: verdict.route_id.clone(),
                        });
                    }
                    // Invariant 3: every cited receipt in verdict must exist in runtime_receipts
                    for rid in &verdict.receipt_ids {
                        self.require_authentic_receipt(rid)?;
                    }
                    // Invariant 6: cannot force a passing verdict on an already Rejected/RolledBack route
                    if verdict.passed
                        && matches!(status, RouteStatus::Rejected | RouteStatus::RolledBack)
                    {
                        return Err(StateInvariantError::FailurePreservationViolation(format!(
                            "cannot mark rejected/rolled-back route '{}' as passed",
                            verdict.route_id
                        )));
                    }
                    // Invariant 4: Math FormalOrSymbolic cannot pass solely on NumericSample
                    if verdict.passed && requires_proof {
                        let mut has_formal_or_symbolic = false;
                        let mut saw_numeric_only = false;
                        for eid in &verdict.evidence_ids {
                            if let Some(ev) = incoming_evidence
                                .get(eid.as_str())
                                .copied()
                                .or_else(|| self.evidence.get(eid))
                                && let EvidenceKind::MathVerification { level, .. } = &ev.kind
                            {
                                match level {
                                    MathProofLevel::FormalProof
                                    | MathProofLevel::SymbolicIdentity => {
                                        has_formal_or_symbolic = true;
                                    }
                                    MathProofLevel::NumericSample => {
                                        saw_numeric_only = true;
                                    }
                                }
                            }
                        }
                        if !has_formal_or_symbolic {
                            let detail = if saw_numeric_only {
                                "verdict only cites NumericSample evidence; FormalProof or SymbolicIdentity is required"
                            } else {
                                "verdict lacks FormalProof or SymbolicIdentity math verification evidence"
                            };
                            return Err(StateInvariantError::NumericSampleCannotProve(
                                detail.to_string(),
                            ));
                        }
                    }
                }
                StatePatch::ProposeFinalCandidate { candidate } => {
                    require_route(&candidate.route_id)?;
                    for rid in &candidate.cited_receipt_ids {
                        self.require_authentic_receipt(rid)?;
                    }
                }
                StatePatch::SetPhase { .. }
                | StatePatch::SetProblemMap { .. }
                | StatePatch::ResolveBlocker { .. }
                | StatePatch::AddNegativeMemory { .. }
                | StatePatch::RecordCapabilityGap { .. } => {}
                StatePatch::RelaxGoalCriterion { .. } | StatePatch::EraseFailureHistory { .. } => {
                    unreachable!()
                }
            }
        }

        Ok(())
    }

    /// Single-writer atomic state transition enforcing all 6 fail-fast invariants.
    pub fn apply_module_result(
        &mut self,
        result: ModuleResult,
    ) -> Result<AppliedPatchSummary, StateInvariantError> {
        self.validate_module_result(&result)?;

        // A workflow leaf and its host-only trace enter state together. append_node
        // validates before writing; no other mutation has happened if it fails.
        if let [StatePatch::Workflow { event }] = result.state_patches.as_slice()
            && let crate::WorkflowEvent::Step { record, .. } = event.as_ref()
            && let (Some(role), Some(output)) = (&record.role, &record.output)
        {
            let branch = self.reasoning_tree.active_branch_id().to_string();
            let parent = self
                .reasoning_tree
                .branch(&branch)
                .and_then(|b| b.head_node_id.clone());
            let mut node = crate::ReasoningNode::new(
                record.node_ids[0].clone(),
                parent,
                branch,
                format!("{role}: {}", record.stage),
            );
            node.route_id = Some(self.active_route_id.clone());
            node.evidence_ids = output.evidence_ids.clone();
            self.reasoning_tree
                .append_node(node)
                .map_err(|e| StateInvariantError::Workflow(e.to_string()))?;
        }
        Ok(self.commit_validated_result(result))
    }

    // There must be no fallible operations here. A worker group is committed
    // only after the entire group has passed its final synchronous validation.
    fn commit_validated_result(&mut self, result: ModuleResult) -> AppliedPatchSummary {
        let new_evidence_count = result.evidence.len();
        for claim in result.claims {
            self.claims.insert(claim.claim_id.clone(), claim);
        }
        for ev in result.evidence {
            match &ev.kind {
                EvidenceKind::WebCitation {
                    artifact_id: Some(aid),
                    ..
                }
                | EvidenceKind::MathVerification {
                    artifact_id: Some(aid),
                    ..
                }
                | EvidenceKind::PatchDiffReceipt {
                    diff_artifact_id: Some(aid),
                    ..
                } => {
                    self.artifacts.insert(aid.clone());
                }
                EvidenceKind::VisualObservation { artifact_id, .. } if !artifact_id.is_empty() => {
                    self.artifacts.insert(artifact_id.clone());
                }
                _ => {}
            }
            self.evidence.insert(ev.evidence_id.clone(), ev);
        }
        for blocker in result.blockers {
            self.blockers.insert(blocker.blocker_id.clone(), blocker);
        }
        for art in result.artifacts {
            self.artifacts.insert(art);
        }
        self.pending_next_actions.extend(result.next_actions);

        let patches_applied = result.state_patches.len();
        let mut verdicts_invalidated = 0usize;

        for patch in result.state_patches {
            match patch {
                StatePatch::Workflow { event } => event.apply(&mut self.workflow_invocations),
                StatePatch::SetPhase { phase, .. } => {
                    self.phase = phase;
                }
                StatePatch::SetProblemMap { problem_map } => {
                    self.problem_map = Some(problem_map);
                }
                StatePatch::CreateRoute { route } => {
                    self.active_route_id = route.route_id.clone();
                    self.routes.insert(route.route_id.clone(), route);
                }
                StatePatch::UpsertPlanNodes { route_id, nodes } => {
                    if let Some(route) = self.routes.get_mut(&route_id) {
                        for node in nodes {
                            if let Some(existing) = route
                                .plan_nodes
                                .iter_mut()
                                .find(|n| n.node_id == node.node_id)
                            {
                                *existing = node;
                            } else {
                                route.plan_nodes.push(node);
                            }
                        }
                    }
                }
                StatePatch::RecordRouteAuthor {
                    route_id,
                    worker_id,
                } => {
                    if let Some(route) = self.routes.get_mut(&route_id) {
                        route.author_worker_ids.insert(worker_id);
                    }
                }
                // Invariant 5: Workspace fingerprint refresh invalidates stale verdicts!
                StatePatch::RecordRouteWorkspaceFingerprint {
                    route_id,
                    new_fingerprint,
                    diff_artifact_id,
                } => {
                    let changed = if let Some(route) = self.routes.get_mut(&route_id) {
                        let changed = route.latest_workspace_fingerprint != new_fingerprint;
                        route.latest_workspace_fingerprint = new_fingerprint.clone();
                        if let Some(art) = diff_artifact_id {
                            self.artifacts.insert(art.clone());
                            route.diff_artifact_ids.push(art);
                        }
                        if changed && route.status == RouteStatus::Verified {
                            route.status = RouteStatus::Active;
                        }
                        changed
                    } else {
                        false
                    };
                    if changed {
                        for verdict in &mut self.verdicts {
                            if verdict.route_id == route_id
                                && !verdict.stale
                                && verdict.verified_workspace_fingerprint != new_fingerprint
                            {
                                verdict.stale = true;
                                verdict.stale_reason = Some(format!(
                                    "workspace fingerprint changed to {new_fingerprint}"
                                ));
                                verdicts_invalidated += 1;
                            }
                        }
                    }
                }
                StatePatch::RejectRoute {
                    route_id,
                    reason,
                    diff_artifact_id,
                } => {
                    if let Some(route) = self.routes.get_mut(&route_id) {
                        route.status = RouteStatus::Rejected;
                        route.rejection_reason = Some(reason);
                        if let Some(art) = diff_artifact_id {
                            self.artifacts.insert(art.clone());
                            route.diff_artifact_ids.push(art);
                        }
                    }
                }
                StatePatch::MarkRouteRolledBack {
                    route_id,
                    reason,
                    restored_fingerprint,
                } => {
                    if let Some(route) = self.routes.get_mut(&route_id) {
                        route.status = RouteStatus::RolledBack;
                        route.rejection_reason = Some(reason);
                        route.latest_workspace_fingerprint = restored_fingerprint;
                    }
                }
                StatePatch::RecordWorkerReport { report } => {
                    for claim in &report.claims {
                        self.claims.insert(claim.claim_id.clone(), claim.clone());
                    }
                    for blocker in &report.blockers {
                        self.blockers
                            .insert(blocker.blocker_id.clone(), blocker.clone());
                    }
                    for art in &report.artifacts {
                        self.artifacts.insert(art.clone());
                    }
                    if let Some(route) = self.routes.get_mut(&report.route_id) {
                        route.author_worker_ids.insert(report.worker_id.clone());
                    }
                    self.reports.push(report);
                }
                StatePatch::SubmitVerificationVerdict { mut verdict } => {
                    let route_fp = self
                        .routes
                        .get(&verdict.route_id)
                        .map(|r| r.latest_workspace_fingerprint.clone())
                        .unwrap_or_default();
                    if verdict.verified_workspace_fingerprint != route_fp {
                        verdict.stale = true;
                        verdict.stale_reason = Some(format!(
                            "verified fingerprint '{}' does not match current route fingerprint '{route_fp}'",
                            verdict.verified_workspace_fingerprint
                        ));
                    } else if !verdict.stale
                        && verdict.passed
                        && verdict.workspace_remained_clean
                        && let Some(route) = self.routes.get_mut(&verdict.route_id)
                    {
                        route.status = RouteStatus::Verified;
                    }
                    self.verdicts.push(verdict);
                }
                StatePatch::ResolveBlocker {
                    blocker_id,
                    resolution_note,
                } => {
                    if let Some(blocker) = self.blockers.get_mut(&blocker_id) {
                        blocker.resolved = true;
                        blocker.resolution_note = Some(resolution_note);
                    }
                }
                StatePatch::AddNegativeMemory { entry } => {
                    self.negative_memory.push(entry);
                }
                StatePatch::RecordCapabilityGap { gap } => {
                    self.capability_gaps.push(gap);
                }
                StatePatch::ProposeFinalCandidate { candidate } => {
                    self.final_candidate = Some(candidate);
                }
                StatePatch::RelaxGoalCriterion { .. } | StatePatch::EraseFailureHistory { .. } => {
                    unreachable!()
                }
            }
        }

        AppliedPatchSummary {
            patches_applied,
            verdicts_invalidated,
            new_evidence_count,
        }
    }

    fn require_authentic_receipt(
        &self,
        receipt_id: &str,
    ) -> Result<&ExecutionReceipt, StateInvariantError> {
        self.runtime_receipts.get(receipt_id).ok_or_else(|| {
            StateInvariantError::UnauthenticReceipt {
                receipt_id: receipt_id.to_string(),
                reason: "receipt_id was not issued by runtime tool execution".to_string(),
            }
        })
    }

    fn validate_incoming_blocker(
        &self,
        producer: ModuleProducer,
        blocker: &BlockerRecord,
    ) -> Result<(), StateInvariantError> {
        if let Some(existing) = self.blockers.get(&blocker.blocker_id)
            && !existing.resolved
        {
            if blocker.resolved
                && !matches!(
                    producer,
                    ModuleProducer::Runtime | ModuleProducer::Worker(WorkerArchetype::Verifier)
                )
            {
                return Err(StateInvariantError::FailurePreservationViolation(format!(
                    "producer {producer:?} cannot silently mark unresolved blocker '{}' as resolved",
                    blocker.blocker_id
                )));
            }
            if blocker.severity < existing.severity && producer != ModuleProducer::Runtime {
                return Err(StateInvariantError::FailurePreservationViolation(format!(
                    "producer {producer:?} cannot downgrade severity of blocker '{}' from {:?} to {:?}",
                    blocker.blocker_id, existing.severity, blocker.severity
                )));
            }
        }
        Ok(())
    }

    fn validate_evidence_item(
        &self,
        producer: ModuleProducer,
        item: &EvidenceItem,
    ) -> Result<(), StateInvariantError> {
        if let Some(ref rid) = item.receipt_id {
            if let EvidenceKind::CommandReceipt { receipt_id, .. }
            | EvidenceKind::PatchDiffReceipt { receipt_id, .. } = &item.kind
                && receipt_id != rid
            {
                return Err(StateInvariantError::UnauthenticReceipt {
                    receipt_id: rid.clone(),
                    reason: format!("evidence cites a different embedded receipt '{receipt_id}'"),
                });
            }
            self.require_authentic_receipt(rid)?;
        }
        match &item.kind {
            EvidenceKind::CommandReceipt {
                receipt_id,
                command,
                exit_code,
            } => {
                let rec = self.require_authentic_receipt(receipt_id)?;
                let Some(actual_exit) = rec.exit_code else {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: receipt_id.clone(),
                        reason: format!(
                            "receipt belongs to non-command tool '{}' without an exit_code",
                            rec.tool_name
                        ),
                    });
                };
                if actual_exit != *exit_code {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: receipt_id.clone(),
                        reason: format!(
                            "claimed exit_code {exit_code} contradicts runtime receipt exit_code {actual_exit}"
                        ),
                    });
                }
                if let Some(ref actual_cmd) = rec.command
                    && !command.trim().is_empty()
                    && actual_cmd.trim() != command.trim()
                {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: receipt_id.clone(),
                        reason: format!(
                            "claimed command '{command}' contradicts runtime receipt command '{actual_cmd}'"
                        ),
                    });
                }
            }
            EvidenceKind::PatchDiffReceipt { receipt_id, .. } => {
                let rec = self.require_authentic_receipt(receipt_id)?;
                if rec.tool_name != "apply_patch" || !rec.success {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: receipt_id.clone(),
                        reason: format!(
                            "PatchDiffReceipt requires a successful apply_patch receipt (got tool='{}', success={})",
                            rec.tool_name, rec.success
                        ),
                    });
                }
            }
            EvidenceKind::WebCitation {
                url,
                content_sha256,
                artifact_id,
                ..
            } => {
                let trimmed = url.trim();
                if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: item.receipt_id.clone().unwrap_or_default(),
                        reason: format!("WebCitation requires an http(s) URL (got '{trimmed}')"),
                    });
                }
                let Some(ref rid) = item.receipt_id else {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: String::new(),
                        reason: format!(
                            "WebCitation for '{trimmed}' must reference an authentic runtime receipt_id"
                        ),
                    });
                };
                let rec = self.require_authentic_receipt(rid)?;
                let is_web_tool = matches!(
                    rec.tool_name.as_str(),
                    "web_fetch" | "web_search" | "browser_navigate" | "browser_dom_snapshot"
                ) || rec.tool_name.starts_with("web_")
                    || rec.tool_name.starts_with("browser_");
                if !rec.success || !is_web_tool {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: rid.clone(),
                        reason: format!(
                            "WebCitation requires a successful web/browser tool receipt (got tool='{}', success={})",
                            rec.tool_name, rec.success
                        ),
                    });
                }
                if content_sha256.trim().is_empty()
                    && artifact_id.is_none()
                    && rec.raw_output_artifact_id.is_none()
                {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: rid.clone(),
                        reason: format!(
                            "WebCitation for '{trimmed}' must include content_sha256 or an artifact_id"
                        ),
                    });
                }
            }
            EvidenceKind::VisualObservation {
                source,
                artifact_id,
                ..
            } => {
                if source.trim().is_empty() || artifact_id.trim().is_empty() {
                    return Err(StateInvariantError::UnauthenticReceipt {
                        receipt_id: item.receipt_id.clone().unwrap_or_default(),
                        reason: "VisualObservation requires non-empty source and artifact_id"
                            .to_string(),
                    });
                }
                match &item.receipt_id {
                    Some(rid) => {
                        let rec = self.require_authentic_receipt(rid)?;
                        let is_visual_tool = matches!(
                            rec.tool_name.as_str(),
                            "browser_screenshot" | "desktop_screenshot" | "desktop_ui_tree"
                        ) || rec.tool_name.starts_with("browser_")
                            || rec.tool_name.starts_with("desktop_");
                        if !rec.success || !is_visual_tool {
                            return Err(StateInvariantError::UnauthenticReceipt {
                                receipt_id: rid.clone(),
                                reason: format!(
                                    "VisualObservation requires a successful browser/desktop visual tool receipt (got tool='{}', success={})",
                                    rec.tool_name, rec.success
                                ),
                            });
                        }
                    }
                    None => {
                        if producer != ModuleProducer::Runtime {
                            return Err(StateInvariantError::UnauthenticReceipt {
                                receipt_id: String::new(),
                                reason: format!(
                                    "worker producer {producer:?} cannot submit VisualObservation without an authentic runtime receipt_id"
                                ),
                            });
                        }
                    }
                }
            }
            EvidenceKind::FileLineCitation { .. }
            | EvidenceKind::MathVerification { .. }
            | EvidenceKind::Counterexample { .. } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use openo1_protocol::OrchestrationProfileKind;

    use super::*;
    use crate::types::CriterionOrigin;
    use crate::types::GoalCriterion;

    mod batch;
    mod preflight;

    fn sample_state(mode: VerificationMode, kind: TaskKind) -> SharedState {
        let goal = ImmutableGoal::new(
            "goal-1",
            "Prove or fix target",
            kind,
            mode,
            vec![GoalCriterion {
                id: "c1".into(),
                description: "must pass verification".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        SharedState::new(
            "run-1",
            goal,
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost),
            EffectiveBudget::default(),
            "fp_initial",
        )
    }

    fn dummy_receipt(id: &str, exit_code: i32) -> ExecutionReceipt {
        ExecutionReceipt {
            receipt_id: id.into(),
            run_id: "run-1".into(),
            worker_id: "w-1".into(),
            call_id: "call-1".into(),
            tool_name: "shell_command".into(),
            success: exit_code == 0,
            exit_code: Some(exit_code),
            command: Some("cargo test".into()),
            workdir: Some(".".into()),
            workspace_fingerprint_after: Some("fp_initial".into()),
            workspace_remained_clean: Some(true),
            raw_output_artifact_id: None,
            output_sha256: "abc".into(),
            recorded_at_ms: 1,
        }
    }

    #[test]
    fn invariant_1_goal_immutability_blocks_mismatch_and_relaxation() {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        let mut bad_hash = ModuleResult::runtime("rt");
        bad_hash.goal_hash_assertion = Some("wrong_hash".into());
        assert!(matches!(
            state.apply_module_result(bad_hash),
            Err(StateInvariantError::GoalImmutabilityViolation(_))
        ));

        let mut relax = ModuleResult::runtime("rt");
        relax.state_patches.push(StatePatch::RelaxGoalCriterion {
            criterion_id: "c1".into(),
        });
        assert!(matches!(
            state.apply_module_result(relax),
            Err(StateInvariantError::GoalImmutabilityViolation(_))
        ));
    }

    #[test]
    fn invariant_2_role_policy_and_no_self_approval() {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        state.record_runtime_receipt(dummy_receipt("rcpt_1", 0));

        // Implementer CANNOT submit a VerificationVerdict
        let mut impl_verdict = ModuleResult::worker(WorkerArchetype::Implementer, "w_impl");
        impl_verdict
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v1".into(),
                    verifier_id: "w_impl".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_1".into()],
                    summary: "self approved".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        assert!(matches!(
            state.apply_module_result(impl_verdict),
            Err(StateInvariantError::RolePermissionDenied { .. })
        ));

        // Even with Verifier role, if worker_id authored route_main, self-approval is blocked!
        let mut author = ModuleResult::runtime("rt");
        author.state_patches.push(StatePatch::RecordRouteAuthor {
            route_id: "route_main".into(),
            worker_id: "w_same".into(),
        });
        state.apply_module_result(author).unwrap();

        let mut same_id_verdict = ModuleResult::worker(WorkerArchetype::Verifier, "w_same");
        same_id_verdict
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v2".into(),
                    verifier_id: "w_same".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_1".into()],
                    summary: "sneaky self approval".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        assert!(matches!(
            state.apply_module_result(same_id_verdict),
            Err(StateInvariantError::SelfApprovalForbidden { .. })
        ));
    }

    #[test]
    fn invariant_3_receipt_authenticity_blocks_forged_and_tampered_exit_codes() {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        state.record_runtime_receipt(dummy_receipt("rcpt_fail", 1));

        // Forged receipt ID
        let mut forged = ModuleResult::worker(WorkerArchetype::Implementer, "w1");
        forged.evidence.push(EvidenceItem {
            evidence_id: "ev1".into(),
            receipt_id: Some("rcpt_forged".into()),
            kind: EvidenceKind::CommandReceipt {
                receipt_id: "rcpt_forged".into(),
                command: "cargo test".into(),
                exit_code: 0,
            },
            summary: "pretend passed".into(),
        });
        assert!(matches!(
            state.apply_module_result(forged),
            Err(StateInvariantError::UnauthenticReceipt { .. })
        ));

        // Real receipt ID, lied about exit code 0 when actual was 1
        let mut tampered = ModuleResult::worker(WorkerArchetype::Implementer, "w1");
        tampered.evidence.push(EvidenceItem {
            evidence_id: "ev2".into(),
            receipt_id: Some("rcpt_fail".into()),
            kind: EvidenceKind::CommandReceipt {
                receipt_id: "rcpt_fail".into(),
                command: "cargo test".into(),
                exit_code: 0,
            },
            summary: "lied exit code".into(),
        });
        assert!(matches!(
            state.apply_module_result(tampered),
            Err(StateInvariantError::UnauthenticReceipt { .. })
        ));
    }

    #[test]
    fn invariant_4_math_numeric_sample_cannot_pass_formal_or_symbolic() {
        let mut state = sample_state(VerificationMode::FormalOrSymbolic, TaskKind::MathProof);
        let mut numeric_pass = ModuleResult::worker(WorkerArchetype::Verifier, "ver_math");
        numeric_pass.evidence.push(EvidenceItem {
            evidence_id: "ev_num".into(),
            receipt_id: None,
            kind: EvidenceKind::MathVerification {
                level: MathProofLevel::NumericSample,
                tool: "python".into(),
                statement: "checked n=1..1000".into(),
                artifact_id: None,
            },
            summary: "numeric test passed for 1000 samples".into(),
        });
        numeric_pass
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v_num".into(),
                    verifier_id: "ver_math".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec!["ev_num".into()],
                    receipt_ids: vec![],
                    summary: "passed numerically".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        assert!(matches!(
            state.apply_module_result(numeric_pass),
            Err(StateInvariantError::NumericSampleCannotProve(_))
        ));

        // SymbolicIdentity DOES pass
        let mut sym_pass = ModuleResult::worker(WorkerArchetype::Verifier, "ver_math");
        sym_pass.evidence.push(EvidenceItem {
            evidence_id: "ev_sym".into(),
            receipt_id: None,
            kind: EvidenceKind::MathVerification {
                level: MathProofLevel::SymbolicIdentity,
                tool: "sympy".into(),
                statement: "simplify(lhs - rhs) == 0".into(),
                artifact_id: None,
            },
            summary: "symbolic identity proved".into(),
        });
        sym_pass
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v_sym".into(),
                    verifier_id: "ver_math".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec!["ev_sym".into()],
                    receipt_ids: vec![],
                    summary: "symbolic identity proved".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        state.apply_module_result(sym_pass).unwrap();
        assert_eq!(state.active_route().unwrap().status, RouteStatus::Verified);
    }

    #[test]
    fn invariant_5_and_6_fingerprint_refresh_invalidates_verdicts_and_failures_are_preserved() {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        state.record_runtime_receipt(dummy_receipt("rcpt_1", 0));

        // Independent verifier passes fp_initial
        let mut pass = ModuleResult::worker(WorkerArchetype::Verifier, "ver_1");
        pass.state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v1".into(),
                    verifier_id: "ver_1".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_1".into()],
                    summary: "tests pass".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        state.apply_module_result(pass).unwrap();
        assert_eq!(state.active_route().unwrap().status, RouteStatus::Verified);

        // Workspace mutates -> fp_after_edit automatically invalidates v1!
        let mut fp_update = ModuleResult::runtime("rt");
        fp_update
            .state_patches
            .push(StatePatch::RecordRouteWorkspaceFingerprint {
                route_id: "route_main".into(),
                new_fingerprint: "fp_after_edit".into(),
                diff_artifact_id: Some("art_diff_1".into()),
            });
        let applied = state.apply_module_result(fp_update).unwrap();
        assert_eq!(applied.verdicts_invalidated, 1);
        assert!(state.verdicts[0].stale);
        assert_eq!(state.active_route().unwrap().status, RouteStatus::Active);

        // Invariant 6: erasing failures is rejected
        let mut erase = ModuleResult::runtime("rt");
        erase.state_patches.push(StatePatch::EraseFailureHistory {
            reason: "hide errors".into(),
        });
        assert!(matches!(
            state.apply_module_result(erase),
            Err(StateInvariantError::FailurePreservationViolation(_))
        ));
    }

    #[test]
    fn invariants_block_receipt_type_confusion_identity_spoofing_and_blocker_tampering() {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        // Record a read_file receipt (exit_code = None) and a shell receipt for `echo hi`
        state.record_runtime_receipt(ExecutionReceipt {
            receipt_id: "rcpt_read".into(),
            run_id: "run-1".into(),
            worker_id: "w1".into(),
            call_id: "c_read".into(),
            tool_name: "read_file".into(),
            success: true,
            exit_code: None,
            command: None,
            workdir: None,
            workspace_fingerprint_after: None,
            workspace_remained_clean: None,
            raw_output_artifact_id: None,
            output_sha256: "h".into(),
            recorded_at_ms: 1,
        });
        state.record_runtime_receipt(ExecutionReceipt {
            receipt_id: "rcpt_echo".into(),
            run_id: "run-1".into(),
            worker_id: "w1".into(),
            call_id: "c_echo".into(),
            tool_name: "shell_command".into(),
            success: true,
            exit_code: Some(0),
            command: Some("echo hi".into()),
            workdir: Some(".".into()),
            workspace_fingerprint_after: None,
            workspace_remained_clean: Some(true),
            raw_output_artifact_id: None,
            output_sha256: "h2".into(),
            recorded_at_ms: 2,
        });

        // 1. Receipt-type confusion: citing read_file receipt as CommandReceipt must fail
        let mut confused = ModuleResult::worker(WorkerArchetype::Implementer, "w1");
        confused.evidence.push(EvidenceItem {
            evidence_id: "ev_bad_type".into(),
            receipt_id: Some("rcpt_read".into()),
            kind: EvidenceKind::CommandReceipt {
                receipt_id: "rcpt_read".into(),
                command: "cargo test".into(),
                exit_code: 0,
            },
            summary: "pretend read_file was cargo test".into(),
        });
        assert!(matches!(
            state.apply_module_result(confused),
            Err(StateInvariantError::UnauthenticReceipt { .. })
        ));

        // 2. Command mismatch: citing `echo hi` receipt as `cargo test` must fail
        let mut wrong_cmd = ModuleResult::worker(WorkerArchetype::Implementer, "w1");
        wrong_cmd.evidence.push(EvidenceItem {
            evidence_id: "ev_wrong_cmd".into(),
            receipt_id: Some("rcpt_echo".into()),
            kind: EvidenceKind::CommandReceipt {
                receipt_id: "rcpt_echo".into(),
                command: "cargo test".into(),
                exit_code: 0,
            },
            summary: "lied about command".into(),
        });
        assert!(matches!(
            state.apply_module_result(wrong_cmd),
            Err(StateInvariantError::UnauthenticReceipt { .. })
        ));

        // 3. PatchDiffReceipt citing non-apply_patch receipt must fail
        let mut bad_patch_ev = ModuleResult::worker(WorkerArchetype::Implementer, "w1");
        bad_patch_ev.evidence.push(EvidenceItem {
            evidence_id: "ev_bad_patch".into(),
            receipt_id: Some("rcpt_read".into()),
            kind: EvidenceKind::PatchDiffReceipt {
                receipt_id: "rcpt_read".into(),
                affected_paths: vec![],
                diff_artifact_id: None,
            },
            summary: "fake patch receipt".into(),
        });
        assert!(matches!(
            state.apply_module_result(bad_patch_ev),
            Err(StateInvariantError::UnauthenticReceipt { .. })
        ));

        // 4. Identity spoofing: route author trying to pass verdict with different verifier_id fails
        let mut author = ModuleResult::runtime("rt");
        author.state_patches.push(StatePatch::RecordRouteAuthor {
            route_id: "route_main".into(),
            worker_id: "w_author".into(),
        });
        state.apply_module_result(author).unwrap();

        let mut spoofed = ModuleResult::worker(WorkerArchetype::Verifier, "w_author");
        spoofed
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: "v_spoof".into(),
                    verifier_id: "w_other_fake".into(),
                    route_id: "route_main".into(),
                    passed: true,
                    score_bps: 10_000,
                    verified_workspace_fingerprint: "fp_initial".into(),
                    workspace_remained_clean: true,
                    checked_criteria: vec!["c1".into()],
                    missing_criteria: vec![],
                    evidence_ids: vec![],
                    receipt_ids: vec!["rcpt_echo".into()],
                    summary: "spoofed verifier_id".into(),
                    blocking_issues: vec![],
                    stale: false,
                    stale_reason: None,
                },
            });
        assert!(matches!(
            state.apply_module_result(spoofed),
            Err(StateInvariantError::RolePermissionDenied { .. })
        ));

        // 5. Blocker tampering: Implementer cannot resolve or downgrade an existing Critical blocker
        let mut add_blk = ModuleResult::runtime("rt");
        add_blk.blockers.push(BlockerRecord {
            blocker_id: "blk_crit".into(),
            route_id: "route_main".into(),
            description: "security regression".into(),
            severity: crate::types::BlockerSeverity::Critical,
            resolved: false,
            resolution_note: None,
        });
        state.apply_module_result(add_blk).unwrap();

        let mut silence_blk = ModuleResult::worker(WorkerArchetype::Implementer, "w_author");
        silence_blk.blockers.push(BlockerRecord {
            blocker_id: "blk_crit".into(),
            route_id: "route_main".into(),
            description: "nothing to see".into(),
            severity: crate::types::BlockerSeverity::Low,
            resolved: true,
            resolution_note: Some("self-dismissed".into()),
        });
        assert!(matches!(
            state.apply_module_result(silence_blk),
            Err(StateInvariantError::FailurePreservationViolation(_))
        ));

        let mut impl_resolve = ModuleResult::worker(WorkerArchetype::Implementer, "w_author");
        impl_resolve.state_patches.push(StatePatch::ResolveBlocker {
            blocker_id: "blk_crit".into(),
            resolution_note: "trust me".into(),
        });
        assert!(matches!(
            state.apply_module_result(impl_resolve),
            Err(StateInvariantError::RolePermissionDenied { .. })
        ));

        // Verifier CAN resolve the blocker legitimately
        let mut ver_resolve = ModuleResult::worker(WorkerArchetype::Verifier, "ver_indep");
        ver_resolve.state_patches.push(StatePatch::ResolveBlocker {
            blocker_id: "blk_crit".into(),
            resolution_note: "verified fix".into(),
        });
        state.apply_module_result(ver_resolve).unwrap();
        assert!(state.blockers["blk_crit"].resolved);
    }
}
