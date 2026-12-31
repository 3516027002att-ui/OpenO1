//! Resume keeps one decoded checkpoint. Only an exact, verified rollback
//! receipt may explain a change without an explicit drift override.
use super::*;
use crate::boost::workspace_lease::check_plain_path;
use std::collections::BTreeSet;

/// Explicit acknowledgement of the exact persisted Diff. This never grants
/// permission to ignore subsequent workspace drift or rollback conflicts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewedCheckpoint {
    pub work_id: String,
    pub seq: u64,
    pub sha256: String,
}

impl ReviewedCheckpoint {
    pub(super) fn check(
        review: Option<&Self>,
        meta: &CheckpointMeta,
        required: bool,
    ) -> Result<(), ResumeError> {
        match review {
            None if required => Err(ResumeError::WorkspaceReviewRequired),
            Some(r)
                if r.work_id != meta.run_id
                    || r.seq != meta.seq
                    || r.sha256 != meta.payload_sha256 =>
            {
                Err(ResumeError::CheckpointChanged)
            }
            _ => Ok(()),
        }
    }
}

/// Trusted metadata read by the runtime under its per-Work reservation.
/// A crash can leave a newer checkpoint on disk than the SQLite projection.
#[derive(Debug, Default)]
pub struct CheckpointBinding {
    pub seq: u64,
    pub sha256: Option<String>,
    pub rolled_back: Vec<String>,
}

impl CheckpointBinding {
    pub fn check_identity(&self, meta: &CheckpointMeta) -> Result<(), ResumeError> {
        if self.seq > meta.seq
            || (self.seq == meta.seq
                && self
                    .sha256
                    .as_ref()
                    .is_some_and(|sha| sha != &meta.payload_sha256))
        {
            return Err(ResumeError::CheckpointChanged);
        }
        Ok(())
    }
}

/// A verified checkpoint can identify a legacy independent workflow before
/// touching its workspace. Move it into preflight rather than loading twice.
pub struct ResumeCheckpoint {
    meta: CheckpointMeta,
    checkpoint: WorkCheckpoint,
    workflow: Option<Arc<crate::WorkflowRuntime>>,
    tier: WorkExecutionTier,
}

impl ResumeCheckpoint {
    pub fn load(
        runtime_dir: &Path,
        run_id: &str,
        tier: WorkExecutionTier,
        binding: &CheckpointBinding,
    ) -> Result<Self, ResumeError> {
        let store = CheckpointStore::for_read(runtime_dir.join("checkpoints"));
        let (meta, mut checkpoint) = store.load_verified_work_checkpoint(run_id)?;
        binding.check_identity(&meta)?;
        let swarm = match &checkpoint {
            WorkCheckpoint::Standard(saved) => {
                if saved.profile_kind == OrchestrationProfileKind::Swarm {
                    return Err(ResumeError::CheckpointChanged);
                }
                false
            }
            WorkCheckpoint::Orchestrated(state) => {
                if (state.is_swarm() && (state.workflow_checkpoint.is_some() || state.boost.is_some()))
                    || (!state.is_swarm() && state.swarm.is_some())
                {
                    return Err(ResumeError::CheckpointChanged);
                }
                state.is_swarm()
            }
        };
        if tier != WorkExecutionTier::Auto && (tier == WorkExecutionTier::Swarm) != swarm {
            return Err(ResumeError::CheckpointChanged);
        }
        checkpoint.prepare_resume(tier);
        if checkpoint.is_completed() {
            return Err(ResumeError::AlreadyCompleted {
                run_id: run_id.to_owned(),
            });
        }
        let workflow = checkpoint.resume_workflow()?;
        Ok(Self { meta, checkpoint, workflow, tier })
    }

    pub fn is_workflow(&self) -> bool {
        self.workflow.is_some()
    }

    pub fn profile(&self) -> OrchestrationProfileKind {
        match &self.checkpoint {
            WorkCheckpoint::Standard(saved) => saved.profile_kind,
            WorkCheckpoint::Orchestrated(state) => state.profile.kind,
        }
    }
}

/// Created only after the entire checkpoint, sandbox and workspace pass
/// preflight. The runtime moves this into the Work task without cloning history.
pub struct PreparedWorkResume {
    meta: CheckpointMeta,
    checkpoint: WorkCheckpoint,
    workflow: Option<Arc<crate::WorkflowRuntime>>,
    tier: WorkExecutionTier,
    root: PathBuf,
    fingerprint: String,
    rolled_back: Vec<String>,
    options: ResumeOptions,
}

impl PreparedWorkResume {
    /// The verified checkpoint is authoritative even when a workflow used
    /// the Standard profile for its original request.
    pub fn is_standard(&self) -> bool {
        matches!(&self.checkpoint, WorkCheckpoint::Standard(_))
    }

    pub fn consumed_injection_ids(&self) -> &[String] {
        match &self.checkpoint {
            WorkCheckpoint::Standard(ckpt) => &ckpt.consumed_injection_ids,
            WorkCheckpoint::Orchestrated(state) => &state.consumed_injection_ids,
        }
    }

    pub fn checkpoint_seq(&self) -> u64 {
        self.meta.seq
    }

    pub fn is_boost(&self) -> bool {
        match &self.checkpoint {
            WorkCheckpoint::Standard(ckpt) => ckpt.profile_kind == OrchestrationProfileKind::Boost,
            WorkCheckpoint::Orchestrated(state) => state.is_boost(),
        }
    }

    pub fn boost_specialist(&self) -> Option<WorkerArchetype> {
        match &self.checkpoint {
            WorkCheckpoint::Orchestrated(state) if state.is_boost() => {
                BoostRoute::from_goal(&state.goal).specialist()
            }
            _ => None,
        }
    }

    pub fn needs_planning(&self) -> bool {
        matches!(&self.checkpoint, WorkCheckpoint::Orchestrated(state)
            if !state.is_boost() && !DecompositionGate::evaluate(state).passed)
    }

    pub fn prepare(
        runtime_dir: &Path,
        run_id: &str,
        config: &HeraclitusEngineConfig,
        binding: CheckpointBinding,
        options: ResumeOptions,
    ) -> Result<Self, ResumeError> {
        let saved = ResumeCheckpoint::load(runtime_dir, run_id, config.execution_tier, &binding)?;
        Self::prepare_loaded(saved, config, binding, options)
    }

    pub fn prepare_loaded(
        saved: ResumeCheckpoint,
        config: &HeraclitusEngineConfig,
        binding: CheckpointBinding,
        options: ResumeOptions,
    ) -> Result<Self, ResumeError> {
        let ResumeCheckpoint { meta, mut checkpoint, workflow, tier } = saved;
        binding.check_identity(&meta)?;
        let rolled_back = if binding.seq == meta.seq && binding.sha256.is_some() {
            binding.rolled_back
        } else {
            Vec::new()
        };
        if let WorkCheckpoint::Orchestrated(state) = &mut checkpoint
            && state.profile.kind == OrchestrationProfileKind::Boost
            && workflow.is_none()
            && state.boost.is_none()
        {
            // Older single-specialist checkpoints may contain a truncated
            // planner objective. Keep their immutable goal, never its branch.
            let fingerprint = state
                .active_route()
                .ok_or(ResumeError::CheckpointChanged)?
                .latest_workspace_fingerprint
                .clone();
            let mut session = crate::state::BoostSession::new(
                &state.goal,
                "从旧版 Boost 检查点恢复，按完整任务重新核验。".into(),
                String::new(),
                fingerprint,
            );
            session.legacy_prompt = true;
            state.boost = Some(Box::new(session));
            state.problem_map = None;
            specialist::request_revision(
                state,
                "旧版检查点未保存专员对话，请先核对现场与原始要求。",
            );
        }
        let mut prepared = Self {
            meta,
            checkpoint,
            workflow,
            tier,
            root: config.workspace_root.clone(),
            fingerprint: String::new(),
            rolled_back,
            options,
        };
        prepared.check_config(config)?;
        let required = matches!(&prepared.checkpoint, WorkCheckpoint::Orchestrated(state)
            if state.workspace_review_required
            || state.workflow_checkpoint.as_deref().is_some_and(|wf| wf.review_root.is_some()));
        ReviewedCheckpoint::check(
            prepared.options.reviewed_checkpoint.as_ref(),
            &prepared.meta,
            required,
        )?;
        let snapshot = WorkspaceCleanlinessSnapshot::capture_verified(&prepared.root)?;
        prepared.fingerprint = snapshot.fingerprint.clone();
        prepared.check_workspace(snapshot)?;
        Ok(prepared)
    }

    fn check_config(&self, config: &HeraclitusEngineConfig) -> Result<(), ResumeError> {
        if self.tier != config.execution_tier
            || self.root != config.workspace_root
            || (!config.allows_swarm()
                && matches!(&self.checkpoint, WorkCheckpoint::Orchestrated(state) if state.is_swarm()))
        {
            return Err(ResumeError::CheckpointChanged);
        }
        // A Work can request less than its project allows. Compare the
        // workflow against the exact policy that resume_inner will install.
        // The original workflow sandbox must still match in every field.
        if config.work_project
            && let WorkCheckpoint::Orchestrated(state) = &self.checkpoint
            && state.workflow_checkpoint.is_some()
            && let Some(saved) = &state.work_project_policy
        {
            if config.sandbox_policy != config.capability_policy.to_sandbox_policy() {
                return Err(ResumeError::CheckpointChanged);
            }
            let policy = work_project_policy(config.capability_policy.clone(), Some(saved));
            self.checkpoint
                .check_workflow_sandbox(&policy.to_sandbox_policy())?;
        } else {
            self.checkpoint
                .check_workflow_sandbox(&config.sandbox_policy)?;
        }
        if let Some(requested) = config.workflow.as_deref()
            && Some(requested) != self.workflow.as_deref()
        {
            return Err(ResumeError::InvalidWorkflow {
                reason: "续跑时不能替换原工作流，也不能将普通任务转换为工作流。".into(),
            });
        }
        Ok(())
    }

    fn check_workspace(
        &self,
        mut snapshot: WorkspaceCleanlinessSnapshot,
    ) -> Result<(), ResumeError> {
        let original = self
            .checkpoint
            .workspace_fingerprint()
            .ok_or(ResumeError::CheckpointChanged)?;
        let drift = || ResumeError::WorkspaceFingerprintDrift {
            checkpoint_fp: original.to_owned(),
            current_fp: self.fingerprint.clone(),
        };
        // Even a user who accepted drift did not approve changes made after
        // preflight. The second scan must agree with the first.
        if snapshot.fingerprint != self.fingerprint {
            return Err(ResumeError::WorkspaceFingerprintDrift {
                checkpoint_fp: self.fingerprint.clone(),
                current_fp: snapshot.fingerprint,
            });
        }
        let ledger = self.checkpoint.file_change_ledger();
        let mut seen = BTreeSet::new();
        let mut ignored_rollback = false;
        for path in &self.rolled_back {
            let entry = ledger
                .entries
                .get(path)
                .ok_or(ResumeError::CheckpointChanged)?;
            if !seen.insert(path)
                || ledger.work_id != self.meta.run_id
                || entry.rel_path != *path
                || !entry.can_rollback()
            {
                return Err(ResumeError::CheckpointChanged);
            }
            // A missing file and a path skipped because it is a link are
            // different states. Check every ancestor before accepting absence.
            let exists = check_plain_path(&self.root, path)
                .map_err(|_| drift())?
                .is_some();
            if exists != entry.before_sha256.is_some() {
                return Err(drift());
            }
            // Excluded files never contributed to the original fingerprint.
            // Verify their bytes on both preflight and admission, without
            // inserting a synthetic after-image into the snapshot.
            if !WorkspaceCleanlinessSnapshot::includes_path(path) {
                let current = exists
                    .then(|| openo1_tools::sha256_file_streaming(&self.root.join(path)))
                    .transpose()
                    .map_err(|_| drift())?;
                if current != entry.before_sha256 || snapshot.files.contains_key(path) {
                    return Err(drift());
                }
                ignored_rollback = true;
                continue;
            }
            if snapshot.files.get(path) != entry.before_sha256.as_ref() {
                return Err(drift());
            }
            match &entry.after_sha256 {
                Some(after) => {
                    snapshot.files.insert(path.clone(), after.clone());
                }
                None => {
                    snapshot.files.remove(path);
                }
            }
        }
        let explained = if self.rolled_back.is_empty() {
            self.fingerprint == original
        } else {
            WorkspaceCleanlinessSnapshot::fingerprint_files(&snapshot.files) == original
        };
        if !explained && !self.options.allow_workspace_drift {
            return Err(drift());
        }
        if (!self.rolled_back.is_empty() || self.fingerprint != original)
            && let WorkCheckpoint::Orchestrated(state) = &self.checkpoint
            && let Some(saved) = state.workflow_checkpoint.as_deref()
            && let Some(root) = &saved.current_root
            // A matching fingerprint cannot certify outputs that may have
            // depended on a rolled-back file outside the scanned directories.
            && (ignored_rollback
                || saved.accepted_workspace_fingerprint.as_ref() != Some(&self.fingerprint))
        {
            // restore() verified the parent chain and iteration numbers.
            // Include nested invocations whose parent hasn't returned yet.
            let reuses_outputs = state.workflow_invocations.values().any(|call| {
                if !call.steps.iter().any(|s| s.output.is_some()) {
                    return false;
                }
                let mut parent = call;
                while let Some(id) = &parent.parent_id {
                    let Some(next) = state.workflow_invocations.get(id) else {
                        return true;
                    };
                    parent = next;
                }
                &parent.id == root
            });
            if reuses_outputs {
                return Err(ResumeError::InvalidWorkflow {
                    reason: "工作区与已完成阶段的产物不符，无法安全跳过这些阶段。请核对工作区或新建任务。".into(),
                });
            }
        }
        Ok(())
    }

    fn recheck(&self, store: &CheckpointStore) -> Result<(), ResumeError> {
        self.check_workspace(WorkspaceCleanlinessSnapshot::capture_verified(&self.root)?)?;
        if !store.verify_current(&self.meta)? {
            return Err(ResumeError::CheckpointChanged);
        }
        Ok(())
    }

    fn reconcile(&mut self) -> Result<(), ResumeError> {
        let ledger = match &mut self.checkpoint {
            WorkCheckpoint::Standard(c) => &mut c.file_change_ledger,
            WorkCheckpoint::Orchestrated(c) => &mut c.file_change_ledger,
        };
        if !self.rolled_back.is_empty() {
            for path in &self.rolled_back {
                ledger.entries.remove(path);
            }
            // No path text from disk is inserted into model instructions.
            let note = format!(
                "用户已人工回滚本任务的 {} 个文件。旧回执仅供参考，请重新读取现场，保留用户已撤销的修改，除非用户明确要求重新应用。",
                self.rolled_back.len()
            );
            self.options.inject_guidance = Some(match self.options.inject_guidance.take() {
                Some(text) => format!("{note}\n{text}"),
                None => note,
            });
        }
        if let WorkCheckpoint::Orchestrated(state) = &mut self.checkpoint
            && state
                .active_route()
                .is_some_and(|r| r.latest_workspace_fingerprint != self.fingerprint)
        {
            let mut update = ModuleResult::runtime("resume_drift_reconciler");
            update
                .state_patches
                .push(StatePatch::RecordRouteWorkspaceFingerprint {
                    route_id: state.active_route_id.clone(),
                    new_fingerprint: self.fingerprint.clone(),
                    diff_artifact_id: None,
                });
            branches::invalidate_current_nodes(state, &mut update);
            if state.is_boost() {
                specialist::request_revision(state, "工作区已发生变化，请重新读取现场并核验。");
            }
            state
                .apply_module_result(update)
                .map_err(|_| ResumeError::CheckpointChanged)?;
        }
        Ok(())
    }
}

pub(super) enum ResumeSource {
    Disk {
        run_id: String,
        options: ResumeOptions,
    },
    Preflight(PreparedWorkResume),
}

impl HeraclitusEngine {
    pub async fn resume_prepared(
        &self,
        prepared: PreparedWorkResume,
        event_tx: mpsc::UnboundedSender<Event>,
        worker_control_rx: mpsc::UnboundedReceiver<(String, WorkerControlAction)>,
        inject_rx: Option<mpsc::UnboundedReceiver<WorkInjection>>,
        cancel: CancellationToken,
    ) -> Result<HeraclitusRunOutcome, ResumeError> {
        self.resume_inner(
            ResumeSource::Preflight(prepared),
            event_tx,
            worker_control_rx,
            inject_rx,
            cancel,
        )
        .await
    }

    pub(super) async fn resume_inner(
        &self,
        source: ResumeSource,
        event_tx: mpsc::UnboundedSender<Event>,
        worker_control_rx: mpsc::UnboundedReceiver<(String, WorkerControlAction)>,
        inject_rx: Option<mpsc::UnboundedReceiver<WorkInjection>>,
        cancel: CancellationToken,
    ) -> Result<HeraclitusRunOutcome, ResumeError> {
        let run_id = match &source {
            ResumeSource::Disk { run_id, .. } => run_id,
            ResumeSource::Preflight(p) => &p.meta.run_id,
        }
        .clone();
        let (runtime_dir, artifact_dir, checkpoint_dir, scratch_dir) = self.runtime_paths(&run_id);
        let config = self.config.clone();
        let guard = self
            .coordinator
            .acquire(
                ConcurrencyDomain::WorkspaceGlobal {
                    workdir: config.workspace_root.clone(),
                },
                ResourcePriority::Interactive,
            )
            .await;
        let (prepared, checkpoint_store) = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let store = CheckpointStore::new(runtime_dir.join("checkpoints"))?;
            let mut prepared = match source {
                ResumeSource::Disk { run_id, options } => PreparedWorkResume::prepare(
                    &runtime_dir,
                    &run_id,
                    &config,
                    CheckpointBinding::default(),
                    options,
                )?,
                ResumeSource::Preflight(p) => {
                    p.check_config(&config)?;
                    p.recheck(&store)?;
                    p
                }
            };
            prepared.reconcile()?;
            Ok::<_, ResumeError>((prepared, store))
        })
        .await
        .map_err(std::io::Error::other)??;
        let PreparedWorkResume {
            checkpoint: loaded,
            workflow,
            options,
            ..
        } = prepared;
        std::fs::create_dir_all(&scratch_dir)?;
        let artifact_store = self.resolve_artifact_store(&artifact_dir);
        let _ = event_tx.send(Event {
            id: run_id.clone(),
            msg: EventMsg::TurnStarted {
                turn_id: run_id.clone(),
            },
        });

        match loaded {
            WorkCheckpoint::Standard(ckpt) => {
                if ckpt.profile_kind == OrchestrationProfileKind::Boost {
                    specialist::emit_solo(&event_tx, &run_id, "从上次直接执行的检查点继续。");
                }
                let _ = event_tx.send(Event {
                    id: run_id.clone(),
                    msg: EventMsg::OrchestrationPhaseChanged {
                        run_id: run_id.clone(),
                        from_phase: OrchestrationPhase::Intake.as_str().to_string(),
                        to_phase: OrchestrationPhase::FastPath.as_str().to_string(),
                        reason: format!(
                            "Resuming Standard work from checkpoint seq={} step={}",
                            ckpt.seq, ckpt.step
                        ),
                    },
                });
                let mut resume_items = Vec::new();
                if ckpt.context.items.is_empty() {
                    resume_items.push(UserInputItem::text(ckpt.prompt.clone()));
                }
                if let Some(guidance) = options.inject_guidance {
                    resume_items.push(UserInputItem::text(guidance));
                }
                let history = ckpt.context.into_verified_turn_history();
                Ok(self
                    .run_standard_loop(
                        ckpt.run_id,
                        ckpt.prompt,
                        resume_items,
                        ckpt.profile_kind,
                        ckpt.constraints,
                        ckpt.goal_plan,
                        history,
                        ckpt.step,
                        ckpt.seq,
                        ckpt.usage,
                        ckpt.tool_calls_count,
                        ckpt.receipts,
                        ckpt.consumed_injection_ids,
                        ckpt.file_change_ledger,
                        artifact_dir,
                        checkpoint_dir,
                        artifact_store,
                        Some(checkpoint_store),
                        event_tx,
                        inject_rx,
                        cancel,
                    )
                    .await)
            }
            WorkCheckpoint::Orchestrated(mut state) => {
                // Release any stale in-flight budget reservations left behind by an abrupt crash.
                state.budget.active_reservations.clear();

                state.workspace_review_required = false;
                if state.is_swarm() {
                    // The first checkpoint can precede the first published board.
                    state.swarm.get_or_insert_with(Default::default);
                }
                crate::WorkflowCheckpoint::reactivate(&mut state);
                let mut resumed = self.clone();
                resumed.config.workflow = workflow;
                if resumed.config.work_project {
                    let policy = work_project_policy(
                        resumed.config.capability_policy.clone(),
                        state.work_project_policy.as_ref(),
                    );
                    resumed.config.sandbox_policy = policy.to_sandbox_policy();
                    resumed.config.approval_policy = policy.to_approval_policy();
                    resumed.config.capability_policy = policy.clone();
                    state.work_project_policy = Some(policy);
                }

                if let Some(guidance) = options
                    .inject_guidance
                    .filter(|text| !text.trim().is_empty())
                {
                    if state.is_boost() {
                        if let Some(session) = &mut state.boost {
                            session.steering.push(guidance);
                        }
                    } else {
                        branches::apply_resume_guidance(&mut state, &guidance)?;
                        state.round_guidance = match state.round_guidance.take() {
                            Some(prev) => Some(format!("{prev}\n{guidance}")),
                            None => Some(guidance),
                        };
                    }
                }

                if let Some(max_turns) = self.config.max_turns_override {
                    state.profile.default_worker_step_limit = max_turns.max(1);
                }
                if resumed.config.workflow.is_some()
                    || crate::gates::uses_branch_plan(&state)
                {
                    state.profile.max_parallel_workers =
                        resumed.effective_concurrency_gate().limit();
                }

                if state.is_boost() {
                    specialist::prepare_resume(&mut state);
                }
                let skip_decomposition =
                    state.is_boost() || DecompositionGate::evaluate(&state).passed;
                Ok(resumed
                    .run_orchestrated_loop(
                        *state,
                        skip_decomposition,
                        artifact_dir,
                        checkpoint_dir,
                        scratch_dir,
                        artifact_store,
                        Some(checkpoint_store),
                        event_tx,
                        worker_control_rx,
                        inject_rx,
                        cancel,
                    )
                    .await)
            }
        }
    }
}
