//! A confirmation is valid only for the reviewed checkpoint, exact paths and
//! conflict hashes. The daemon rechecks those preconditions before disk writes.

use std::collections::{HashMap, HashSet};

use super::receipts::Submission;
use super::{Request, WorkTicket, WorkView};
use crate::api::dto::{
    RollbackWorkRequest, WorkDiffFile, WorkDiffSummary, WorkRollbackConflictDetails,
};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct RollbackPrompt {
    pub details: WorkRollbackConflictDetails,
    paths: Vec<String>,
    checkpoint: u64,
    checkpoint_sha256: Option<String>,
    pub armed: bool,
}

impl RollbackPrompt {
    pub fn file_count(&self) -> usize {
        self.paths.len()
    }
}

fn targets<'d>(
    diff: &'d WorkDiffSummary,
    paths: &[String],
    checkpoint: u64,
) -> Option<HashMap<&'d str, &'d WorkDiffFile>> {
    if paths.is_empty() || paths.len() > diff.files.len() || checkpoint != diff.checkpoint_seq? {
        return None;
    }
    let mut files = HashMap::with_capacity(diff.files.len());
    for file in &diff.files {
        let path = file.rel_path.as_str();
        if path.trim().is_empty() || files.insert(path, file).is_some() {
            return None;
        }
    }
    let mut selected = HashMap::with_capacity(paths.len());
    for path in paths {
        let (path, file) = files.remove_entry(path.as_str())?;
        if !file.rollback_eligible {
            return None;
        }
        selected.insert(path, file);
    }
    Some(selected)
}

fn valid_conflicts(
    details: &WorkRollbackConflictDetails,
    files: &HashMap<&str, &WorkDiffFile>,
) -> bool {
    if details.conflicts.is_empty() || details.conflicts.len() > files.len() {
        return false;
    }
    let mut seen = HashSet::with_capacity(details.conflicts.len());
    details.conflicts.iter().all(|conflict| {
        files.get(conflict.rel_path.as_str()).is_some_and(|file| {
            seen.insert(&conflict.rel_path)
                && file.after_sha256 == conflict.expected_after_sha256
                && file.before_sha256 == conflict.before_sha256
                && conflict.actual_current_sha256 != conflict.expected_after_sha256
                && conflict.actual_current_sha256 != conflict.before_sha256
        })
    })
}

impl WorkView {
    fn rollback_review_current(&self, diff: &WorkDiffSummary) -> bool {
        !self.detail_loading
            && !self.detail_failed
            && self.diff_error.is_none()
            && self
                .detail
                .as_ref()
                .filter(|w| w.id == diff.work_id)
                .or_else(|| self.list.iter().find(|w| w.id == diff.work_id))
                .is_some_and(|w| self.review_allows(w, self.reviewed.as_ref()))
    }

    pub fn rollback_generation(&self) -> u64 {
        self.rollback_generation
    }

    pub fn rollback_request(
        &self,
        generation: u64,
        path: Option<&str>,
    ) -> Option<RollbackWorkRequest> {
        let diff = self.diff.as_ref()?;
        let paths = match path {
            Some(path) => vec![path.to_owned()],
            None => diff
                .files
                .iter()
                .map(|file| file.rel_path.clone())
                .collect(),
        };
        self.rollback_paths_request(generation, paths)
    }

    pub fn rollback_paths_request(
        &self,
        generation: u64,
        paths: Vec<String>,
    ) -> Option<RollbackWorkRequest> {
        let diff = self.diff.as_ref()?;
        if generation != self.rollback_generation
            || self.selected.as_ref() != Some(&diff.work_id)
            || self.diff_loading
            || self.pending_rollback.is_some()
            || self.conflict.is_some()
            || !self.rollback_review_current(diff)
            || diff.files.is_empty()
            || paths.is_empty()
        {
            return None;
        }
        let checkpoint = diff.checkpoint_seq?;
        targets(diff, &paths, checkpoint)?;
        if paths.iter().any(|path| self.rollback_blocked(diff, path)) {
            return None;
        }
        Some(RollbackWorkRequest {
            reviewed_checkpoint: self.reviewed.clone(),
            expected_checkpoint_seq: Some(checkpoint),
            paths: Some(paths),
            ..Default::default()
        })
    }

    pub fn arm(&mut self, generation: u64) {
        if self.can_force_rollback(generation)
            && let Some(prompt) = &mut self.conflict
        {
            prompt.armed = true;
        }
    }

    pub fn can_force_rollback(&self, generation: u64) -> bool {
        let (Some(prompt), Some(diff)) = (&self.conflict, &self.diff) else {
            return false;
        };
        generation == self.rollback_generation
            && !self.diff_loading
            && self.pending_rollback.is_none()
            && self.selected.as_ref() == Some(&prompt.details.work_id)
            && diff.work_id == prompt.details.work_id
            && diff.checkpoint_sha256 == prompt.checkpoint_sha256
            && self.rollback_review_current(diff)
            && !prompt
                .paths
                .iter()
                .any(|path| self.rollback_blocked(diff, path))
            && targets(diff, &prompt.paths, prompt.checkpoint)
                .is_some_and(|files| valid_conflicts(&prompt.details, &files))
    }

    pub fn force_request(&self, generation: u64) -> Option<RollbackWorkRequest> {
        let prompt = self.conflict.as_ref()?;
        (prompt.armed && self.can_force_rollback(generation)).then(|| RollbackWorkRequest {
            force: true,
            reviewed_checkpoint: self.reviewed.clone(),
            paths: Some(prompt.paths.clone()),
            expected_checkpoint_seq: Some(prompt.checkpoint),
            expected_conflicts: Some(prompt.details.conflicts.clone()),
        })
    }

    pub fn begin_rollback(
        &mut self,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        work_id: &str,
        req: &RollbackWorkRequest,
    ) -> Option<WorkTicket> {
        let diff = self.diff.as_ref()?;
        if self.selected.as_deref() != Some(work_id)
            || diff.work_id != work_id
            || !self.rollback_review_current(diff)
            || self.pending_rollback.is_some()
            || self.diff_loading
            || (!req.force && req.expected_conflicts.is_some())
            || (req.force && self.force_request(self.rollback_generation).as_ref() != Some(req))
        {
            return None;
        }
        let paths = req.paths.as_deref()?;
        let selected = targets(diff, paths, req.expected_checkpoint_seq?)?;
        let work = self
            .detail
            .as_ref()
            .filter(|w| w.id == work_id)
            .or_else(|| self.list.iter().find(|w| w.id == work_id))?;
        if !super::work_belongs(work, project_id, chat_id)
            || !self.review_allows(work, req.reviewed_checkpoint.as_ref())
            || paths.iter().any(|path| self.rollback_blocked(diff, path))
        {
            return None;
        }
        let submission = Arc::new(Submission::capture(
            work,
            req,
            diff.checkpoint_sha256.as_deref(),
            selected,
        )?);
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.dismiss_conflict();
        self.pending_rollback = Some(submission);
        self.last_rollback = None;
        Some(self.ticket(Request::Rollback, project_id, chat_id))
    }

    pub fn finish_rollback(&mut self, details: Option<WorkRollbackConflictDetails>) -> bool {
        let pending = self.pending_rollback.take();
        self.dismiss_conflict();
        let (Some(req), Some(details), Some(diff)) = (pending, details, self.diff.as_ref()) else {
            return false;
        };
        let req = &req.request;
        if req.force
            || self.selected.as_ref() != Some(&details.work_id)
            || diff.work_id != details.work_id
            || details.conflicts.is_empty()
            || details.conflicts.len() > diff.files.len()
        {
            return false;
        }
        let (Some(paths), Some(checkpoint)) = (req.paths.as_ref(), req.expected_checkpoint_seq)
        else {
            return false;
        };
        let Some(files) = targets(diff, paths, checkpoint) else {
            return false;
        };
        if !valid_conflicts(&details, &files) {
            return false;
        }
        self.conflict = Some(RollbackPrompt {
            details,
            paths: paths.clone(),
            checkpoint,
            checkpoint_sha256: diff.checkpoint_sha256.clone(),
            armed: false,
        });
        true
    }
}
