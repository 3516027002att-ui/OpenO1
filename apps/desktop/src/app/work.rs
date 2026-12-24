//! Work selection and request ordering stay independent of Rune and HTTP.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::api::dto::{
    PlanItemArg, TokenUsage, WorkDiffSummary, WorkRecord, WorkRollbackOutcome,
};
use crate::app::AppState;

pub mod injection;
mod refresh;
mod receipts;
mod review;
mod rollback;
pub mod writes;
use refresh::Refresh;
pub use rollback::RollbackPrompt;
pub use receipts::RollbackNotice;

/// The daemon treats an omitted project or parent filter as unrestricted.
/// Keep the global view available until a project or a Chat is selected.
pub(crate) fn work_belongs(
    work: &WorkRecord,
    project: Option<&str>,
    chat: Option<&str>,
) -> bool {
    !work.id.trim().is_empty()
        && project.is_none_or(|id| !id.trim().is_empty() && work.project_id.as_deref() == Some(id))
        && chat.is_none_or(|id| !id.trim().is_empty() && work.parent_chat_id.as_deref() == Some(id))
}

/// Live worker state recorded from `EventMsg::WorkerLifecycle` for the selected Work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEntry {
    pub worker_id: String,
    pub archetype: String,
    pub status: String,
    pub phase: String,
    pub summary: Option<String>,
}

impl AppState {
    pub fn work_chat_filter(&self) -> Option<&str> {
        if self.nav.work_scope_project_only {
            None
        } else {
            self.chat.chat_id.as_deref()
        }
    }

    pub fn work_in_scope(&self, work: &WorkRecord) -> bool {
        let project = if self.nav.work_scope_project_only && self.nav.project_id.is_none() {
            None
        } else {
            self.nav.project_id.as_deref()
        };
        work_belongs(work, project, self.work_chat_filter())
    }

    pub fn load_works_command(&self) -> crate::app::Command {
        let project_id = if self.nav.work_scope_project_only && self.nav.project_id.is_none() {
            None
        } else {
            self.nav.project_id.clone()
        };
        crate::app::Command::LoadWorks {
            project_id,
            parent_chat_id: self.work_chat_filter().map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkView {
    selection: u64,
    list_generation: u64,
    detail_generation: u64,
    diff_generation: u64,
    operation_generation: u64,
    inject_generation: u64,
    pub injections: injection::Drafts,
    pub writes: writes::Writes,
    pub refresh: Refresh,
    control_generation: u64,
    start_generation: u64,
    rollback_generation: u64,
    reviewed: Option<crate::api::dto::ReviewedCheckpoint>,
    review_hints: HashSet<String>,
    phase_times: HashMap<String, u64>,
    pub list: Vec<WorkRecord>,
    pub selected: Option<String>,
    pub detail: Option<WorkRecord>,
    pub detail_loading: bool,
    pub detail_failed: bool,
    pub diff: Option<WorkDiffSummary>,
    pub diff_loading: bool,
    pub diff_error: Option<String>,
    pub live_usage: Option<TokenUsage>,
    pub conflict: Option<RollbackPrompt>,
    pending_rollback: Option<std::sync::Arc<receipts::Submission>>,
    notices: HashMap<String, Vec<RollbackNotice>>,
    pub last_rollback: Option<WorkRollbackOutcome>,
    pub plan: Vec<PlanItemArg>,
    pub evidence: Vec<String>,
    pub workers: BTreeMap<String, WorkerEntry>,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    List,
    Detail,
    Diff,
    Start,
    Change,
    Inject,
    Control,
    Rollback,
}

/// A single-use callback may update only the selection that started it.
/// A list belongs to the Chat regardless of which row is currently open.
#[derive(Debug)]
pub struct WorkTicket {
    kind: Request,
    project_id: Option<String>,
    chat_id: Option<String>,
    work_scope_project_only: bool,
    selection: u64,
    generation: u64,
    work_id: Option<String>,
}

impl WorkTicket {
    pub fn current(&self, state: &AppState) -> bool {
        let view = &state.works;
        state.conn.resync_pending.is_none()
            && state.nav.project_id == self.project_id
            && state.chat.chat_id == self.chat_id
            && state.nav.work_scope_project_only == self.work_scope_project_only
            && self.generation == view.generation(self.kind)
            && (self.kind == Request::List
                || (self.selection == view.selection && self.work_id == view.selected))
    }

    pub fn apply<T>(
        &self,
        state: &mut AppState,
        result: T,
        apply: impl FnOnce(&mut AppState, T) -> crate::app::UiHint,
    ) -> Option<crate::app::UiHint> {
        self.current(state).then(|| apply(state, result))
    }
}

impl WorkView {
    pub fn selection_generation(&self) -> u64 {
        self.selection
    }

    pub fn clear_for_chat(&mut self) {
        self.injections.active.interrupt();
        *self = Self {
            injections: std::mem::take(&mut self.injections),
            writes: std::mem::take(&mut self.writes),
            review_hints: std::mem::take(&mut self.review_hints),
            notices: std::mem::take(&mut self.notices),
            selection: self.selection.wrapping_add(1),
            list_generation: self.list_generation.wrapping_add(1),
            rollback_generation: self.rollback_generation.wrapping_add(1),
            ..Self::default()
        };
    }

    pub fn select(&mut self, work_id: String) {
        if self.selected.as_ref() == Some(&work_id) {
            return;
        }
        self.injections.active.interrupt();
        self.selection = self.selection.wrapping_add(1);
        if let Some(old_id) = &self.selected
            && !self.list.iter().any(|item| &item.id == old_id)
        {
            self.phase_times.remove(old_id);
        }
        self.selected = Some(work_id);
        self.reviewed = None;
        self.detail = None;
        self.detail_loading = false;
        self.detail_failed = false;
        self.diff = None;
        self.diff_loading = false;
        self.diff_error = None;
        self.live_usage = None;
        self.refresh.forget_detail();
        self.refresh.forget_diff();
        self.last_rollback = None;
        self.plan.clear();
        self.evidence.clear();
        self.workers.clear();
        self.dismiss_conflict();
    }

    /// A recovery barrier invalidates callbacks, including a pending force
    /// confirmation, even if the selected Work ID has not changed.
    pub fn invalidate_requests(&mut self) {
        self.injections.active.interrupt();
        self.selection = self.selection.wrapping_add(1);
        self.list_generation = self.list_generation.wrapping_add(1);
        self.loading = false;
        self.detail_loading = false;
        self.diff_loading = false;
        self.diff_error = None;
        self.live_usage = None;
        self.refresh = Refresh::default();
        self.revoke_review();
        self.diff = None;
        self.dismiss_conflict();
    }

    pub fn dismiss_conflict(&mut self) {
        self.rollback_generation = self.rollback_generation.wrapping_add(1);
        self.conflict = None;
        self.pending_rollback = None;
    }

    fn generation(&self, kind: Request) -> u64 {
        match kind {
            Request::List => self.list_generation,
            Request::Detail => self.detail_generation,
            Request::Change => self.operation_generation,
            Request::Start => self.start_generation,
            Request::Inject => self.inject_generation,
            Request::Control => self.control_generation,
            Request::Diff => self.diff_generation,
            Request::Rollback => self.rollback_generation,
        }
    }

    pub fn begin(
        &mut self,
        kind: Request,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        work_id: Option<&str>,
    ) -> Option<WorkTicket> {
        self.begin_scoped(kind, project_id, chat_id, false, work_id)
    }

    pub fn begin_scoped(
        &mut self,
        kind: Request,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        work_scope_project_only: bool,
        work_id: Option<&str>,
    ) -> Option<WorkTicket> {
        if !matches!(kind, Request::List | Request::Start)
            && (work_id.is_none() || work_id != self.selected.as_deref())
        {
            return None;
        }
        let next = self.generation(kind).wrapping_add(1);
        match kind {
            Request::List => {
                self.loading = true;
                self.error = None;
                self.refresh.started(crate::app::state::now_ms());
                self.list_generation = next;
            }
            Request::Detail => {
                if self.pending_rollback.is_some() {
                    return None;
                }
                self.revoke_review();
                self.dismiss_conflict();
                self.detail_generation = next;
                self.detail_loading = true;
                self.refresh.forget_detail();
            }
            Request::Change => {
                if self.pending_rollback.is_some() {
                    return None;
                }
                self.operation_generation = next;
                self.detail_generation = self.detail_generation.wrapping_add(1);
                self.detail_loading = false;
                self.diff_generation = self.diff_generation.wrapping_add(1);
                self.diff_loading = false;
                self.diff_error = None;
                self.revoke_review();
                self.diff = None;
                self.dismiss_conflict();
            }
            Request::Start => self.start_generation = next,
            Request::Inject => self.inject_generation = next,
            Request::Control => self.control_generation = next,
            Request::Diff => {
                if self.pending_rollback.is_some() {
                    return None;
                }
                self.diff_generation = next;
                self.revoke_review();
                self.diff = None;
                self.diff_error = None;
                self.diff_loading = true;
                self.refresh.forget_diff();
                self.dismiss_conflict();
            }
            // Rollback requests must enter through begin_rollback.
            Request::Rollback => return None,
        }
        Some(self.ticket_scoped(kind, project_id, chat_id, work_scope_project_only))
    }

    fn ticket(&self, kind: Request, project_id: Option<&str>, chat_id: Option<&str>) -> WorkTicket {
        self.ticket_scoped(kind, project_id, chat_id, false)
    }

    fn ticket_scoped(
        &self,
        kind: Request,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        work_scope_project_only: bool,
    ) -> WorkTicket {
        WorkTicket {
            kind,
            project_id: project_id.map(str::to_owned),
            chat_id: chat_id.map(str::to_owned),
            work_scope_project_only,
            selection: self.selection,
            generation: self.generation(kind),
            work_id: self.selected.clone(),
        }
    }

    /// Only carry a live phase forward while the daemon's stored row is
    /// older. Phase events do not advance the record's persistent timestamp.
    pub fn apply_phase(&mut self, id: &str, ts_ms: u64, phase: String) {
        let prior = (self.selected.as_deref() == Some(id)).then(|| self.review_state()).flatten();
        let mut updated = false;
        if let Some(row) = self
            .list
            .iter_mut()
            .find(|r| r.id == id && r.updated_at_ms <= ts_ms)
        {
            row.phase.clone_from(&phase);
            updated = true;
        }
        if let Some(row) = self
            .detail
            .as_mut()
            .filter(|r| r.id == id && r.updated_at_ms <= ts_ms)
        {
            row.phase = phase;
            updated = true;
        }
        if updated {
            if self.selected.as_deref() == Some(id) {
                self.check_review_state(prior);
            }
            self.phase_times.insert(id.to_owned(), ts_ms);
        }
    }

    fn merge_record(
        phase_times: &mut HashMap<String, u64>,
        row: &mut WorkRecord,
        incoming: WorkRecord,
    ) {
        if incoming.updated_at_ms < row.updated_at_ms {
            return;
        }
        let mut next = incoming;
        if phase_times
            .get(&row.id)
            .is_some_and(|&ts| ts >= next.updated_at_ms)
        {
            next.phase = std::mem::take(&mut row.phase);
        } else {
            phase_times.remove(&row.id);
        }
        *row = next;
    }

    pub fn replace_list(&mut self, mut list: Vec<WorkRecord>, recovering: bool) {
        let prior = self.review_state();
        if recovering {
            self.revoke_review();
            self.phase_times.clear();
            self.detail = None;
            self.diff = None;
            self.last_rollback = None;
            self.live_usage = None;
            self.plan.clear();
            self.evidence.clear();
            self.workers.clear();
        } else {
            let mut prior: HashMap<_, _> = std::mem::take(&mut self.list)
                .into_iter()
                .map(|row| (row.id.clone(), row))
                .collect();
            let mut found = false;
            for item in &mut list {
                if let Some(old) = prior.remove(&item.id) {
                    let next = std::mem::replace(item, old);
                    Self::merge_record(&mut self.phase_times, item, next);
                }
                if self.selected.as_ref() == Some(&item.id) {
                    found = true;
                    self.detail = Some(item.clone());
                }
            }
            // GET /works is capped. An older selection can fall off the
            // returned page precisely when new child Works are created.
            if let Some(id) = self.selected.as_deref() {
                self.refresh.listed(id, found);
            }
            for removed in prior.keys() {
                if self.selected.as_ref() != Some(removed) {
                    self.phase_times.remove(removed);
                }
            }
        }
        self.refresh.completed(&list, crate::app::state::now_ms());
        self.list = list;
        self.check_review_state(prior);
    }

    pub fn upsert(&mut self, work: WorkRecord) {
        let prior = (self.selected.as_ref() == Some(&work.id)).then(|| self.review_state()).flatten();
        let row = if let Some(row) = self.list.iter_mut().find(|row| row.id == work.id) {
            Self::merge_record(&mut self.phase_times, row, work);
            row
        } else {
            self.list.push(work);
            self.list.last_mut().expect("a Work was just appended")
        };
        if self.selected.as_ref() == Some(&row.id) {
            self.detail = Some(row.clone());
            self.check_review_state(prior);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod safety;
    mod review;
    mod receipts;
    use crate::api::ApiError;
    use crate::api::dto::{RollbackWorkRequest, WorkDetailResponse, WorksResponse};
    use crate::app::{ConnPhase, apply};
    use serde_json::json;

    fn row(id: &str, updated_at_ms: u64) -> WorkRecord {
        serde_json::from_value(json!({
            "id": id, "parent_chat_id": "chat", "title": id, "prompt": "",
            "execution_tier": "standard", "budget_mode": {"mode":"unlimited"},
            "status": "running", "phase": "stored", "callback_policy": "report_on_complete",
            "checkpoint_seq": 0, "usage": {}, "pinned": false, "archived": false,
            "created_at_ms": 1, "updated_at_ms": updated_at_ms
        }))
        .unwrap()
    }

    fn selected() -> AppState {
        let mut app = AppState::default();
        app.conn.phase = ConnPhase::Ready;
        app.chat.chat_id = Some("chat".into());
        app.works.select("A".into());
        app.upsert_work(row("A", 10));
        app.upsert_work(row("B", 10));
        app.works.diff = Some(
            serde_json::from_value(json!({
                "work_id": "A", "checkpoint_seq": 42, "total_additions": 1, "total_deletions": 1,
                "files": (["x", "y"].map(|path| json!({
                    "rel_path": path, "kind": "modified", "before_sha256": "before",
                    "rollback_eligible": true,
                    "after_sha256": "after", "additions": 1, "deletions": 1,
                    "is_binary": false, "unified_diff": ""
                })))
            }))
            .unwrap(),
        );
        app
    }

    fn request(view: &mut WorkView, kind: Request) -> WorkTicket {
        view.begin(kind, None, Some("chat"), Some("A")).unwrap()
    }

    fn single_file() -> RollbackWorkRequest {
        RollbackWorkRequest {
            paths: Some(vec!["x".into()]),
            expected_checkpoint_seq: Some(42),
            ..Default::default()
        }
    }

    fn conflict(work_id: &str, path: &str) -> ApiError {
        ApiError::Api {
            status: 409,
            code: "work_rollback_conflict".into(),
            message: "conflict".into(),
            details: json!({"work_id": work_id, "conflicts": [{
                "rel_path": path, "expected_after_sha256": "after",
                "actual_current_sha256": "external", "before_sha256": "before"
            }]}),
        }
    }

    #[test]
    fn late_replies_and_failures_cannot_follow_selection_or_beat_newer_requests() {
        let mut state = selected();
        let list = request(&mut state.works, Request::List);
        let stale = request(&mut state.works, Request::Detail);
        let latest = request(&mut state.works, Request::Detail);
        let diff = request(&mut state.works, Request::Diff);
        let unauthorized = ApiError::Http {
            status: 401,
            body: String::new(),
        };
        assert!(
            stale
                .apply(&mut state, Err(unauthorized), apply::work_detail)
                .is_none()
        );
        assert_ne!(state.conn.phase, ConnPhase::Unauthorized);
        assert!(state.toasts.is_empty());
        assert!(latest.current(&state) && diff.current(&state));
        let change = request(&mut state.works, Request::Change);
        assert!(!latest.current(&state));
        state.works.evidence.push("A only".into());
        state.works.select("B".into());
        assert!(state.works.detail.is_none() && state.works.evidence.is_empty());
        state.works.select("A".into());
        assert!(!change.current(&state) && !diff.current(&state));
        assert!(list.current(&state));
        state.works.clear_for_chat();
        assert!(state.works.list.is_empty() && !list.current(&state));
        state.works.select("A".into());
        for kind in [
            Request::List,
            Request::Detail,
            Request::Diff,
            Request::Start,
            Request::Change,
            Request::Inject,
            Request::Control,
        ] {
            let first = request(&mut state.works, kind);
            let second = request(&mut state.works, kind);
            assert!(!first.current(&state) && second.current(&state));
            state.conn.resync_pending = Some(42);
            assert!(!second.current(&state));
            state.works.invalidate_requests();
            state.conn.resync_pending = None;
            assert!(!second.current(&state));
        }
    }

    #[test]
    fn details_never_reopen_approvals_or_regress_live_phase() {
        let mut state = selected();
        state.works.apply_phase("A", 20, "live".into());
        let approval = serde_json::from_value(json!({
            "seq": 1, "approval_id": "resolved", "scope_id": "A", "call_id": "call",
            "tool_name": "tool", "reason": "", "summary": "", "created_at_ms": 10
        }))
        .unwrap();
        apply::work_detail(
            &mut state,
            Ok(WorkDetailResponse {
                work: row("A", 11),
                pending_approvals: vec![approval],
            }),
        );
        assert!(state.approvals.is_empty());
        assert_eq!(state.selected_work().unwrap().phase, "live");
        apply::works(
            &mut state,
            Ok(WorksResponse {
                works: vec![row("A", 12)],
            }),
        );
        assert_eq!(state.works.list[0].phase, "live");
        state.upsert_work(row("A", 21));
        state.upsert_work(row("A", 8));
        assert_eq!(state.selected_work().unwrap().phase, "stored");
        assert_eq!(state.selected_work().unwrap().updated_at_ms, 21);
        apply::work_detail(
            &mut state,
            Ok(WorkDetailResponse {
                work: row("B", 66),
                pending_approvals: vec![],
            }),
        );
        assert_eq!(state.works.list.len(), 1);
        state.conn.resync_pending = Some(1);
        apply::works(
            &mut state,
            Ok(WorksResponse {
                works: vec![row("A", 1)],
            }),
        );
        assert_eq!(state.selected_work().unwrap().updated_at_ms, 1);
        assert!(state.works.diff.is_none());
    }

    #[test]
    fn single_file_force_requires_current_confirmation_and_preserves_original_scope() {
        let mut state = selected();
        let normal = single_file();
        let expected = RollbackWorkRequest {
            force: true,
            expected_conflicts: Some(vec![crate::api::dto::RollbackConflict {
                rel_path: "x".into(),
                before_sha256: Some("before".into()),
                expected_after_sha256: Some("after".into()),
                actual_current_sha256: Some("external".into()),
            }]),
            ..normal.clone()
        };
        assert!(
            state
                .works
                .begin_rollback(None, Some("chat"), "A", &expected)
                .is_none()
        );
        let ticket = state
            .works
            .begin_rollback(None, Some("chat"), "A", &normal)
            .unwrap();
        assert!(
            state
                .works
                .begin_rollback(None, Some("chat"), "A", &normal)
                .is_none()
        );
        ticket
            .apply(&mut state, Err(conflict("A", "x")), apply::rollback)
            .unwrap();
        let generation = state.works.rollback_generation();
        assert!(state.works.force_request(generation).is_none());
        state.works.arm(generation);
        assert_eq!(
            state.works.force_request(generation),
            Some(expected.clone())
        );
        let all = RollbackWorkRequest {
            paths: None,
            ..expected.clone()
        };
        assert!(
            state
                .works
                .begin_rollback(None, Some("chat"), "A", &all)
                .is_none()
        );
        let forced = state
            .works
            .begin_rollback(None, Some("chat"), "A", &expected)
            .unwrap();
        assert!(state.works.force_request(generation).is_none());
        forced
            .apply(&mut state, Err(conflict("A", "x")), apply::rollback)
            .unwrap();
        assert!(state.works.conflict.is_none());
    }

    #[test]
    fn invalid_or_superseded_conflicts_cannot_enable_force() {
        let mut state = selected();
        for case in 0..6 {
            let mut error = conflict("A", "x");
            let ApiError::Api {
                status,
                code,
                details,
                ..
            } = &mut error
            else {
                unreachable!()
            };
            match case {
                0 => *status = 500,
                1 => *code = "busy".into(),
                2 => details["work_id"] = json!("B"),
                3 => details["conflicts"] = json!([]),
                4 => details["conflicts"][0]["rel_path"] = json!("y"),
                _ => details["conflicts"][0]["expected_after_sha256"] = json!("stale"),
            }
            let t = state
                .works
                .begin_rollback(None, Some("chat"), "A", &single_file())
                .unwrap();
            let original = state.works.diff.clone().unwrap();
            t.apply(&mut state, Err(error), apply::rollback).unwrap();
            assert!(state.works.conflict.is_none());
            if case == 0 {
                // The malformed 500 may have followed a write. A historical
                // Diff alone cannot clear the warning.
                assert!(state.works.diff.is_none());
                apply::diff(&mut state, Ok(original));
                let generation = state.works.rollback_generation();
                assert!(state.works.rollback_request(generation, Some("x")).is_none());
                state.works.verify_uncertain_rollback(generation, "A");
            }
        }
        let t = state
            .works
            .begin_rollback(None, Some("chat"), "A", &single_file())
            .unwrap();
        t.apply(&mut state, Err(conflict("A", "x")), apply::rollback)
            .unwrap();
        let generation = state.works.rollback_generation();
        state.works.arm(generation);
        for case in 0..5 {
            let mut view = state.works.clone();
            match case {
                0 => view.dismiss_conflict(),
                1 => view.invalidate_requests(),
                2 => {
                    request(&mut view, Request::Diff);
                }
                3 => {
                    view.select("B".into());
                    view.select("A".into());
                }
                _ => {
                    request(&mut view, Request::Change);
                }
            }
            assert!(view.force_request(generation).is_none() && view.conflict.is_none());
        }
        let t = state
            .works
            .begin_rollback(None, Some("chat"), "A", &single_file())
            .unwrap();
        assert!(
            state
                .works
                .begin(Request::Diff, None, Some("chat"), Some("A"))
                .is_none()
        );
        state.works.invalidate_requests();
        assert!(
            t.apply(&mut state, Err(conflict("A", "x")), apply::rollback)
                .is_none()
        );
        assert!(state.works.conflict.is_none());
    }
}
