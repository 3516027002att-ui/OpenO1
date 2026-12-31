//! Work mutations share a Work-scoped lock, including across row selection.
//! Only a manual retry of an unconfirmed, identical change reuses its key.

use super::receipts::Submission;
use std::collections::HashMap;
use std::sync::Arc;

use super::{Request, WorkTicket};
use crate::api::ApiError;
use crate::api::dto::{
    ResumeWorkRequest, RollbackWorkRequest, WorkRecord, WorkResponse, WorkRollbackOutcome,
    WorkStatus,
};
use crate::app::replay::{Replay, Review, Scope, uncertain};
use crate::app::state::{DaemonIdentity, PendingWrite};
use crate::app::{AppState, ConnPhase, UiHint, apply};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Cancel,
    Resume(ResumeWorkRequest),
}

impl Change {
    fn allowed(&self, status: WorkStatus) -> bool {
        match self {
            Self::Cancel => !matches!(
                status,
                WorkStatus::Completed | WorkStatus::Failed | WorkStatus::Cancelled
            ),
            Self::Resume(req) => {
                !req.allow_workspace_drift
                    && matches!(
                        status,
                        WorkStatus::Paused | WorkStatus::InterruptedResumable
                    )
            }
        }
    }

    fn accepted(&self, work: &WorkRecord) -> bool {
        match self {
            Self::Cancel => {
                matches!(
                    work.status,
                    WorkStatus::Cancelled | WorkStatus::Completed | WorkStatus::Failed
                ) || (matches!(
                    work.status,
                    WorkStatus::Paused | WorkStatus::InterruptedResumable
                ) && work.needs_review())
            }
            Self::Resume(_) => work.status == WorkStatus::Running,
        }
    }
}

#[derive(Debug, Clone)]
struct Retry {
    replay: Replay,
    change: Change,
    key: String,
}

#[derive(Debug, Clone, Default)]
pub struct Writes {
    // Replacing an SSE reader must not unlock a still pending POST.
    active: HashMap<String, (PendingWrite, DaemonIdentity)>,
    // A late callback can supersede a recovery list even for an unselected Work.
    pub(crate) revision: u64,
    // Stream recovery cannot cancel an admitted filesystem operation.
    rollbacks: HashMap<String, PendingWrite>,
    retries: HashMap<String, Retry>,
}

pub struct Write {
    ticket: WorkTicket,
    operation: PendingWrite,
    submission: Option<Arc<Submission>>,
    previous: Option<Retry>,
    id: String,
    project: Option<String>,
    parent: Option<String>,
    pub key: String,
}

impl AppState {
    /// A sidebar preference can be changed without selecting the Work or
    /// fetching its full result. Share the per-Work write lock across views.
    pub(crate) fn begin_work_pin(&mut self, id: &str, pinned: bool) -> Option<PendingWrite> {
        if !self.works.list.iter().any(|w| w.id == id && w.pinned != pinned && self.work_in_scope(w)) {
            return None;
        }
        self.begin_work_control(id)
    }

    /// Pin and permission mutations can both start outside the inspector.
    /// Keep the physical lock until the worker returns, even after navigation.
    pub(crate) fn begin_work_control(&mut self, id: &str) -> Option<PendingWrite> {
        if self.is_preview() || self.conn.phase != ConnPhase::Ready
            || self.conn.resync_pending.is_some() || self.conn.epoch_changed()
            || id.trim().is_empty() || self.work_busy(id)
        {
            return None;
        }
        let pending = PendingWrite {
            operation: self.next_operation(),
            stream: self.conn.stream_generation,
            resync: self.conn.resync_generation,
        };
        let daemon = DaemonIdentity::capture(self);
        self.works.writes.active.insert(id.to_owned(), (pending, daemon));
        Some(pending)
    }

    pub(crate) fn finish_work_control(&mut self, id: &str, pending: PendingWrite) -> bool {
        let Some((operation, daemon)) = self.works.writes.active.get(id) else {
            return false;
        };
        if *operation != pending {
            return false;
        }
        let same = daemon.same_daemon(self);
        self.works.writes.active.remove(id);
        if !same {
            return false;
        }
        if !pending.current(&self.conn) || self.conn.phase != ConnPhase::Ready
            || self.conn.resync_pending.is_some() || self.conn.epoch_changed()
        {
            self.works.writes.revision = self.works.writes.revision.wrapping_add(1);
            self.works.refresh.changed();
            return false;
        }
        true
    }

    pub fn work_busy(&self, id: &str) -> bool {
        self.works.writes.rollbacks.contains_key(id)
            || self
                .works
                .writes
                .active
                .get(id)
                .is_some_and(|(_, daemon)| daemon.same_daemon(self))
    }

    fn writable_work(&self, id: &str) -> bool {
        !self.is_preview()
            && self.conn.phase == ConnPhase::Ready
            && self.conn.resync_pending.is_none()
            && !id.trim().is_empty()
            && self.selected_work().is_some_and(|w| w.id == id)
            && !self.work_busy(id)
    }

    pub fn can_change_work(&self, id: &str, change: &Change) -> bool {
        self.writable_work(id)
            && self.selected_work().is_some_and(|w| {
                change.allowed(w.status)
                    && match change {
                        Change::Cancel => true,
                        Change::Resume(req) => {
                            !self.works.resume_tier_locked(w)
                                && (w.execution_tier != crate::api::dto::OrchestrationProfileKind::Swarm
                                    || self.health.as_ref().is_some_and(|h| h.work_swarm))
                                && !self.injection_sending()
                                && !self.works.diff_loading
                                && !self.works.detail_loading
                                && !self.works.detail_failed
                                && self.works.diff_error.is_none()
                                && self
                                    .works
                                    .review_allows(w, req.reviewed_checkpoint.as_ref())
                        }
                    }
            })
    }

    pub fn can_rollback_work(&self, id: &str) -> bool {
        self.writable_work(id)
            && !self.works.detail_loading
            && !self.works.detail_failed
            && !self.works.diff_loading
            && self.works.diff_error.is_none()
            && self.selected_work().is_some_and(|w| {
                (!self.works.review_required(w) || self.works.acknowledged(w))
                    && !matches!(
                        w.status,
                        WorkStatus::Running | WorkStatus::Queued | WorkStatus::WaitingApproval
                    )
            })
            && self.works.diff.as_ref().is_some_and(|d| {
                d.work_id == id
                    && d.checkpoint_seq.is_some()
                    && d.files.iter().any(|file| {
                        file.rollback_eligible && !self.works.rollback_blocked(d, &file.rel_path)
                    })
            })
    }

    fn lock_work(
        &mut self,
        mut ticket: WorkTicket,
        id: &str,
        key: String,
        previous: Option<Retry>,
    ) -> Write {
        // Both mutation builders validate the effective parent. Retain the
        // project-only mode separately even when that parent is absent.
        ticket.work_scope_project_only = self.nav.work_scope_project_only;
        let operation = PendingWrite {
            operation: self.next_operation(),
            stream: self.conn.stream_generation,
            resync: self.conn.resync_generation,
        };
        let submission = if ticket.kind == Request::Rollback {
            self.works.writes.rollbacks.insert(id.to_owned(), operation);
            self.works.submission()
        } else {
            let daemon = DaemonIdentity::capture(self);
            self.works
                .writes
                .active
                .insert(id.to_owned(), (operation, daemon));
            None
        };
        Write {
            ticket,
            submission,
            previous,
            operation,
            id: id.to_owned(),
            key,
            project: self.selected_work().and_then(|w| w.project_id.clone()),
            parent: self.selected_work().and_then(|w| w.parent_chat_id.clone()),
        }
    }

    fn matching_change(&self, id: &str, change: &Change) -> Option<&Retry> {
        self.works
            .writes
            .retries
            .get(id)
            .filter(|prev| prev.change == *change)
    }

    fn change_scope(&self) -> Option<Scope> {
        let row = self.selected_work()?;
        Some(Scope::work(
            self.works.selection_generation(),
            row.updated_at_ms,
            row.status,
        ))
    }

    pub fn change_review(&self, id: &str, change: &Change) -> Option<Review> {
        if !self.can_change_work(id, change) {
            return None;
        }
        self.matching_change(id, change)?
            .replay
            .needed(&self.conn, self.change_scope()?)
    }

    pub fn acknowledge_change(&mut self, id: &str, change: &Change, shown: &Review) {
        if self.change_review(id, change).as_ref() != Some(shown) {
            return;
        }
        let Some(scope) = self.change_scope() else {
            return;
        };
        if let Some(previous) = self.works.writes.retries.get_mut(id) {
            previous.replay.acknowledge(&self.conn, scope, shown);
        }
    }

    pub fn begin_change(&mut self, id: &str, change: &Change) -> Option<Write> {
        if !self.can_change_work(id, change) {
            return None;
        }
        let scope = self.change_scope()?;
        // Check before begin() can clear the displayed Diff and its review.
        let reuse = if let Some(prev) = self.matching_change(id, change) {
            let approved = prev.replay.approved(&self.conn, scope)?;
            approved.then(|| (prev.key.clone(), prev.replay.clone()))
        } else {
            None
        };
        let ticket = self.works.begin(
            Request::Change,
            self.nav.work_project().as_deref(),
            self.nav.work_parent(self.chat.chat_id.as_deref()),
            Some(id),
        )?;
        let operation = self.next_operation();
        let (key, replay) = match reuse {
            Some((key, replay)) => (key, replay.retry(operation)),
            None => (
                self.next_idempotency_key(),
                Replay::new(&self.conn, operation).for_work(scope),
            ),
        };
        let previous = self.works.writes.retries.insert(
            id.to_owned(),
            Retry {
                replay,
                change: change.clone(),
                key: key.clone(),
            },
        );
        Some(self.lock_work(ticket, id, key, previous))
    }

    pub fn begin_work_rollback(
        &mut self,
        id: &str,
        request: &RollbackWorkRequest,
    ) -> Option<Write> {
        if !self.can_rollback_work(id)
            || !self
                .works
                .review_allows(self.selected_work()?, request.reviewed_checkpoint.as_ref())
        {
            return None;
        }
        let ticket = self.works.begin_rollback(
            self.nav.work_project().as_deref(),
            self.nav.work_parent(self.chat.chat_id.as_deref()),
            id,
            request,
        )?;
        let previous = self.works.writes.retries.remove(id);
        // Each confirmation, including force after a 409, is a new user action.
        let key = self.next_idempotency_key();
        Some(self.lock_work(ticket, id, key, previous))
    }

    pub fn settle_work_write(&mut self, sent: &Write) -> bool {
        let rollback = sent.ticket.kind == Request::Rollback;
        if rollback {
            if self.works.writes.rollbacks.get(&sent.id) != Some(&sent.operation) {
                return false;
            }
            self.works.writes.rollbacks.remove(&sent.id);
        } else {
            let Some((pending, daemon)) = self.works.writes.active.get(&sent.id) else {
                return false;
            };
            if *pending != sent.operation {
                return false;
            }
            let same_daemon = daemon.same_daemon(self);
            self.works.writes.active.remove(&sent.id);
            if !same_daemon {
                return false;
            }
        }
        let current = sent.operation.current(&self.conn)
            && self.conn.phase == ConnPhase::Ready
            && sent.ticket.current(self);
        if current {
            return true;
        }
        if rollback && sent.ticket.current(self) {
            self.works.dismiss_conflict();
        }
        // The new stream may have read the row before the old POST reached
        // the server. Retire that read without applying the old HTTP result.
        if (self.nav.work_project().is_none() || *self.nav.work_project() == sent.project)
            && self.work_chat_filter().is_none_or(|id| Some(id) == sent.parent.as_deref())
        {
            self.works.writes.revision = self.works.writes.revision.wrapping_add(1);
            self.works.refresh.changed();
            if self.works.selected.as_ref() == Some(&sent.id) {
                // An earlier GET can still show Paused after a successful
                // resume. Only a fresh detail read can re-enable writes
                // based on this state. Cancellation remains available.
                self.works.detail_generation = self.works.detail_generation.wrapping_add(1);
                self.works.detail_loading = false;
                self.works.detail_failed = true;
                self.works.refresh.request_detail();
                if !rollback {
                    self.works.review_state_changed();
                    self.works.diff = None;
                }
                self.works.refresh.request_diff();
            }
        }
        false
    }

    // Called only after checking this operation still owns the lock.
    fn restore_unsent_change(&mut self, sent: &Write) {
        if let Some(mut previous) = sent.previous.clone() {
            previous.replay.invalidate_review(sent.operation.operation);
            self.works.writes.retries.insert(sent.id.clone(), previous);
        } else {
            self.works.writes.retries.remove(&sent.id);
        }
    }

    pub fn settle_rollback(
        &mut self,
        sent: &Write,
        result: Result<WorkRollbackOutcome, ApiError>,
    ) -> UiHint {
        // A late result must not consume another operation, or be recorded
        // twice if the same callback is delivered after a reconnect.
        let Some(scope) = sent.submission.as_deref() else {
            return UiHint::None;
        };
        if self.works.writes.rollbacks.get(&sent.id) != Some(&sent.operation) {
            return UiHint::None;
        }
        if matches!(result, Err(ApiError::Invalid(_))) {
            self.restore_unsent_change(sent);
        }
        if self.settle_work_write(sent)
            && self
                .selected_work()
                .is_some_and(|work| scope.belongs_to(work))
        {
            return apply::rollback(self, result);
        }
        // No selection-specific effects (including authentication or a
        // force prompt) may be installed into a different Work.
        let here = self
            .selected_work()
            .is_some_and(|work| scope.belongs_to(work));
        if let Some(notice) = scope.notice(&result, false) {
            let message = notice.message();
            self.works.remember_notice(scope, notice);
            if here {
                self.works.invalidate_rollback_view(message);
            }
            return UiHint::Instant;
        }
        if here {
            self.works.revoke_review();
            self.works.refresh.changed();
            self.works.refresh.request_diff();
        }
        UiHint::None
    }

    pub fn settle_change(
        &mut self,
        sent: &Write,
        result: Result<WorkResponse, ApiError>,
    ) -> UiHint {
        if !self.settle_work_write(sent) {
            return UiHint::None;
        }
        let result = match result {
            Ok(r)
                if r.work.id != sent.id
                    || r.work.project_id != sent.project
                    || r.work.parent_chat_id != sent.parent
                    || !self
                        .works
                        .writes
                        .retries
                        .get(&sent.id)
                        .is_some_and(|previous| previous.change.accepted(&r.work)) =>
            {
                Err(ApiError::Decode(
                    "Work 操作回执不匹配，请核对最新状态".into(),
                ))
            }
            other => other,
        };
        if matches!(result, Err(ApiError::Invalid(_))) {
            self.restore_unsent_change(sent);
        } else if !matches!(&result, Err(e) if uncertain(e)) {
            self.works.writes.retries.remove(&sent.id);
        }
        self.works.refresh.changed();
        if let Err(ApiError::Api { status: 423, code, .. }) = &result
            && code == "work_tier_locked"
        {
            self.works.invalidate_workflow();
        }
        if let Err(error) = &result
            && let Some(reason) = error.workspace_refusal()
        {
            self.works.revoke_review();
            self.works.dismiss_conflict();
            self.toast(crate::app::ToastKind::Warning, reason);
            return UiHint::Instant;
        }
        if let Err(error) = &result
            && error.is_conflict()
            && matches!(
                error.code(),
                Some("work_checkpoint_changed" | "work_workspace_review_required")
            )
        {
            self.works
                .review_refused(error.code() == Some("work_workspace_review_required"));
            self.toast(
                crate::app::ToastKind::Warning,
                "请重新加载 Diff 并核对工作区，再决定是否恢复。",
            );
            return UiHint::Instant;
        }
        self.works.refresh.request_diff();
        apply::work_updated(self, result);
        UiHint::Instant
    }
}
