//! Retain only the immutable rollback selection and action kinds, never a
//! second copy of the potentially large unified Diff. A reply still belongs
//! to this Work after a selection change or a connection recovery.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::WorkView;
use crate::api::ApiError;
use crate::api::dto::{
    RollbackConflict, RollbackStopReason, RollbackWorkRequest, WorkDiffFile, WorkDiffFileKind,
    WorkDiffSummary, WorkRecord, WorkRollbackOutcome, WorkRollbackPartial,
    WorkRollbackPartialDetails,
};

#[derive(Clone, Debug)]
pub(crate) struct Submission {
    pub(super) request: RollbackWorkRequest,
    pub(crate) work_id: String,
    project: Option<String>,
    parent: Option<String>,
    seq: u64,
    digest: Option<String>,
    kinds: Vec<WorkDiffFileKind>,
}

impl Submission {
    pub(super) fn capture(
        work: &WorkRecord,
        request: &RollbackWorkRequest,
        digest: Option<&str>,
        targets: HashMap<&str, &WorkDiffFile>,
    ) -> Option<Self> {
        let paths = request.paths.as_deref()?;
        let kinds = paths
            .iter()
            .map(|p| targets.get(p.as_str()).map(|f| f.kind))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            request: request.clone(),
            work_id: work.id.clone(),
            project: work.project_id.clone(),
            parent: work.parent_chat_id.clone(),
            seq: request.expected_checkpoint_seq?,
            digest: digest.map(str::to_owned),
            kinds,
        })
    }

    pub(crate) fn belongs_to(&self, work: &WorkRecord) -> bool {
        self.work_id == work.id
            && self.project == work.project_id
            && self.parent == work.parent_chat_id
    }

    // A path can have at most one filesystem action. For each action, the
    // conflicts must exactly match the reviewed subset on those same paths.
    fn checked_actions(
        &self,
        restored: &[String],
        deleted: &[String],
        forced: &[RollbackConflict],
    ) -> Option<HashMap<&str, WorkDiffFileKind>> {
        let paths = self.request.paths.as_deref()?;
        let mut remaining: HashMap<_, _> = paths
            .iter()
            .map(String::as_str)
            .zip(self.kinds.iter().copied())
            .collect();
        for path in restored {
            if !matches!(
                remaining.remove(path.as_str()),
                Some(WorkDiffFileKind::Modified | WorkDiffFileKind::Deleted)
            ) {
                return None;
            }
        }
        for path in deleted {
            if remaining.remove(path.as_str()) != Some(WorkDiffFileKind::Created) {
                return None;
            }
        }
        let reviewed = self
            .request
            .expected_conflicts
            .as_deref()
            .unwrap_or_default();
        let mut expected: HashMap<_, _> = reviewed
            .iter()
            .filter(|c| !remaining.contains_key(c.rel_path.as_str()))
            .map(|c| (c.rel_path.as_str(), c))
            .collect();
        if expected.len() != forced.len() {
            return None;
        }
        for conflict in forced {
            if expected.remove(conflict.rel_path.as_str()) != Some(conflict) {
                return None;
            }
        }
        Some(remaining)
    }

    fn valid(&self, outcome: &WorkRollbackOutcome) -> bool {
        if self.work_id != outcome.work_id
            || outcome.new_workspace_fingerprint.trim().is_empty()
            || self.request.expected_conflicts.as_ref().map_or(0, Vec::len)
                != outcome.forced_conflicts.len()
        {
            return false;
        }
        let Some(mut remaining) = self.checked_actions(
            &outcome.restored_files,
            &outcome.deleted_files,
            &outcome.forced_conflicts,
        ) else {
            return false;
        };
        for path in &outcome.skipped_already_clean {
            if remaining.remove(path.as_str()).is_none() {
                return false;
            }
        }
        remaining.is_empty()
    }

    fn partial_receipt(&self, details: &serde_json::Value) -> Option<Box<PartialReceipt>> {
        // A partial receipt cannot claim clean files or a verified fingerprint.
        let raw = details.get("partial")?;
        if raw.get("skipped_already_clean").is_some()
            || raw.get("new_workspace_fingerprint").is_some()
            || raw.get("failed_path").is_none()
        {
            return None;
        }
        let WorkRollbackPartialDetails {
            work_id,
            partial,
            bookkeeping_saved,
        } = serde::Deserialize::deserialize(details).ok()?;
        if work_id != self.work_id
            || partial.work_id != self.work_id
            || (partial.restored_files.is_empty() && partial.deleted_files.is_empty())
        {
            return None;
        }
        let remaining = self.checked_actions(
            &partial.restored_files,
            &partial.deleted_files,
            &partial.forced_conflicts,
        )?;
        // Final verification can stop on an already written file. The
        // workspace scan and final verification both follow all writes.
        let after_writes = match (partial.reason, partial.failed_path.as_ref()) {
            (RollbackStopReason::Fingerprint, None) => true,
            (RollbackStopReason::Conflict | RollbackStopReason::Io, Some(path))
                if self.request.paths.as_ref()?.contains(path) =>
            {
                !remaining.contains_key(path.as_str())
            }
            _ => return None,
        };
        if after_writes
            && self.request.expected_conflicts.as_ref().map_or(0, Vec::len)
                != partial.forced_conflicts.len()
        {
            return None;
        }
        let mut unconfirmed: Vec<_> = remaining.into_keys().map(str::to_owned).collect();
        unconfirmed.sort_unstable();
        Some(Box::new(PartialReceipt {
            partial,
            bookkeeping_saved,
            unconfirmed,
        }))
    }

    pub(crate) fn notice(
        &self,
        result: &Result<WorkRollbackOutcome, ApiError>,
        current: bool,
    ) -> Option<RollbackNotice> {
        let (kind, outcome) = match result {
            Ok(receipt) if !self.valid(receipt) => (NoticeKind::Uncertain, None),
            Ok(receipt) if !current => (NoticeKind::Completed, Some(receipt.clone())),
            Err(ApiError::Api {
                status: 500,
                code,
                details,
                ..
            }) if code == "work_rollback_bookkeeping_failed" => {
                let outcome = details
                    .get("outcome")
                    .filter(|_| {
                        details.get("work_id").and_then(|v| v.as_str())
                            == Some(self.work_id.as_str())
                    })
                    .and_then(|v| <WorkRollbackOutcome as serde::Deserialize>::deserialize(v).ok())
                    .filter(|o| self.valid(o));
                (NoticeKind::BookkeepingFailed, outcome)
            }
            Err(ApiError::Api {
                status: 500,
                code,
                details,
                ..
            }) if code == "work_rollback_partial" => {
                (NoticeKind::Partial(self.partial_receipt(details)), None)
            }
            Err(e)
                if matches!(e, ApiError::Transport(_) | ApiError::Decode(_))
                    || e.status().is_some_and(|s| s >= 500 || s == 408) =>
            {
                (NoticeKind::Uncertain, None)
            }
            _ => return None,
        };
        Some(RollbackNotice {
            kind,
            project: self.project.clone(),
            parent: self.parent.clone(),
            seq: self.seq,
            digest: self.digest.clone(),
            paths: self.request.paths.iter().flatten().cloned().collect(),
            outcome,
        })
    }
}

#[derive(Clone, Debug)]
pub struct PartialReceipt {
    pub partial: WorkRollbackPartial,
    pub bookkeeping_saved: bool,
    pub unconfirmed: Vec<String>,
}

#[derive(Clone, Debug)]
enum NoticeKind {
    Partial(Option<Box<PartialReceipt>>),
    BookkeepingFailed,
    Uncertain,
    Completed,
}

#[derive(Clone, Debug)]
pub struct RollbackNotice {
    kind: NoticeKind,
    project: Option<String>,
    parent: Option<String>,
    pub seq: u64,
    pub(super) digest: Option<String>,
    pub paths: HashSet<String>,
    pub outcome: Option<WorkRollbackOutcome>,
}

impl RollbackNotice {
    pub fn message(&self) -> &'static str {
        match &self.kind {
            NoticeKind::Partial(Some(receipt)) if receipt.bookkeeping_saved => {
                "回滚中断，已保存处理记录。文件可能再次变化，请核对磁盘文件和最新 Diff。"
            }
            NoticeKind::Partial(Some(_)) => {
                "回滚中断，部分文件已改动，任务记录保存失败。请核对磁盘文件和任务记录，勿重复回滚。"
            }
            NoticeKind::Partial(None) => {
                "回滚中断，回执无法核实。请逐项核对原请求范围内的文件和任务记录，勿重复回滚。"
            }
            NoticeKind::BookkeepingFailed if self.outcome.is_some() => {
                "文件已处理，但回滚记录保存失败。请核对工作区和任务记录，勿重复回滚。"
            }
            NoticeKind::BookkeepingFailed => {
                "回滚记录保存失败，文件可能已改变。请核对工作区和任务记录，勿重复回滚。"
            }
            NoticeKind::Uncertain => {
                "回滚结果无法确认，部分文件可能已改变。请核对工作区和任务记录。"
            }
            NoticeKind::Completed => "离开此视图期间，回滚已完成。下方 Diff 可能仍列出已恢复文件。",
        }
    }

    pub fn partial(&self) -> Option<&PartialReceipt> {
        match &self.kind {
            NoticeKind::Partial(receipt) => receipt.as_deref(),
            _ => None,
        }
    }

    pub(super) fn interrupted(&self) -> bool {
        matches!(self.kind, NoticeKind::Partial(_))
    }

    pub fn uncertain(&self) -> bool {
        matches!(self.kind, NoticeKind::Uncertain)
    }

    pub(crate) fn completed(&self) -> bool {
        matches!(self.kind, NoticeKind::Completed)
    }

    fn belongs_to(&self, work: &WorkRecord) -> bool {
        self.project == work.project_id && self.parent == work.parent_chat_id
    }
}

impl WorkView {
    pub(crate) fn submission(&self) -> Option<Arc<Submission>> {
        self.pending_rollback.clone()
    }

    pub fn rollback_notices<'a>(
        &'a self,
        work: &'a WorkRecord,
    ) -> impl Iterator<Item = &'a RollbackNotice> + 'a {
        self.notices
            .get(&work.id)
            .into_iter()
            .flatten()
            .filter(move |n| n.belongs_to(work))
    }

    pub(crate) fn remember_notice(&mut self, sent: &Submission, notice: RollbackNotice) {
        let notices = self.notices.entry(sent.work_id.clone()).or_default();
        // Keep the most recent delayed success. A success must never erase
        // an unrelated failure or an unverified operation.
        if notice.completed() {
            notices.retain(|n| !n.completed());
            notices.push(notice);
        } else {
            notices.insert(0, notice);
        }
    }

    pub(crate) fn invalidate_rollback_view(&mut self, message: &str) {
        self.revoke_review();
        self.dismiss_conflict();
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.diff_loading = false;
        self.diff = None;
        self.last_rollback = None;
        self.diff_error = Some(message.into());
        // A write can leave the Work status unchanged. Schedule one read
        // even if the list produces no state change and no SSE arrives.
        self.refresh.changed();
        self.refresh.request_diff();
    }

    pub fn rollback_blocked(&self, diff: &WorkDiffSummary, path: &str) -> bool {
        self.notices.get(&diff.work_id).is_some_and(|notices| {
            let origin = self
                .detail
                .as_ref()
                .filter(|row| row.id == diff.work_id)
                .or_else(|| self.list.iter().find(|row| row.id == diff.work_id));
            notices.iter().any(|n| {
                if origin.is_some_and(|row| !n.belongs_to(row))
                    || n.completed()
                    || diff.checkpoint_seq.is_some_and(|seq| seq > n.seq)
                    || !n.paths.contains(path)
                {
                    return false;
                }
                // Only a verified, persisted interruption can be followed by
                // a fresh action on the same checkpoint after a new review.
                !(n.partial().is_some_and(|p| p.bookkeeping_saved)
                    && self.reviewed.as_ref().is_some_and(|review| {
                        review.work_id == diff.work_id
                            && review.seq == n.seq
                            && diff.checkpoint_seq == Some(review.seq)
                            && diff.checkpoint_sha256.as_ref() == Some(&review.sha256)
                    }))
            })
        })
    }

    pub fn verify_uncertain_rollback(&mut self, generation: u64, work_id: &str) {
        if self.rollback_generation != generation
            || self.selected.as_deref() != Some(work_id)
            || self.pending_rollback.is_some()
            || self.refresh.awaiting_diff()
            || self.diff_loading
            || self.diff_error.is_some()
            || !self
                .diff
                .as_ref()
                .is_some_and(|diff| diff.work_id == work_id)
        {
            return;
        }
        let Some(origin) = self
            .detail
            .as_ref()
            .filter(|row| row.id == work_id)
            .or_else(|| self.list.iter().find(|row| row.id == work_id))
        else {
            return;
        };
        if let Some(notices) = self.notices.get_mut(work_id) {
            notices.retain(|n| !n.uncertain() || !n.belongs_to(origin));
        }
        self.revoke_review();
        self.dismiss_conflict();
    }
}
