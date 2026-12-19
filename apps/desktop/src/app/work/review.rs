//! Workspace review authorizes only the exact Diff the user inspected.

use super::WorkView;
use crate::api::dto::{ResumeWorkRequest, ReviewedCheckpoint, WorkRecord, WorkStatus};
use crate::app::{AppState, ConnPhase};

impl WorkRecord {
    pub fn checkpoint_unsynced(&self) -> bool {
        self.result
            .as_ref()
            .and_then(|r| r.get("checkpoint_synced"))
            .and_then(|v| v.as_bool())
            == Some(false)
    }

    pub(crate) fn rollback_review_required(&self) -> bool {
        self.phase == "rollback_review_required"
    }

    /// A partial rollback preserves the previous status, including Failed,
    /// and has a verified checkpoint. A failed final writer may have none.
    pub(crate) fn review_checkpoint_unavailable(&self) -> bool {
        self.status == WorkStatus::Failed && !self.rollback_review_required()
    }

    pub(crate) fn needs_review(&self) -> bool {
        self.rollback_review_required()
            || self.phase == "workspace_review_required"
            || self
                .result
                .as_ref()
                .and_then(|r| r.get("workspace_review_required"))
                .and_then(|v| v.as_bool())
                == Some(true)
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct ReviewState {
    status: WorkStatus,
    seq: u64,
    digest: Option<String>,
    required: bool,
    rollback_review: bool,
    unsynced: bool,
}

impl WorkView {
    pub(super) fn review_state(&self) -> Option<ReviewState> {
        let row = self.detail.as_ref().or_else(|| {
            self.list
                .iter()
                .find(|w| self.selected.as_ref() == Some(&w.id))
        })?;
        Some(ReviewState {
            status: row.status,
            seq: row.checkpoint_seq,
            digest: row.checkpoint_sha256.clone(),
            required: row.needs_review(),
            rollback_review: row.rollback_review_required(),
            unsynced: row.checkpoint_unsynced(),
        })
    }

    pub(super) fn check_review_state(&mut self, prior: Option<ReviewState>) {
        let Some(next) = self.review_state() else {
            return;
        };
        if prior.is_some_and(|old| old != next) {
            self.review_state_changed();
        }
        if let Some(id) = &self.selected {
            if next.required {
                self.review_hints.insert(id.clone());
            } else if next.status == WorkStatus::Running && self.diff.is_none() {
                self.review_hints.remove(id);
            }
        }
    }

    pub(super) fn review_state_changed(&mut self) {
        self.revoke_review();
        if self.pending_rollback.is_none() {
            self.dismiss_conflict();
        }
        // A GET issued before this state transition is no longer sufficient.
        if self.diff_loading {
            self.diff_generation = self.diff_generation.wrapping_add(1);
            self.diff_loading = false;
        }
        self.refresh.request_diff();
    }

    pub(crate) fn observe_diff(&mut self, diff: &crate::api::dto::WorkDiffSummary) {
        self.refresh.forget_diff();
        if diff.workspace_review_required {
            self.review_hints.insert(diff.work_id.clone());
        }
    }

    pub fn review_required(&self, work: &WorkRecord) -> bool {
        work.needs_review()
            || self.review_hints.contains(&work.id)
            || self
                .rollback_notices(work)
                .any(|n| n.interrupted() && n.seq >= work.checkpoint_seq)
            || self
                .diff
                .as_ref()
                .is_some_and(|d| d.work_id == work.id && d.workspace_review_required)
    }

    pub(crate) fn revoke_review(&mut self) {
        self.reviewed = None;
        if let Some(d) = self.diff.as_ref().filter(|d| d.workspace_review_required) {
            self.review_hints.insert(d.work_id.clone());
        }
    }

    pub(crate) fn review_refused(&mut self, required: bool) {
        self.revoke_review();
        if required && let Some(id) = &self.selected {
            self.review_hints.insert(id.clone());
        }
        self.dismiss_conflict();
        self.diff = None;
        self.diff_error = Some("审阅依据已变化，请重新加载 Diff 并核对工作区。".into());
        self.refresh.changed();
    }

    // A failed SQLite sync can leave the verified on-disk checkpoint ahead
    // of the row. Never build an acknowledgement from the row alone.
    fn review_candidate(&self, work: &WorkRecord) -> Option<ReviewedCheckpoint> {
        let diff = self.diff.as_ref()?;
        let seq = diff.checkpoint_seq?;
        let sha256 = diff.checkpoint_sha256.as_deref()?;
        if self.selected.as_ref() != Some(&work.id)
            || diff.work_id != work.id
            || self.diff_loading
            || self.diff_error.is_some()
            || self.detail_loading
            || self.detail_failed
            || self.refresh.awaiting_diff()
            || !self.review_required(work)
            || matches!(
                work.status,
                WorkStatus::Running | WorkStatus::Queued | WorkStatus::WaitingApproval
            )
            || work.review_checkpoint_unavailable()
            || seq < work.checkpoint_seq
            || self.rollback_notices(work).any(|n| {
                n.interrupted()
                    && (n.seq > seq
                        || (n.seq == seq
                            && n.digest.as_deref().is_some_and(|digest| digest != sha256)))
            })
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || (seq == work.checkpoint_seq
                && work
                    .checkpoint_sha256
                    .as_deref()
                    .is_some_and(|known| known != sha256))
        {
            return None;
        }
        Some(ReviewedCheckpoint {
            work_id: work.id.clone(),
            seq,
            sha256: sha256.to_owned(),
        })
    }

    pub fn acknowledged(&self, work: &WorkRecord) -> bool {
        self.reviewed.is_some() && self.review_candidate(work) == self.reviewed
    }

    pub(super) fn review_allows(
        &self,
        work: &WorkRecord,
        claim: Option<&ReviewedCheckpoint>,
    ) -> bool {
        if !self.review_required(work) {
            return claim.is_none();
        }
        self.acknowledged(work) && self.reviewed.as_ref() == claim
    }

    pub fn resume_request(&self) -> ResumeWorkRequest {
        ResumeWorkRequest {
            reviewed_checkpoint: self.reviewed.clone(),
            ..Default::default()
        }
    }
}

impl AppState {
    pub fn review_candidate(&self) -> Option<ReviewedCheckpoint> {
        let work = self.selected_work()?;
        if self.is_preview()
            || self.conn.phase != ConnPhase::Ready
            || self.conn.resync_pending.is_some()
            || self.work_busy(&work.id)
        {
            return None;
        }
        self.works.review_candidate(work)
    }

    pub fn acknowledge_workspace(&mut self, generation: u64, shown: &ReviewedCheckpoint) -> bool {
        if generation != self.works.rollback_generation()
            || self.review_candidate().as_ref() != Some(shown)
        {
            return false;
        }
        self.works.reviewed = Some(shown.clone());
        true
    }
}
