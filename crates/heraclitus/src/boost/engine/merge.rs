//! Worker output is a proposal until its contract and lease both succeed.
//! A failed proposal must never become a completed branch on the next round.
use super::*;
use crate::boost::supervisor::WorkerStatus;
use openo1_protocol::PermissionTier;
use std::collections::BTreeSet;

/// Lease admission and later publication must refer to the same Work grant.
/// Raising the tier again cannot revive a proposal from a revoked lease.
#[derive(Clone)]
pub(super) struct LeaseGrant {
    pub(super) writable: bool,
    pub(super) allow_git: bool,
    revoked: CancellationToken,
}

impl LeaseGrant {
    pub(super) fn capture(config: &HeraclitusEngineConfig, permissions: &SessionApprovals) -> Self {
        let (tier, _, revoked) = permissions.permission_fence();
        let writable = tier != Some(PermissionTier::ReadOnly)
            && config.capability_policy.permission_tier != PermissionTier::ReadOnly
            && can_publish(config, &config.workspace_root);
        let allow_git = writable
            && config
                .permits_verification(tier.unwrap_or(config.capability_policy.permission_tier));
        Self {
            writable,
            allow_git,
            revoked,
        }
    }
}

#[cfg(test)]
#[test]
fn live_lease_grant_cannot_revive_or_raise_the_project_ceiling() {
    use PermissionTier::*;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let mut config = HeraclitusEngineConfig::new(root.clone(), root);
    config.work_project = true;
    config.capability_policy = CapabilityPolicy::for_full_access();
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    let permissions = SessionApprovals::for_work(FullAccess);
    let initial = LeaseGrant::capture(&config, &permissions);
    assert!(initial.writable && initial.allow_git);
    assert!(permissions.set_permission_tier(Restricted));
    let restricted = LeaseGrant::capture(&config, &permissions);
    assert!(restricted.writable && !restricted.allow_git);
    assert!(permissions.set_permission_tier(ReadOnly));
    assert!(!LeaseGrant::capture(&config, &permissions).writable);
    assert!(permissions.set_permission_tier(FullAccess));
    assert!(initial.revoked.is_cancelled() && restricted.revoked.is_cancelled());
    config.sandbox_policy = SandboxPolicy::default();
    assert!(!LeaseGrant::capture(&config, &permissions).allow_git);
    assert!(!config.observer_policy(true).allow_shell);
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    config.capability_policy = CapabilityPolicy::for_read_only();
    assert!(!LeaseGrant::capture(&config, &permissions).writable);
    assert!(!config.permits_verification(FullAccess));
}

pub(super) struct MergeProgress {
    pub(super) published: bool,
    grant: LeaseGrant,
}

fn can_publish(config: &HeraclitusEngineConfig, root: &Path) -> bool {
    if !config.capability_policy.allow_workspace_write || root != config.workspace_root {
        return false;
    }
    match &config.sandbox_policy {
        SandboxPolicy::ReadOnly => false,
        SandboxPolicy::DangerFullAccess => true,
        SandboxPolicy::WorkspaceWrite { writable_roots, .. } => {
            // As in ToolContext::allowed_write_roots, writable_roots are
            // additional grants. A lease never publishes to a different root.
            let roots = std::iter::once(&config.workspace_root)
                .chain(writable_roots)
                .cloned()
                .collect::<Vec<_>>();
            openo1_apply_patch::is_within_allowed_roots(root, &roots)
        }
    }
}

pub(super) fn isolated_sandbox(config: &HeraclitusEngineConfig) -> SandboxPolicy {
    // Additional absolute writable roots may include the main tree. They
    // cannot be inherited by an isolated writer, even for full-access runs.
    if !config.capability_policy.allow_workspace_write {
        return SandboxPolicy::ReadOnly;
    }
    let network_access = match config.sandbox_policy {
        SandboxPolicy::ReadOnly => return SandboxPolicy::ReadOnly,
        SandboxPolicy::WorkspaceWrite { network_access, .. } => network_access,
        SandboxPolicy::DangerFullAccess => true,
    };
    SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access,
    }
}

impl MergeProgress {
    pub(super) fn new(grant: &LeaseGrant) -> Self {
        Self {
            published: false,
            grant: grant.clone(),
        }
    }

    pub(super) async fn publish(
        &mut self,
        config: &HeraclitusEngineConfig,
        manager: &WorkspaceLeaseManager,
        lease: &WorkspaceLease,
        state: &mut SharedState,
        artifacts: Option<&ArtifactStore>,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("任务已取消，停止合并。".into());
        }
        if !matches!(
            lease.isolation_mode,
            WorkspaceIsolationMode::GitWorktree { .. }
        ) {
            return Ok(());
        }
        if self.grant.revoked.is_cancelled() {
            return Err("Work 权限已变更，已撤销旧工作树的合并。".into());
        }
        if !self.grant.allow_git
            || lease.route_id != state.active_route_id
            || !can_publish(config, manager.workspace_root())
        {
            return Err("工作树所属路线、工作区或写入权限不匹配。".into());
        }
        let merged = match manager
            .merge_worktree_with_permission(
                lease,
                artifacts,
                Some(&mut state.file_change_ledger),
                cancel,
                &self.grant.revoked,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                self.published |= matches!(err, LeaseError::MergePartial { .. });
                if self.grant.revoked.is_cancelled() && matches!(err, LeaseError::MergeCancelled) {
                    return Err("Work 权限已变更，已撤销正在等待的合并。".into());
                }
                let message = format!("工作树 {} 合并失败。{err}", lease.worker_id);
                if !matches!(err, LeaseError::MergeCancelled) {
                    let mut failure = ModuleResult::runtime("merge_gate");
                    let proposed = err.diff_artifact_id().map(str::to_owned);
                    if let Some(id) = &proposed {
                        failure.artifacts.push(id.clone());
                    }
                    failure.state_patches.push(StatePatch::AddNegativeMemory {
                        entry: NegativeMemoryEntry {
                            entry_id: format!("neg_{}", Uuid::new_v4().simple()),
                            route_id: lease.route_id.clone(),
                            signature_hash: NoRepeatGuard::signature_for(&lease.route_id, &message),
                            failure_kind: if matches!(err, LeaseError::MergePartial { .. }) {
                                "merge_partial"
                            } else {
                                "merge_conflict"
                            }
                            .into(),
                            reason: message.clone(),
                            artifact_id: proposed,
                            recorded_at_ms: now_epoch_ms(),
                        },
                    });
                    state
                        .apply_module_result(failure)
                        .map_err(|e| format!("{message} 无法记录合并失败。{e}"))?;
                }
                return Err(message);
            }
        };
        self.published |= !merged.merged_files.is_empty();
        let mut update = ModuleResult::runtime("merge_gate");
        update
            .state_patches
            .push(StatePatch::RecordRouteWorkspaceFingerprint {
                route_id: lease.route_id.clone(),
                new_fingerprint: merged.new_workspace_fingerprint,
                diff_artifact_id: merged.diff_artifact_id,
            });
        state
            .apply_module_result(update)
            .map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err("合并时任务取消。".into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct RoundReports {
    // None marks a duplicate. Never substitute a report from an earlier attempt.
    reports: BTreeMap<String, Option<ModuleResult>>,
    timed_out: BTreeSet<String>,
    observed_writes: BTreeSet<String>,
    failed: BTreeMap<String, TurnAbortReason>,
    // Boost and ordinary Pro citation verification need a persistent distinction
    // between runtime-observed receipts and references submitted by a model.
    observed_receipts: Option<BTreeMap<String, Vec<String>>>,
}

impl RoundReports {
    pub(super) fn collect(&mut self, event: SupervisorEvent) -> Option<SupervisorEvent> {
        match event {
            SupervisorEvent::WorkerReportSubmitted {
                worker_id,
                report,
                evidence,
            } => {
                let mut result = ModuleResult::worker(report.archetype, worker_id.clone());
                result.evidence = evidence;
                result
                    .state_patches
                    .push(StatePatch::RecordWorkerReport { report });
                self.reports
                    .entry(worker_id)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(result));
                None
            }
            SupervisorEvent::ProblemMapSubmitted { worker_id, .. }
            | SupervisorEvent::VerificationVerdictSubmitted { worker_id, .. } => {
                self.reports.insert(worker_id, None);
                None
            }
            event => {
                match &event {
                    SupervisorEvent::ReceiptRecorded { worker_id, receipt }
                        if worker_id == &receipt.worker_id =>
                    {
                        if let Some(by_worker) = &mut self.observed_receipts {
                            by_worker
                                .entry(worker_id.clone())
                                .or_default()
                                .push(receipt.receipt_id.clone());
                        }
                    }
                    SupervisorEvent::WorkerCompleted {
                        worker_id, outcome, ..
                    } if !outcome.completed => {
                        self.failed.insert(
                            worker_id.clone(),
                            outcome.abort_reason.unwrap_or(TurnAbortReason::Error),
                        );
                    }
                    SupervisorEvent::WatchdogTimeout { worker_id, .. } => {
                        self.timed_out.insert(worker_id.clone());
                    }
                    SupervisorEvent::FileChangesObserved { worker_id, changes }
                        if !changes.is_empty() =>
                    {
                        self.observed_writes.insert(worker_id.clone());
                    }
                    _ => {}
                }
                Some(event)
            }
        }
    }

    fn take_checked(
        &mut self,
        state: &SharedState,
        supervisor: &SubagentSupervisor,
        lease: &WorkspaceLease,
        node: &PlanNode,
    ) -> Result<ModuleResult, String> {
        let id = &lease.worker_id;
        let snapshot = supervisor
            .inspect(id)
            .ok_or_else(|| format!("未注册的执行者 {id}"))?;
        if snapshot.status != WorkerStatus::Completed
            || self.timed_out.contains(id)
            || self.failed.contains_key(id)
            || snapshot.run_id != state.run_id
            || snapshot.route_id != state.active_route_id
            || snapshot.node_id != node.node_id
            || snapshot.archetype != node.assigned_archetype
        {
            return Err(format!("执行者 {id} 未成功结束或身份发生变化。"));
        }
        let mut result = self
            .reports
            .remove(id)
            .flatten()
            .ok_or_else(|| format!("执行者 {id} 未提交唯一的结构化报告。"))?;
        let [StatePatch::RecordWorkerReport { report }] = result.state_patches.as_mut_slice()
        else {
            return Err("报告格式错误。".into());
        };
        if &report.worker_id != id
            || report.node_id != node.node_id
            || report.route_id != lease.route_id
            || report.archetype != node.assigned_archetype
            || report.summary.trim().is_empty()
        {
            return Err(format!("执行者 {id} 的报告与派发身份不符或摘要为空。"));
        }
        if state.is_boost() || state.is_swarm() {
            let mut blockers = BTreeSet::new();
            for blocker in &mut report.blockers {
                let key = blocker.blocker_id.as_str();
                if key.trim().is_empty()
                    || !blockers.insert(key)
                    || state
                        .blockers
                        .get(key)
                        .is_some_and(|old| old.route_id != report.route_id)
                {
                    return Err("专员提交了空白、重复或其他路线的阻塞编号。".into());
                }
                // Only a later independent verdict can resolve a blocker.
                blocker.route_id.clone_from(&report.route_id);
                blocker.resolved = false;
                blocker.resolution_note = None;
            }
            let mut new_ids = BTreeSet::new();
            if result.evidence.iter().any(|ev| {
                let id = ev.evidence_id.as_str();
                id.trim().is_empty() || state.evidence.contains_key(id) || !new_ids.insert(id)
            }) {
                return Err(
                    "专员提供的新证据必须使用本轮唯一的非空编号，不能覆盖历史记录。".into(),
                );
            }
        }
        result.goal_hash_assertion = Some(state.goal.immutable_hash.clone());
        Ok(result)
    }
}

/// All reservations and leases remain owned by this host until each dispatched
/// worker has stopped. A serialized failure leaves later jobs undispatched.
pub(super) struct ExecutionRound<'a, F> {
    pub config: &'a HeraclitusEngineConfig,
    pub state: &'a mut SharedState,
    pub supervisor: &'a mut SubagentSupervisor,
    pub controls: &'a mut mpsc::UnboundedReceiver<(String, WorkerControlAction)>,
    pub inject_rx: &'a mut Option<mpsc::UnboundedReceiver<WorkInjection>>,
    pub injections: &'a mut InjectionTracker,
    pub leases: &'a WorkspaceLeaseManager,
    pub artifacts: Option<&'a Arc<ArtifactStore>>,
    pub recorder: Option<&'a Arc<dyn RawOutputRecorder>>,
    pub usage: &'a mut TokenUsage,
    pub calls: &'a mut usize,
    pub wf_parent_usage: Option<&'a StdMutex<TokenUsage>>,
    pub started: Instant,
    pub emit: &'a F,
    pub cancel: &'a CancellationToken,
}

type Failure = (TurnAbortReason, String);

fn rejected(message: impl ToString) -> Failure {
    (TurnAbortReason::VerificationFailed, message.to_string())
}

fn interrupted() -> Failure {
    (TurnAbortReason::Interrupted, "执行已取消。".into())
}

impl<F: Fn(EventMsg)> ExecutionRound<'_, F> {
    pub(super) async fn execute(
        &mut self,
        packets: Vec<(String, WorkPacket)>,
        branches: Option<&branches::BranchQueue>,
    ) -> Result<(), RunStop> {
        let (ids, mut packets): (Vec<_>, Vec<_>) = packets.into_iter().unzip();
        if self.state.is_boost()
            && let [packet] = packets.as_mut_slice()
        {
            specialist::prepare_dispatch(self.state, packet, self.emit);
        }
        let grant = LeaseGrant::capture(self.config, self.supervisor.work_permissions());
        let requests: Vec<_> = packets
            .iter()
            .map(|pkt| LeaseRequest {
                worker_id: self.state.boost.as_ref().map_or_else(
                    || format!("w_{}_{}", pkt.archetype.as_str(), pkt.node_id),
                    |session| session.worker_id.clone(),
                ),
                route_id: pkt.route_id.clone(),
                writable_paths: pkt.tool_scope.writable_paths.clone(),
                read_only: pkt.tool_scope.read_only_only || !grant.writable,
            })
            .collect();
        let mut progress = MergeProgress::new(&grant);
        let result = if self.cancel.is_cancelled() {
            Err(interrupted())
        } else {
            match self
                .leases
                .acquire_scoped_leases(&requests, grant.allow_git)
            {
                Ok(leases) => {
                    let result = self
                        .execute_leased(packets, &ids, &leases, &mut progress, branches)
                        .await;
                    for lease in &leases {
                        self.leases.release_lease(lease);
                    }
                    result
                }
                Err(err) => Err(rejected(format!("无法取得工作区租约。{err}"))),
            }
        };
        for id in &ids {
            if self.state.budget.active_reservations.contains_key(id) {
                let _ = self.state.budget.release(id);
            }
        }
        let (reason, message) = match result {
            Ok(()) if !self.cancel.is_cancelled() => return Ok(()),
            Ok(()) => interrupted(),
            Err(failure) => failure,
        };
        let reason = if self.cancel.is_cancelled() {
            TurnAbortReason::Interrupted
        } else {
            reason
        };
        if progress.published {
            let observed = observe_for_review(self.leases, self.cancel).await;
            let diff = self
                .state
                .active_route()
                .and_then(|route| route.diff_artifact_ids.last().cloned());
            return Err(record_workspace_review(
                self.state,
                self.artifacts.map(Arc::as_ref),
                observed,
                diff,
                reason,
                format!("执行未完成（{message}）。"),
                self.emit,
            ));
        }
        if matches!(
            reason,
            TurnAbortReason::GoalBlocked | TurnAbortReason::GoalStalled
        ) {
            return Err(RunStop::goal(reason, message));
        }
        if reason != TurnAbortReason::Interrupted {
            (self.emit)(EventMsg::Error { message });
        }
        Err(reason.into())
    }

    fn set_nodes(&mut self, nodes: Vec<PlanNode>) -> Result<(), Failure> {
        let mut patch = ModuleResult::runtime("engine");
        patch.state_patches.push(StatePatch::UpsertPlanNodes {
            route_id: self.state.active_route_id.clone(),
            nodes,
        });
        self.state.apply_module_result(patch).map_err(rejected)?;
        Ok(())
    }

    async fn execute_leased(
        &mut self,
        packets: Vec<WorkPacket>,
        ids: &[String],
        leases: &[WorkspaceLease],
        progress: &mut MergeProgress,
        branches: Option<&branches::BranchQueue>,
    ) -> Result<(), Failure> {
        if leases.len() != packets.len() || leases.is_empty() {
            return Err(rejected("租约与执行任务数量不匹配。"));
        }
        let serialized = leases.iter().any(|l| l.serialize_execution);
        let direct = leases.iter().any(|l| {
            matches!(
                l.isolation_mode,
                WorkspaceIsolationMode::DisjointPathLeases { .. }
                    | WorkspaceIsolationMode::SnapshotSerialized { .. }
            )
        });
        let before = direct
            .then(|| WorkspaceCleanlinessSnapshot::capture(&self.config.workspace_root))
            .transpose()
            .map_err(rejected)?;
        let mut nodes: Vec<_> = packets
            .iter()
            .map(|pkt| PlanNode {
                node_id: pkt.node_id.clone(),
                title: pkt.node_id.clone(),
                description: if self.state.is_boost() {
                    format!(
                        "{} · 第 {} 轮",
                        pkt.archetype.as_str(),
                        self.state.current_round + 1
                    )
                } else {
                    pkt.objective.clone()
                },
                depends_on: branches
                    .map(|queue| queue.depends_on(self.state, &pkt.node_id))
                    .unwrap_or_default(),
                assigned_archetype: pkt.archetype,
                target_paths: pkt.tool_scope.writable_paths.clone(),
                status: PlanNodeStatus::Pending,
                artifact_ids: vec![],
            })
            .collect();
        self.set_nodes(nodes.clone())?;
        let mut packets = packets.into_iter();
        let width = if serialized { 1 } else { leases.len() };
        let mut result = Ok(());
        for (i, group) in leases.chunks(width).enumerate() {
            if self.cancel.is_cancelled() {
                result = Err(interrupted());
                break;
            }
            let start = i * width;
            let range = start..start + group.len();
            let group_nodes = &mut nodes[range.clone()];
            for node in group_nodes.iter_mut() {
                node.status = PlanNodeStatus::Running;
            }
            result = self.set_nodes(group_nodes.to_vec());
            if result.is_err() {
                break;
            }
            if let Some(team) = &self.supervisor.swarm
                && let Err(error) = team.dispatch(group_nodes, self.state.current_round).await
            {
                result = Err(rejected(error));
                break;
            }
            for (pkt, lease) in packets
                .by_ref()
                .take(group.len())
                .zip(group)
            {
                let mut spec = build_dispatch_spec(
                    Some(lease.worker_id.clone()),
                    pkt,
                    lease,
                    self.state,
                    self.config,
                    self.recorder.cloned(),
                    self.artifacts.cloned(),
                );
                if let Some(swarm) = &mut self.state.swarm
                    && let Some(name) = crate::swarm::branch_name(&spec.packet.node_id)
                {
                    spec.initial_history = swarm.histories.remove(name).map(ContextSnapshot::into_manager);
                }
                if let Some(session) = &mut self.state.boost {
                    spec.initial_history = Some(std::mem::take(&mut session.history).into_manager());
                    self.supervisor.dispatch_specialist(spec, session.goal_plan.take());
                } else {
                    self.supervisor.dispatch_one(spec);
                }
            }
            let mut reports = RoundReports {
                observed_receipts: branches::requires_citation_sources(self.state)
                    .then(BTreeMap::new),
                ..Default::default()
            };
            let goal_stop = drain_supervisor_until_idle(
                self.supervisor,
                self.state,
                &self.config.workspace_root,
                self.controls,
                self.inject_rx,
                self.injections,
                self.usage,
                self.calls,
                self.emit,
                Some(&mut reports),
            )
            .await;
            progress.published |= !reports.observed_writes.is_empty();
            for (lease, id) in group.iter().zip(&ids[range]) {
                commit_worker_budget(
                    self.supervisor,
                    &lease.worker_id,
                    id,
                    self.state,
                    self.started,
                );
                self.supervisor.reclaim_resources(&lease.worker_id).await;
                if let Some(swarm) = &mut self.state.swarm
                    && let Some(snapshot) = self.supervisor.inspect(&lease.worker_id)
                    && let Some(name) = crate::swarm::branch_name(&snapshot.node_id)
                    && let Some((history, _)) = self.supervisor.take_specialist_snapshot(&lease.worker_id).await
                {
                    swarm.histories.insert(name.to_owned(), history);
                }
                if let Some(session) = &mut self.state.boost {
                    if let Some((snapshot, plan)) = self
                        .supervisor
                        .take_specialist_snapshot(&lease.worker_id)
                        .await
                    {
                        session.history = snapshot;
                        session.goal_plan = plan;
                    }
                    if let Some(worker) = self.supervisor.inspect(&lease.worker_id) {
                        session.delivered = session
                            .delivered
                            .saturating_add(worker.work_steering_delivered)
                            .min(session.steering.len());
                        if !self.cancel.is_cancelled() {
                            specialist::model_failure(self.state, &worker, self.emit);
                        }
                    }
                }
            }
            let (wf_u, wf_c) = self.supervisor.take_workflow_usage();
            *self.usage += wf_u;
            *self.calls += wf_c;
            if let Some(parent) = self.wf_parent_usage {
                *parent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = *self.usage;
            }
            // Reconcile direct writers once, before any isolated writes. On a
            // serialized run only direct leases exist and we scan after the loop.
            if !serialized && let Some(before) = &before {
                result = self.reconcile(before, progress);
                if result.is_err() {
                    break;
                }
            }
            result = if let Some(stop) = goal_stop {
                Err(stop)
            } else {
                self.publish_group(group, group_nodes, reports, progress)
                    .await
            };
            if self.state.is_boost() {
                for lease in group {
                    self.supervisor.forget_reclaimed(&lease.worker_id);
                }
            }
            if result.is_err() {
                break;
            }
        }
        if serialized && let Some(before) = &before {
            let reconciled = self.reconcile(before, progress);
            result = result.and(reconciled);
        }
        for node in &mut nodes {
            node.status = match node.status {
                PlanNodeStatus::Pending => PlanNodeStatus::Skipped,
                PlanNodeStatus::Running => PlanNodeStatus::Failed,
                status => status,
            };
        }
        self.set_nodes(nodes)?;
        // Successful isolated publication already returned the exact post-write
        // fingerprint. Failed/no-writer batches still need a current observation.
        if before.is_none() && !progress.published && !self.cancel.is_cancelled() {
            let refreshed =
                workflow::refresh_workspace(self.state, &self.config.workspace_root, None);
            result = result.and(refreshed.map(|_| ()));
        }
        result
    }

    fn reconcile(
        &mut self,
        before: &WorkspaceCleanlinessSnapshot,
        progress: &mut MergeProgress,
    ) -> Result<(), Failure> {
        let root = &self.config.workspace_root;
        let after = workflow::capture_workspace(self.state, root, None).inspect_err(|_| {
            // The primary workspace could not be observed after a direct writer.
            progress.published = true;
        })?;
        if before.fingerprint != after.fingerprint {
            progress.published = true;
            if let Some(store) = self.artifacts {
                WorkFileChangeLedger::reconcile_snapshot_files(
                    root,
                    &before.files,
                    &after.files,
                    &BTreeMap::new(),
                    store,
                    |visit| {
                        visit(&mut self.state.file_change_ledger);
                        Ok(())
                    },
                    |_, _| {},
                )
                .map_err(rejected)?;
            }
        }
        Ok(())
    }

    async fn publish_group(
        &mut self,
        leases: &[WorkspaceLease],
        nodes: &mut [PlanNode],
        mut reports: RoundReports,
        progress: &mut MergeProgress,
    ) -> Result<(), Failure> {
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        let mut proposals = Vec::with_capacity(leases.len());
        let mut results = Vec::with_capacity(leases.len());
        let mut evidence_ids = BTreeSet::new();
        for (lease, node) in leases.iter().zip(nodes.iter_mut()) {
            let id = &lease.worker_id;
            if self
                .supervisor
                .inspect(id)
                .is_some_and(|s| s.status == WorkerStatus::Cancelled)
                && !reports.timed_out.contains(id)
            {
                node.status = PlanNodeStatus::Failed;
                if reports.observed_writes.contains(id) || leases.len() == 1 {
                    return Err(interrupted());
                }
                // The user explicitly cancelled this worker, not its siblings.
                continue;
            }
            let result = reports
                .take_checked(self.state, self.supervisor, lease, node)
                .map_err(|message| {
                    (
                        reports
                            .failed
                            .get(id)
                            .copied()
                            .unwrap_or(TurnAbortReason::VerificationFailed),
                        message,
                    )
                })?;
            if self.state.is_swarm()
                && result.evidence.iter().any(|ev| !evidence_ids.insert(ev.evidence_id.clone()))
            {
                return Err(rejected("Swarm 成员提交了重复的证据编号。"));
            }
            proposals.push((lease, node));
            results.push(result);
        }
        if proposals.is_empty() {
            return Err(interrupted());
        }
        self.state
            .validate_module_results(&results)
            .map_err(rejected)?;
        // Publication can partially succeed on disk. Delay *all* reports
        // until the group succeeds: later rounds skip reported branches.
        for (lease, _) in &proposals {
            progress
                .publish(
                    self.config,
                    self.leases,
                    lease,
                    self.state,
                    self.artifacts.map(Arc::as_ref),
                    self.cancel,
                )
                .await
                .map_err(rejected)?;
        }
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        // Store provenance only for reports accepted by the entire group.
        // Receipt events might arrive after their report but always precede
        // the terminal event. Rejected and cancelled workers have no entry.
        let sources = reports.observed_receipts.map(|mut by_worker| {
            results
                .iter()
                .filter_map(|result| {
                    let [StatePatch::RecordWorkerReport { report }] =
                        result.state_patches.as_slice()
                    else {
                        return None;
                    };
                    Some((
                        report.report_id.clone(),
                        crate::state::ProReportSources {
                            receipt_ids: by_worker.remove(&report.worker_id).unwrap_or_default(),
                            evidence_ids: result
                                .evidence
                                .iter()
                                .map(|ev| ev.evidence_id.clone())
                                .collect(),
                        },
                    ))
                })
                .collect::<Vec<_>>()
        });
        self.state.apply_module_results(results).map_err(rejected)?;
        if let Some(sources) = sources {
            self.state.pro_report_sources.extend(sources);
        }
        for (_, node) in proposals {
            node.status = PlanNodeStatus::Completed;
        }
        // Only a successful group can record an omitted sibling. Any failure
        // before admission must remain retryable, including a direct write.
        for node in nodes {
            if node.status == PlanNodeStatus::Failed {
                node.status = PlanNodeStatus::Cancelled;
            }
        }
        Ok(())
    }
}
