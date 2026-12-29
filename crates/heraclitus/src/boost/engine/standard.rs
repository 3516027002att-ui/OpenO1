//! Single-agent execution invariants held across compaction and recovery.
use super::*;
use crate::store::{StandardAppend, StandardDelta};
use openo1_protocol::PermissionTier;

/// The raw index includes transient reasoning. The persisted compaction
/// boundary must instead count only visible items.
pub(super) struct CheckpointCursor {
    meta: CheckpointMeta,
    history_len: usize,
    receipts_len: usize,
    raw_boundary: usize,
    visible_boundary: usize,
}

impl StandardHookState {
    pub(super) fn advance_checkpoint(
        &mut self,
        observation: Option<(u64, String)>,
        step: Option<usize>,
    ) -> String {
        self.seq += 1;
        if let Some(step) = step {
            self.current_step = self.step_offset.saturating_add(step);
        }
        // A write receipt published after the scan invalidates its fingerprint.
        observation
            .filter(|(rev, _)| *rev == self.receipt_revision)
            .map(|(_, fingerprint)| fingerprint)
            .unwrap_or_else(|| "fp_unavailable".to_owned())
    }
}

impl CheckpointTurnHook {
    pub(super) fn stop_summary(&self, reason: TurnAbortReason) -> String {
        match reason {
            TurnAbortReason::Interrupted => "任务已取消，未生成最终答复。".into(),
            TurnAbortReason::GoalBlocked => "目标受阻，仍有待完成的步骤。".into(),
            TurnAbortReason::GoalStalled => "目标尚未完成，已停止重复尝试。".into(),
            TurnAbortReason::MaxTurnsReached => match self.constraints.max_turns {
                Some(limit) => format!("已达到任务设定的 {limit} 轮执行上限，任务尚未完成。"),
                None => "已达到执行轮数上限，任务尚未完成。".into(),
            },
            TurnAbortReason::BudgetExhausted => match self.constraints.budget_mode {
                BudgetMode::OutputTokens(limit) => {
                    format!("已达到任务设定的 {limit} 个输出 Token 上限，任务尚未完成。")
                }
                BudgetMode::TotalTokens(limit) => {
                    format!("输入和输出合计已达到任务设定的 {limit} 个 Token 上限，任务尚未完成。")
                }
                BudgetMode::Unlimited => "任务可用额度已耗尽，尚未完成。".into(),
            },
            TurnAbortReason::VerificationFailed => "任务未通过核验，尚未完成。".into(),
            TurnAbortReason::Denied => "执行所需的操作未获批准，任务已停止。".into(),
            TurnAbortReason::Error => self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .model_error
                .unwrap_or("执行过程中出现错误，任务尚未完成。")
                .to_owned(),
        }
    }

    pub(super) fn steering_target(&self) -> Option<&'static str> {
        matches!(
            self.profile_kind,
            OrchestrationProfileKind::Standard | OrchestrationProfileKind::Workflow
        )
        .then_some("standard_agent")
    }

    pub(super) async fn observe_workspace(&self) -> Option<(u64, String)> {
        let root = self.workspace_root.clone();
        let state = Arc::clone(&self.state);
        let artifacts = self.artifact_store.clone();
        tokio::task::spawn_blocking(move || {
            Self::capture_and_reconcile(&root, &state, artifacts.as_deref())
        })
        .await
        .ok()
        .flatten()
    }

    pub(super) fn mark_pending_injections_delivered(&self, checkpoint_seq: u64) {
        let ids = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut st.pending_delivery_ids)
        };
        if let Some(ref observer) = self.injection_observer {
            for iid in &ids {
                observer(iid, "delivered", Some(checkpoint_seq));
            }
        }
    }

    /// Each delta stores only new exchanges, receipts and affected paths.
    /// The first step after a resume always starts a new base, including
    /// reconciled rollbacks and any tighter permissions. A failed publication
    /// leaves the previous pointer intact and forces a fresh base next time.
    /// Returns `true` when the checkpoint was persisted (or no store is configured).
    pub(super) async fn persist_step(&self, step: usize) -> bool {
        let Some(store) = &self.checkpoint_store else {
            self.observe_workspace().await;
            return true;
        };
        let mut cursor = self.checkpoint_cursor.lock().await;
        let previous = cursor
            .take()
            .filter(|_| !(step >= 32 && step.is_power_of_two()));
        let Some(previous) = previous else {
            let (ckpt, meta) = self.persist_with_meta(Some(step), false, None, None).await;
            if let Some(meta) = meta {
                let history = self.history.lock().await;
                *cursor = Some(CheckpointCursor {
                    meta,
                    history_len: history.items().len(),
                    receipts_len: ckpt.receipts.len(),
                    raw_boundary: history
                        .compaction_view()
                        .map_or(0, |view| view.compacted_through_idx),
                    visible_boundary: ckpt
                        .context
                        .compaction
                        .map_or(0, |view| view.compacted_through_idx),
                });
                return true;
            }
            return false;
        };
        let (items, history_len, raw_boundary, visible_boundary) = {
            let history = self.history.lock().await;
            let log = history.items();
            let visible = |item: &&ResponseItem| !matches!(item, ResponseItem::Reasoning { .. });
            let items = log[previous.history_len..]
                .iter()
                .filter(visible)
                .cloned()
                .collect();
            let end = history
                .compaction_view()
                .map_or(0, |view| view.compacted_through_idx);
            let boundary = if end >= previous.raw_boundary {
                previous.visible_boundary
                    + log[previous.raw_boundary..end]
                        .iter()
                        .filter(visible)
                        .count()
            } else {
                log[..end].iter().filter(visible).count()
            };
            (items, log.len(), end, boundary)
        };

        let observation = self.observe_workspace().await;
        let goal_plan = if self.plan_changed.swap(false, std::sync::atomic::Ordering::Relaxed) {
            self.plan_state.lock().await.clone()
        } else { None };
        let (delta, receipts_len) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let workspace_fingerprint = st.advance_checkpoint(observation, Some(step));
            let mut changed = WorkFileChangeLedger::new(self.run_id.clone());
            let mut removed = Vec::new();
            for path in std::mem::take(&mut st.changed_paths) {
                if let Some(entry) = st.file_change_ledger.entries.get(&path) {
                    changed.entries.insert(path, entry.clone());
                } else {
                    removed.push(path);
                }
            }
            let delta = StandardDelta {
                run_id: self.run_id.clone(),
                seq: st.seq,
                previous_seq: previous.meta.seq,
                previous_sha256: previous.meta.payload_sha256,
                file_change_ledger: changed,
                removed,
                append: StandardAppend {
                    goal_plan,
                    items,
                    compacted_through: (visible_boundary > 0).then_some(visible_boundary),
                    receipts: st.receipts[previous.receipts_len..].to_vec(),
                    consumed_injection_ids: st.pending_delivery_ids.clone(),
                    usage: st.usage,
                    tool_calls_count: st.tool_calls_count,
                    step: st.current_step,
                    workspace_fingerprint,
                    saved_at_ms: now_epoch_ms(),
                },
            };
            (delta, st.receipts.len())
        };
        match with_disk_io(|| store.save(&self.run_id, delta.seq, &delta)) {
            Ok(meta) => {
                self.mark_pending_injections_delivered(meta.seq);
                *cursor = Some(CheckpointCursor {
                    meta,
                    history_len,
                    receipts_len,
                    raw_boundary,
                    visible_boundary,
                });
                true
            }
            Err(err) => {
                tracing::warn!(run_id = %self.run_id, seq = delta.seq, %err, "checkpoint write failed");
                false
            }
        }
    }
}

/// Only the compacted prefix needs restoring. Keep indices into the append-only
/// history, never a second copy of the task or an ever-growing series of reminders.
#[derive(Default)]
pub(super) struct CompactedInstructions {
    through: usize,
    indices: Vec<usize>,
}

impl CompactedInstructions {
    pub(super) fn restore(&mut self, history: &ContextManager, input: &mut Vec<ResponseItem>) {
        let Some(view) = history.compaction_view() else {
            return;
        };
        let items = history.items();
        let end = view.compacted_through_idx.min(items.len());
        if end < self.through {
            *self = Self::default();
        }
        for (i, item) in items[self.through..end].iter().enumerate() {
            // Older checkpoints tagged steering messages as Developer.
            if matches!(
                item,
                ResponseItem::Message {
                    role: Role::User | Role::Developer,
                    ..
                }
            ) {
                self.indices.push(self.through + i);
            }
        }
        self.through = end;
        input.splice(0..0, self.indices.iter().map(|&i| items[i].clone()));
    }
}

impl StandardConstraints {
    pub(super) fn resolve(
        config: &HeraclitusEngineConfig,
        saved: Option<Self>,
        prior_receipts: usize,
    ) -> Self {
        let mut limits = Self {
            max_turns: config.max_turns_override,
            budget_mode: config.budget.effective_mode(),
            capabilities: config.capability_policy.clone(),
            sandbox: config.sandbox_policy.clone(),
            approval: config.approval_policy,
            // Legacy checkpoints without a saved policy cannot establish
            // the scope in which an archived output was produced.
            output_access_start: prior_receipts,
        };
        let prior_scope = saved.as_ref().map(|s| {
            (
                s.capabilities.clone(),
                s.sandbox.clone(),
                s.approval,
                s.output_access_start,
            )
        });
        if let Some(saved) = saved {
            limits.max_turns = saved.max_turns.into_iter().chain(limits.max_turns).min();
            limits.budget_mode = saved.budget_mode;
            limits.capabilities.intersect(saved.capabilities);
            limits.approval = intersect_approval(
                (&limits.sandbox, limits.approval),
                (&saved.sandbox, saved.approval),
            );
            limits.sandbox = intersect_sandbox(limits.sandbox, saved.sandbox);
        }
        if matches!(limits.sandbox, SandboxPolicy::ReadOnly)
            || limits.capabilities.permission_tier == PermissionTier::ReadOnly
        {
            limits.sandbox = SandboxPolicy::ReadOnly;
            limits.capabilities.permission_tier = PermissionTier::ReadOnly;
            limits.capabilities.allow_workspace_write = false;
            limits.capabilities.allow_web_write = false;
            limits.capabilities.allow_browser_interact = false;
            limits.capabilities.allow_computer_use = false;
        }
        if config.work_project {
            if matches!(limits.sandbox, SandboxPolicy::WorkspaceWrite { .. })
                && limits.capabilities.permission_tier == PermissionTier::FullAccess
            {
                limits.capabilities.permission_tier = PermissionTier::Restricted;
            }
            limits.capabilities = work_project_policy(limits.capabilities, None);
            limits.sandbox =
                intersect_sandbox(limits.sandbox, limits.capabilities.to_sandbox_policy());
        }
        if let Some((capabilities, sandbox, approval, start)) = prior_scope
            && capabilities == limits.capabilities
            && sandbox == limits.sandbox
            && approval == limits.approval
        {
            limits.output_access_start = start;
        }
        limits
    }
}

fn intersect_sandbox(current: SandboxPolicy, saved: SandboxPolicy) -> SandboxPolicy {
    use SandboxPolicy::*;
    match (current, saved) {
        (ReadOnly, _) | (_, ReadOnly) => ReadOnly,
        (DangerFullAccess, other) | (other, DangerFullAccess) => other,
        (
            WorkspaceWrite {
                mut writable_roots,
                network_access,
            },
            WorkspaceWrite {
                writable_roots: old,
                network_access: previous,
            },
        ) => {
            writable_roots.retain(|root| old.contains(root));
            WorkspaceWrite {
                writable_roots,
                network_access: network_access && previous,
            }
        }
    }
}

fn intersect_approval(
    current: (&SandboxPolicy, ApprovalPolicy),
    saved: (&SandboxPolicy, ApprovalPolicy),
) -> ApprovalPolicy {
    use ApprovalPolicy::*;
    // Never in a read-only sandbox forbids unsafe commands outright. Never in
    // a full-access sandbox is automatic approval and cannot relax a request.
    if [current, saved]
        .iter()
        .any(|(sandbox, approval)| matches!(sandbox, SandboxPolicy::ReadOnly) && *approval == Never)
    {
        return Never;
    }
    match (current.1, saved.1) {
        (UnlessTrusted, _) | (_, UnlessTrusted) => UnlessTrusted,
        (OnRequest, _) | (_, OnRequest) => OnRequest,
        (OnFailure, _) | (_, OnFailure) => OnFailure,
        _ => Never,
    }
}
