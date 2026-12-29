//! Host-side bridge. The registry cannot dispatch workers, own a ledger or
//! finish a turn. The same supervisor, control channel and leases span all calls.
use super::*;
use crate::workflow::{
    OutputContract, WorkflowEvent, WorkflowJob, WorkflowOutput, WorkflowRuntime, WorkflowStatus,
};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) struct WorkflowTurn<'a, F> {
    pub runtime: &'a WorkflowRuntime,
    pub config: &'a HeraclitusEngineConfig,
    pub state: &'a mut SharedState,
    pub supervisor: &'a mut SubagentSupervisor,
    pub controls: &'a mut mpsc::UnboundedReceiver<(String, WorkerControlAction)>,
    pub inject_rx: &'a mut Option<mpsc::UnboundedReceiver<WorkInjection>>,
    pub injections: &'a mut InjectionTracker,
    pub leases: &'a WorkspaceLeaseManager,
    pub artifacts: Option<&'a ArtifactStore>,
    pub artifact_arc: Option<Arc<ArtifactStore>>,
    pub recorder: Option<Arc<dyn RawOutputRecorder>>,
    pub scratch: &'a Path,
    pub usage: &'a mut TokenUsage,
    pub calls: &'a mut usize,
    pub started: Instant,
    pub emit: &'a F,
    pub cancel: &'a CancellationToken,
    pub checkpoints: &'a Option<CheckpointStore>,
    pub workspace_review_required: bool,
}

type Failure = (TurnAbortReason, String);
pub(super) fn refresh_workspace(
    state: &mut SharedState,
    root: &Path,
    diff_artifact_id: Option<String>,
) -> Result<String, Failure> {
    Ok(capture_workspace(state, root, diff_artifact_id)?.fingerprint)
}

pub(super) fn capture_workspace(
    state: &mut SharedState,
    root: &Path,
    diff_artifact_id: Option<String>,
) -> Result<WorkspaceCleanlinessSnapshot, Failure> {
    let snapshot = WorkspaceCleanlinessSnapshot::capture(root).map_err(rejected)?;
    let mut patch = ModuleResult::runtime("workflow_workspace");
    patch
        .state_patches
        .push(StatePatch::RecordRouteWorkspaceFingerprint {
            route_id: state.active_route_id.clone(),
            new_fingerprint: snapshot.fingerprint.clone(),
            diff_artifact_id,
        });
    state.apply_module_result(patch).map_err(rejected)?;
    Ok(snapshot)
}
fn rejected(reason: impl ToString) -> Failure {
    (TurnAbortReason::VerificationFailed, reason.to_string())
}
fn exhausted() -> Failure {
    (
        TurnAbortReason::BudgetExhausted,
        "workflow execution budget exhausted".into(),
    )
}
fn interrupted() -> Failure {
    (TurnAbortReason::Interrupted, "workflow interrupted".into())
}

impl<F: Fn(EventMsg)> WorkflowTurn<'_, F> {
    pub async fn execute(&mut self, guidance: Option<&str>) -> Result<(), RunStop> {
        match self.advance(guidance).await {
            Ok(()) => Ok(()),
            Err((reason, message)) => {
                self.supervisor.cancel_all();
                self.supervisor.reclaim_all().await;
                if !self.workspace_review_required && matches!(reason, TurnAbortReason::GoalBlocked | TurnAbortReason::GoalStalled) {
                    // Retain the last accepted stage prefix as Running. Marking
                    // the root Failed would make an unchanged workspace
                    // ineligible for explicit resume.
                    return Err(RunStop::goal(reason, message));
                }
                let mut running: Vec<_> = self
                    .state
                    .workflow_invocations
                    .values()
                    .filter(|c| c.status == WorkflowStatus::Running)
                    .map(|c| (c.depth, c.id.clone()))
                    .collect();
                running.sort();
                for (_, id) in running.into_iter().rev() {
                    if let Err(err) = (WorkflowEvent::Abort {
                        id,
                        reason: message.clone(),
                        // A reviewable stopped root is retried only after explicit
                        // acknowledgement, even if interruption was the trigger.
                        cancelled: reason == TurnAbortReason::Interrupted
                            && !self.workspace_review_required,
                    })
                    .submit(self.state)
                    {
                        (self.emit)(EventMsg::Error { message: err });
                    }
                }
                if reason == TurnAbortReason::BudgetExhausted {
                    self.state.budget.exhaustion_events.push(message.clone());
                }
                if self.workspace_review_required {
                    let observed = observe_for_review(self.leases, self.cancel).await;
                    if let Some(saved) = &mut self.state.workflow_checkpoint {
                        saved.review_root.clone_from(&saved.current_root);
                    }
                    let existing_diff = self
                        .state
                        .active_route()
                        .and_then(|route| route.diff_artifact_ids.last().cloned());
                    let stop = record_workspace_review(
                        self.state,
                        self.artifacts,
                        observed,
                        existing_diff,
                        reason,
                        format!("工作流执行未完成（{message}）。"),
                        self.emit,
                    );
                    return Err(stop);
                }
                let mut failure = ModuleResult::runtime("workflow");
                failure.state_patches.push(StatePatch::AddNegativeMemory {
                    entry: NegativeMemoryEntry {
                        entry_id: format!("neg_{}", Uuid::new_v4().simple()),
                        route_id: self.state.active_route_id.clone(),
                        signature_hash: NoRepeatGuard::signature_for(
                            &self.state.active_route_id,
                            &message,
                        ),
                        failure_kind: format!("workflow_{reason:?}"),
                        reason: message.clone(),
                        artifact_id: None,
                        recorded_at_ms: now_epoch_ms(),
                    },
                });
                if let Err(e) = self.state.apply_module_result(failure) {
                    (self.emit)(EventMsg::Error {
                        message: e.to_string(),
                    });
                }
                (self.emit)(EventMsg::Error { message });
                Err(reason.into())
            }
        }
    }

    async fn advance(&mut self, guidance: Option<&str>) -> Result<(), Failure> {
        let root = if let Some(existing_id) = self
            .state
            .workflow_checkpoint
            .as_ref()
            .and_then(|saved| saved.current_root.clone())
        {
            match self
                .state
                .workflow_invocations
                .get(&existing_id)
                .map(|c| c.status)
            {
                Some(WorkflowStatus::Completed) => return Ok(()),
                Some(WorkflowStatus::Running) => existing_id,
                _ => return Err(rejected("工作流入口不可继续执行。")),
            }
        } else {
            self.runtime
                .start(self.state, &self.config.sandbox_policy)
                .map_err(rejected)?
        };
        loop {
            if self.cancel.is_cancelled() {
                return Err(interrupted());
            }
            if !matches!(
                self.state.budget.effective_mode(),
                openo1_protocol::BudgetMode::Unlimited
            ) && self.remaining_ms() == 0
            {
                return Err(exhausted());
            }
            transition_phase(
                self.state,
                OrchestrationPhase::Delegation,
                "Evaluating ready workflow stages",
                self.emit,
            );
            let (gate, plan) = DelegationGate::evaluate(self.state);
            (self.emit)(EventMsg::GateEvaluated {
                run_id: self.state.run_id.clone(),
                gate_name: gate.gate_name,
                passed: gate.passed,
                score_bps: gate.score_bps,
                reason: gate.reason.clone(),
            });
            if !gate.passed {
                return Err(rejected(gate.reason));
            }
            let active_guidance = self.state.round_guidance.clone();
            let mut jobs = self
                .runtime
                .next_batch(
                    self.state,
                    &root,
                    &plan,
                    active_guidance.as_deref().or(guidance),
                )
                .map_err(rejected)?;
            if jobs.is_empty() {
                return Ok(());
            }
            transition_phase(
                self.state,
                OrchestrationPhase::Execution,
                "Executing workflow stages",
                self.emit,
            );
            self.wave(&mut jobs).await?;
            self.checkpoint_progress();
        }
    }

    fn checkpoint_progress(&mut self) {
        self.state.accumulated_usage = *self.usage;
        self.state.accumulated_tool_calls = *self.calls;
        save_orchestrated_checkpoint(self.checkpoints, self.state, self.injections);
    }

    fn remaining_ms(&self) -> u64 {
        self.state
            .budget
            .budget
            .total_wall_ms_limit
            .saturating_sub(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    async fn wave(&mut self, jobs: &mut [WorkflowJob]) -> Result<(), Failure> {
        // Local checks and summaries are intermediate work. Even a role bound to
        // Verifier cannot spend the reserve for the final independent check.
        let holder = WorkerArchetype::Implementer;
        let count = jobs.len();
        let tokens = (self.state.budget.available_tokens_for(holder) / count as u64).min(24000);
        let calls = (self.state.budget.available_tool_calls_for(holder) / count).min(12);
        if tokens == 0 || calls == 0 {
            return Err(exhausted());
        }
        let mut reserved: Vec<String> = vec![];
        let mut requests = vec![];
        let grant = merge::LeaseGrant::capture(self.config, self.supervisor.work_permissions());
        for job in jobs.iter_mut() {
            let pkt = &mut job.packet;
            pkt.budget_slice.max_tokens = tokens;
            pkt.budget_slice.max_tool_calls = calls;
            let wid = format!("w_{}_{}", pkt.archetype.as_str(), pkt.node_id);
            let reservation_role =
                if crate::BudgetLedger::is_privileged_verifier_pool(pkt.archetype) {
                    holder
                } else {
                    pkt.archetype
                };
            if self
                .state
                .budget
                .reserve(wid.clone(), reservation_role, tokens, calls)
                .is_err()
            {
                for id in reserved {
                    let _ = self.state.budget.release(&id);
                }
                return Err(exhausted());
            }
            reserved.push(wid.clone());
            requests.push(LeaseRequest {
                worker_id: wid,
                route_id: pkt.route_id.clone(),
                writable_paths: pkt.tool_scope.writable_paths.clone(),
                read_only: pkt.tool_scope.read_only_only || !grant.writable,
            });
        }
        let result = match self.leases.acquire_scoped_leases(&requests, grant.allow_git) {
            Ok(leases) => {
                let result = self.execute_leased(jobs, &leases, &grant).await;
                for lease in &leases {
                    self.leases.release_lease(lease);
                }
                result
            }
            Err(err) => Err(rejected(err)),
        };
        for id in reserved {
            if self.state.budget.active_reservations.contains_key(&id) {
                let _ = self.state.budget.release(&id);
            }
        }
        result
    }

    fn nodes(&mut self, jobs: &[WorkflowJob], status: PlanNodeStatus) -> Result<(), Failure> {
        let nodes = jobs
            .iter()
            .map(|job| PlanNode {
                node_id: job.packet.node_id.clone(),
                title: format!("{} / {}", job.role.id, job.stage),
                description: job.packet.objective.clone(),
                depends_on: job.dependencies.clone(),
                assigned_archetype: job.packet.archetype,
                target_paths: job.packet.tool_scope.writable_paths.clone(),
                status,
                artifact_ids: self
                    .state
                    .reports
                    .iter()
                    .filter(|r| r.node_id == job.packet.node_id)
                    .flat_map(|r| r.artifacts.clone())
                    .collect(),
            })
            .collect();
        let mut patch = ModuleResult::runtime("workflow");
        patch.state_patches.push(StatePatch::UpsertPlanNodes {
            route_id: self.state.active_route_id.clone(),
            nodes,
        });
        self.state.apply_module_result(patch).map_err(rejected)?;
        Ok(())
    }

    async fn execute_leased(
        &mut self,
        jobs: &[WorkflowJob],
        leases: &[WorkspaceLease],
        grant: &merge::LeaseGrant,
    ) -> Result<(), Failure> {
        let size = if leases.iter().any(|l| l.serialize_execution) {
            1
        } else {
            leases.len()
        };
        let mut groups = jobs.chunks(size).zip(leases.chunks(size)).peekable();
        while let Some((group, spaces)) = groups.next() {
            if self.cancel.is_cancelled() {
                return Err(interrupted());
            }
            self.nodes(group, PlanNodeStatus::Running)?;
            if let Err(failure) = self.group(group, spaces, grant).await {
                // Snapshots belong to the whole batch. Restoring one here would
                // erase successful earlier jobs and unrelated workspace edits.
                self.workspace_review_required |= !matches!(failure.0,
                    TurnAbortReason::Interrupted | TurnAbortReason::GoalBlocked | TurnAbortReason::GoalStalled)
                    && spaces.iter().any(|lease| lease.serialize_execution);
                if let Err((_, message)) = self.nodes(group, PlanNodeStatus::Failed) {
                    (self.emit)(EventMsg::Error { message });
                }
                if !self.workspace_review_required
                    && let Err((_, message)) = self.refresh(None)
                {
                    (self.emit)(EventMsg::Error { message });
                }
                return Err(failure);
            }
            self.nodes(group, PlanNodeStatus::Completed)?;
            let accepted = self
                .state
                .active_route()
                .map(|route| route.latest_workspace_fingerprint.clone());
            if let Some(saved) = &mut self.state.workflow_checkpoint {
                saved.accepted_workspace_fingerprint = accepted;
            }
            // A serialized writer already changed the shared tree. Persist its
            // output and usage before dispatching the next writer. The final
            // group is saved by advance() after wave() releases reservations.
            if groups.peek().is_some() {
                self.checkpoint_progress();
            }
        }
        Ok(())
    }

    fn refresh(&mut self, diff_artifact_id: Option<String>) -> Result<String, Failure> {
        refresh_workspace(self.state, &self.config.workspace_root, diff_artifact_id)
    }

    async fn group(
        &mut self,
        jobs: &[WorkflowJob],
        leases: &[WorkspaceLease],
        grant: &merge::LeaseGrant,
    ) -> Result<(), Failure> {
        let has_non_worktree_writer = jobs.iter().zip(leases).any(|(job, lease)| {
            !job.packet.tool_scope.read_only_only
                && !matches!(
                    lease.isolation_mode,
                    WorkspaceIsolationMode::GitWorktree { .. }
                )
        });
        let WorkspaceCleanlinessSnapshot {
            fingerprint: before,
            files,
        } = capture_workspace(self.state, &self.config.workspace_root, None)?;
        let pre_group_files =
            (has_non_worktree_writer && self.artifacts.is_some()).then_some(files);
        let mut results =
            BTreeMap::<String, (OutputContract, WorkflowOutput, Option<ModuleResult>)>::new();
        let mut pending = Vec::new();
        for (job, lease) in jobs.iter().zip(leases) {
            let mut spec = build_dispatch_spec(
                Some(lease.worker_id.clone()),
                job.packet.clone(),
                lease,
                self.state,
                self.config,
                self.recorder.clone(),
                self.artifact_arc.clone(),
            );
            if spec.packet.tool_scope.allow_verification_shell {
                spec.verification_shell_policy = Some(Arc::new(VerificationShellPolicy::new(
                    self.scratch.join(&lease.worker_id),
                )));
            }
            spec.phase = match job.role.output {
                OutputContract::Verdict => OrchestrationPhase::Verification,
                OutputContract::Summary => OrchestrationPhase::Synthesis,
                OutputContract::ProblemMap => OrchestrationPhase::Decomposition,
                OutputContract::Report => OrchestrationPhase::Execution,
            };
            self.supervisor
                .dispatch_scoped(spec, job.role.model.as_deref(), job.nested);
        }
        let mut failure = None;
        while self.supervisor.has_active_workers() {
            let event = next_supervisor_or_control_with_inject(
                self.supervisor,
                self.controls,
                self.inject_rx,
                Some(self.state),
                Some(self.injections),
            )
            .await;
            let Some(event) = event else {
                failure.get_or_insert_with(|| rejected("supervisor stopped"));
                break;
            };
            match event {
                event @ (SupervisorEvent::WorkerReportSubmitted { .. }
                | SupervisorEvent::VerificationVerdictSubmitted { .. }
                | SupervisorEvent::ProblemMapSubmitted { .. }) => pending.push(event),
                SupervisorEvent::WorkerCompleted {
                    worker_id,
                    outcome,
                    archetype,
                    ..
                } => {
                    *self.usage += outcome.usage;
                    *self.calls += outcome.tool_calls_count;
                    if let Some(stop) = worker_goal_stop(&outcome) {
                        failure.get_or_insert(stop);
                    } else if !outcome.completed {
                        failure.get_or_insert((
                            outcome.abort_reason.unwrap_or(TurnAbortReason::Error),
                            format!("workflow worker {worker_id} failed"),
                        ));
                    } else if archetype == WorkerArchetype::Synthesizer
                        && let Some(text) = outcome.last_agent_message
                    {
                        let output = WorkflowOutput {
                            summary: text,
                            ..Default::default()
                        };
                        if results
                            .insert(worker_id, (OutputContract::Summary, output, None))
                            .is_some()
                        {
                            failure.get_or_insert_with(|| rejected("duplicate workflow summary"));
                        }
                    }
                }
                SupervisorEvent::WorkerCancelled { worker_id } => {
                    if let Some(snap) = self.supervisor.inspect(&worker_id) {
                        *self.usage += snap.usage;
                        *self.calls += snap.tool_calls_count;
                    }
                    failure.get_or_insert_with(interrupted);
                }
                SupervisorEvent::WatchdogTimeout { worker_id, .. } => {
                    failure.get_or_insert_with(|| {
                        rejected(format!("{worker_id} exceeded watchdog timeout"))
                    });
                }
                other => {
                    if matches!(&other, SupervisorEvent::FileChangesObserved { changes, .. } if !changes.is_empty())
                    {
                        self.workspace_review_required = true;
                    }
                    apply_supervisor_event(
                        other,
                        self.state,
                        &self.config.workspace_root,
                        self.usage,
                        self.calls,
                        self.emit,
                    );
                }
            }
            if failure.is_some() {
                self.supervisor.cancel_all();
            }
        }
        for lease in leases {
            let id = &lease.worker_id;
            commit_worker_budget(self.supervisor, id, id, self.state, self.started);
            self.supervisor.reclaim_resources(id).await;
        }
        if self.cancel.is_cancelled() {
            failure = Some(interrupted());
        }
        if let Some(err) = failure {
            if has_non_worktree_writer {
                self.workspace_review_required |=
                    observe_workspace(self.leases).as_deref() != Some(&before);
            }
            return Err(err);
        }
        let after = capture_workspace(self.state, &self.config.workspace_root, None)
            .inspect_err(|_| self.workspace_review_required |= has_non_worktree_writer)?;
        self.workspace_review_required |= has_non_worktree_writer && before != after.fingerprint;
        for event in pending {
            let (id, contract, value, result) =
                self.check_terminal(event, &before, &after.fingerprint)?;
            if results
                .insert(id.clone(), (contract, value, Some(result)))
                .is_some()
            {
                return Err(rejected(format!("duplicate terminal submission: {id}")));
            }
        }
        // Validate every member against this dispatch, not a similarly named
        // report from an earlier invocation. Keep proposals private until all
        // isolated writes in this group have been published successfully.
        if jobs.len() != leases.len() || results.len() != leases.len() {
            return Err(rejected("missing or unexpected contracted workflow output"));
        }
        let mut proposals = Vec::with_capacity(jobs.len());
        for (job, lease) in jobs.iter().zip(leases) {
            let id = &lease.worker_id;
            let (contract, output, result) = results
                .remove(id)
                .ok_or_else(|| rejected(format!("missing contracted output: {id}")))?;
            let snap = self
                .supervisor
                .inspect(id)
                .ok_or_else(|| rejected("unknown worker"))?;
            if snap.status != crate::boost::supervisor::WorkerStatus::Completed
                || snap.run_id != self.state.run_id
                || snap.route_id != self.state.active_route_id
                || lease.route_id != snap.route_id
                || snap.node_id != job.packet.node_id
                || snap.archetype != job.packet.archetype
                || job.role.archetype != snap.archetype
                || contract != job.role.output
                || output.summary.trim().is_empty()
            {
                return Err(rejected(format!(
                    "worker {id} does not match the contracted stage"
                )));
            }
            proposals.push((job, output, result));
        }
        let group = self
            .runtime
            .prepare_group(self.state, proposals)
            .map_err(rejected)?;
        let snapshot = if let (Some(files), Some(artifacts)) = (pre_group_files, self.artifacts) {
            Some(
                self.state
                    .file_change_ledger
                    .prepare_snapshot_files(
                        &self.config.workspace_root,
                        &files,
                        &after.files,
                        artifacts,
                    )
                    .map_err(rejected)?,
            )
        } else {
            None
        };
        drop(after);
        let mut progress = merge::MergeProgress::new(grant);
        for lease in leases {
            let published = progress
                .publish(
                    self.config,
                    self.leases,
                    lease,
                    self.state,
                    self.artifacts,
                    self.cancel,
                )
                .await;
            self.workspace_review_required |= progress.published;
            if let Err(message) = published {
                return Err(if self.cancel.is_cancelled() {
                    (TurnAbortReason::Interrupted, message)
                } else {
                    rejected(message)
                });
            }
        }
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        group.commit(self.state).map_err(rejected)?;
        if let Some(snapshot) = snapshot {
            snapshot.commit(&mut self.state.file_change_ledger);
        }
        // The next group owns its own write boundary. Do not attribute a
        // successful prior writer's files to a subsequent clean cancellation.
        self.workspace_review_required = false;
        Ok(())
    }

    fn check_terminal(
        &self,
        event: SupervisorEvent,
        before: &str,
        after: &str,
    ) -> Result<(String, OutputContract, WorkflowOutput, ModuleResult), Failure> {
        let (mut result, contract, value) = match event {
            SupervisorEvent::WorkerReportSubmitted {
                worker_id,
                report,
                evidence,
            } => {
                if report.worker_id != worker_id
                    || report.route_id != self.state.active_route_id
                    || !self
                        .supervisor
                        .inspect(&worker_id)
                        .is_some_and(|snap| snap.node_id == report.node_id)
                {
                    return Err(rejected("worker report does not match its dispatch"));
                }
                let mut result = ModuleResult::worker(report.archetype, worker_id);
                let output = WorkflowOutput {
                    summary: report.summary.clone(),
                    remaining_gaps: report.remaining_gaps.clone(),
                    receipt_ids: report.receipt_ids.clone(),
                    evidence_ids: report.evidence_ids.clone(),
                    passed: None,
                };
                result.evidence = evidence;
                result
                    .state_patches
                    .push(StatePatch::RecordWorkerReport { report });
                (result, OutputContract::Report, output)
            }
            SupervisorEvent::VerificationVerdictSubmitted {
                worker_id,
                mut verdict,
                evidence,
            } => {
                if verdict.verifier_id != worker_id
                    || verdict.route_id != self.state.active_route_id
                    || before != after
                    || verdict.verified_workspace_fingerprint != after
                    || !verdict.workspace_remained_clean
                    || self.state.runtime_receipts.values().any(|r| {
                        r.worker_id == worker_id && r.workspace_remained_clean == Some(false)
                    })
                {
                    return Err(rejected(
                        "local verifier did not verify the clean current workspace",
                    ));
                }
                let mut result = ModuleResult::worker(WorkerArchetype::Verifier, worker_id);
                let output = WorkflowOutput {
                    summary: verdict.summary.clone(),
                    remaining_gaps: verdict.blocking_issues.clone(),
                    receipt_ids: verdict.receipt_ids.clone(),
                    evidence_ids: verdict.evidence_ids.clone(),
                    passed: Some(verdict.passed),
                };
                // Local judgements retain full invariant checks but never certify a route.
                verdict.stale = true;
                verdict.stale_reason =
                    Some("workflow-local judgement, not a route verification".into());
                result.evidence = evidence;
                result
                    .state_patches
                    .push(StatePatch::SubmitVerificationVerdict { verdict });
                (result, OutputContract::Verdict, output)
            }
            SupervisorEvent::ProblemMapSubmitted {
                worker_id,
                problem_map,
            } => {
                // A nested planner produces data, not a replacement for the root ProblemMap.
                if problem_map.objectives.is_empty() || problem_map.evidence_needs.is_empty() {
                    return Err(rejected("incomplete local problem map"));
                }
                let result = ModuleResult::worker(WorkerArchetype::Planner, worker_id);
                (
                    result,
                    OutputContract::ProblemMap,
                    WorkflowOutput {
                        summary: serde_json::to_string(&problem_map).map_err(rejected)?,
                        remaining_gaps: problem_map.unknowns,
                        ..Default::default()
                    },
                )
            }
            _ => return Err(rejected("unexpected worker event")),
        };
        let id = result.producer_id.clone();
        let snap = self
            .supervisor
            .inspect(&id)
            .ok_or_else(|| rejected("unregistered worker"))?;
        if result.producer != crate::ModuleProducer::Worker(snap.archetype)
            || value.summary.trim().is_empty()
        {
            return Err(rejected("worker output does not match its contract"));
        }
        result.goal_hash_assertion = Some(self.state.goal.immutable_hash.clone());
        Ok((id, contract, value, result))
    }
}
