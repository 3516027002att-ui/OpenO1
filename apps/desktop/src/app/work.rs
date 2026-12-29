//! Work selection and request ordering stay independent of Rune and HTTP.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::api::dto::{
    PlanItemArg, TokenUsage, WorkContextStats, WorkDiffSummary, WorkRecord, WorkRollbackOutcome,
};
use crate::app::AppState;

pub mod injection;
pub(crate) mod transcript;
pub(crate) mod progress;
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

/// Currently executing tool call for the active Work, keyed by `(worker_id, call_id)`
/// so multi-worker `call_id` collisions can never clobber another worker's row.
#[derive(Debug, Clone)]
pub struct ActiveToolCall {
    pub call_id: String,
    pub worker_id: Option<String>,
    pub tool_name: String,
    pub summary: String,
    pub started_at: std::time::Instant,
}

const MAX_ACTIVE_WORK_CACHE: usize = 4;
const MAX_ACTIVE_REASONING_BYTES: usize = 1024 * 1024;
const MAX_ACTIVE_TOOLS: usize = 32;

#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveWorkSnapshot {
    pub transcript: transcript::Live,
    pub live_usage: Option<TokenUsage>,
    pub context_stats: Option<WorkContextStats>,
    pub plan: Vec<PlanItemArg>,
    pub plan_explanation: Option<String>,
    pub active_tools: BTreeMap<(Option<String>, String), ActiveToolCall>,
}

impl ActiveWorkSnapshot {
    fn is_empty(&self) -> bool {
        !self.transcript.reasoning.visible()
            && self.transcript.message.is_empty()
            && !self.transcript.streaming
            && self.live_usage.is_none()
            && self.context_stats.is_none()
            && self.plan.is_empty()
            && self.active_tools.is_empty()
    }

    fn reasoning_bytes(&self) -> usize {
        self.transcript.reasoning.byte_capacity()
    }

    pub fn insert_tool(&mut self, call: ActiveToolCall) {
        if self.active_tools.len() >= MAX_ACTIVE_TOOLS
            && let Some(first_key) = self.active_tools.keys().next().cloned()
        {
            self.active_tools.remove(&first_key);
        }
        self.active_tools
            .insert((call.worker_id.clone(), call.call_id.clone()), call);
    }

    pub fn remove_tool(&mut self, worker_id: Option<String>, call_id: &str) {
        self.active_tools.remove(&(worker_id, call_id.to_owned()));
    }
}

/// Bounded in-memory slot cache keeping up to 4 active Works' prefixes (`plan`,
/// `live_usage`, `context_stats`, `reasoning`, `active_tools`) so Chat-delegated
/// Works never drop their opening context before the user opens Workdesk.
#[derive(Debug, Clone, Default)]
pub struct ActiveWorkCache {
    entries: HashMap<String, ActiveWorkSnapshot>,
    order: VecDeque<String>,
    reasoning_bytes: usize,
}

impl ActiveWorkCache {
    pub(crate) fn get_mut(&mut self, work_id: &str) -> Option<&mut ActiveWorkSnapshot> {
        self.entries.get_mut(work_id)
    }

    pub(crate) fn entry_mut(&mut self, work_id: &str) -> &mut ActiveWorkSnapshot {
        if !self.entries.contains_key(work_id) {
            while self.entries.len() >= MAX_ACTIVE_WORK_CACHE {
                if let Some(old) = self.order.pop_front() {
                    if let Some(removed) = self.entries.remove(&old) {
                        self.reasoning_bytes =
                            self.reasoning_bytes.saturating_sub(removed.reasoning_bytes());
                    }
                } else {
                    break;
                }
            }
            self.order.push_back(work_id.to_owned());
            self.entries
                .insert(work_id.to_owned(), ActiveWorkSnapshot::default());
        } else if let Some(pos) = self.order.iter().position(|id| id == work_id) {
            self.order.remove(pos);
            self.order.push_back(work_id.to_owned());
        }
        self.entries
            .get_mut(work_id)
            .expect("entry just inserted")
    }

    pub(crate) fn save(&mut self, work_id: String, snap: ActiveWorkSnapshot) {
        if snap.is_empty() {
            return;
        }
        if let Some(prev) = self.entries.remove(&work_id) {
            self.reasoning_bytes = self.reasoning_bytes.saturating_sub(prev.reasoning_bytes());
        }
        let added = snap.reasoning_bytes();
        while self.entries.len() >= MAX_ACTIVE_WORK_CACHE
            || (self.reasoning_bytes + added > MAX_ACTIVE_REASONING_BYTES && !self.order.is_empty())
        {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if old == work_id {
                continue;
            }
            if let Some(removed) = self.entries.remove(&old) {
                self.reasoning_bytes =
                    self.reasoning_bytes.saturating_sub(removed.reasoning_bytes());
            }
        }
        self.order.retain(|id| id != &work_id);
        self.order.push_back(work_id.clone());
        self.reasoning_bytes = self.reasoning_bytes.saturating_add(added);
        self.entries.insert(work_id, snap);
    }

    pub(crate) fn take(&mut self, work_id: &str) -> Option<ActiveWorkSnapshot> {
        let removed = self.entries.remove(work_id)?;
        self.order.retain(|id| id != work_id);
        self.reasoning_bytes = self.reasoning_bytes.saturating_sub(removed.reasoning_bytes());
        Some(removed)
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.reasoning_bytes = 0;
    }

    pub(crate) fn recompute_bytes(&mut self) {
        self.reasoning_bytes = self.entries.values().map(ActiveWorkSnapshot::reasoning_bytes).sum();
    }
}

pub(crate) fn summarize_tool_args(tool_name: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let extracted = serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|val| {
            for key in ["cmd", "command", "path", "file_path", "rel_path", "query", "url", "title"] {
                if let Some(s) = val.get(key).and_then(serde_json::Value::as_str)
                    && !s.trim().is_empty()
                {
                    return Some(s.trim().to_owned());
                }
            }
            None
        })
        .unwrap_or_else(|| {
            if is_shell(tool_name) || !trimmed.starts_with('{') {
                trimmed.to_owned()
            } else {
                String::new()
            }
        });
    let line = extracted.lines().next().unwrap_or("").trim();
    let end = line.floor_char_boundary(line.len().min(120));
    if end < line.len() {
        format!("{}…", &line[..end])
    } else {
        line.to_owned()
    }
}

/// Only public completions observed for the selection. Worker call IDs can
/// collide, so use the ordered event sequence, not the model's call ID.
#[derive(Debug, Clone)]
pub struct WorkToolReceipt {
    pub seq: u64,
    pub name: String,
    pub success: bool,
    pub duration_ms: u64,
    pub output_preview: String,
    pub expanded: bool,
}

pub use openo1_protocol::{WorkCommandEvent as CommandEvent, is_shell_command as is_shell};

// The daemon owns history. Keep only a screenful of fallback receipts while
// disconnected or talking to a legacy host, even for indefinitely long runs.
pub(crate) const COMMAND_PAGE: usize = 64;

#[derive(Default, Debug, Clone)]
pub struct CommandTail {
    pub events: VecDeque<CommandEvent>,
    pub clipped: bool,
}

impl CommandTail {
    pub fn push(&mut self, event: CommandEvent) {
        if self.events.len() >= COMMAND_PAGE {
            self.events.pop_front();
            self.clipped = true;
        }
        self.events.push_back(event);
    }

    pub fn clear(&mut self) {
        self.events.clear();
        self.clipped = false;
    }
}

/// A Chat may stay open while the inspector shows all tasks in a project.
/// Keep the selection and the optional HTTP parent filter independent.
pub(crate) fn parent_filter(chat: Option<&str>, project_only: bool) -> Option<&str> {
    chat.filter(|_| !project_only)
}

impl crate::app::state::Nav {
    // Callers taking a mutable borrow of WorkView can still compute the
    // same scope as the HTTP request from disjoint navigation fields.
    pub(crate) fn work_parent<'a>(&self, chat_id: Option<&'a str>) -> Option<&'a str> {
        parent_filter(chat_id, self.work_scope_project_only || self.temporary)
    }
}

impl AppState {
    pub fn work_chat_filter(&self) -> Option<&str> {
        self.nav.work_parent(self.chat.chat_id.as_deref())
    }

    pub fn work_draft_owner(&self) -> (Option<String>, Option<String>) {
        (self.nav.work_project().clone(), self.work_chat_filter().map(str::to_owned))
    }

    pub fn work_in_scope(&self, work: &WorkRecord) -> bool {
        work_belongs(work, self.nav.work_project().as_deref(), self.work_chat_filter())
    }

    pub fn load_works_command(&self) -> crate::app::Command {
        crate::app::Command::LoadWorks {
            project_id: self.nav.work_project().clone(),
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
    workflow: Option<review::WorkflowCheckpoint>,
    review_hints: HashSet<String>,
    phase_times: HashMap<String, u64>,
    pub list: Vec<WorkRecord>,
    pub list_reduced: bool,
    pub next_after_id: Option<String>,
    extended: bool,
    pub detail_too_large: Option<u64>,
    pub selected: Option<String>,
    pub detail: Option<WorkRecord>,
    pub detail_loading: bool,
    pub detail_failed: bool,
    pub diff: Option<WorkDiffSummary>,
    pub diff_loading: bool,
    pub diff_error: Option<String>,
    pub live_usage: Option<TokenUsage>,
    pub context_stats: Option<WorkContextStats>,
    pub active_tools: BTreeMap<(Option<String>, String), ActiveToolCall>,
    pub(crate) active_cache: ActiveWorkCache,
    pub(crate) transcript: transcript::Live,
    pub(crate) pending_start: Option<transcript::PendingStart>,
    pub(crate) progress: progress::ProgressCache,
    pub conflict: Option<RollbackPrompt>,
    pending_rollback: Option<std::sync::Arc<receipts::Submission>>,
    notices: HashMap<String, Vec<RollbackNotice>>,
    pub last_rollback: Option<WorkRollbackOutcome>,
    pub plan: Vec<PlanItemArg>,
    pub plan_explanation: Option<String>,
    pub evidence: Vec<String>,
    pub tool_receipts: VecDeque<WorkToolReceipt>,
    pub command_events: CommandTail,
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
/// A list belongs to the actual project and optional parent filter. A hidden
/// temporary Chat is never a Work parent, even if it has a selected ID.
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
            && *state.nav.work_project() == self.project_id
            && state.work_chat_filter() == self.chat_id.as_deref()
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
    pub fn observe_tool(&mut self, receipt: WorkToolReceipt) {
        // This is a short, local tail, never an estimate of the total count.
        const MAX_RECEIPTS: usize = 8;
        if self.tool_receipts.len() == MAX_RECEIPTS {
            self.tool_receipts.pop_front();
        }
        self.tool_receipts.push_back(receipt);
    }

    pub fn selection_generation(&self) -> u64 {
        self.selection
    }

    pub fn clear_for_chat(&mut self) {
        self.injections.active.interrupt();
        if let Some(old_id) = self.selected.clone() {
            let snap = ActiveWorkSnapshot {
                transcript: std::mem::take(&mut self.transcript),
                live_usage: self.live_usage.take(),
                context_stats: self.context_stats.take(),
                plan: std::mem::take(&mut self.plan),
                plan_explanation: self.plan_explanation.take(),
                active_tools: std::mem::take(&mut self.active_tools),
            };
            self.active_cache.save(old_id, snap);
        } else {
            self.transcript.park();
        }
        *self = Self {
            injections: std::mem::take(&mut self.injections),
            transcript: std::mem::take(&mut self.transcript),
            active_cache: std::mem::take(&mut self.active_cache),
            // Independent of selection. Lookup checks the Work, project and parent.
            progress: std::mem::take(&mut self.progress),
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
        if let Some(old_id) = self.selected.take() {
            if !self.list.iter().any(|item| item.id == old_id) {
                self.phase_times.remove(&old_id);
            }
            let snap = ActiveWorkSnapshot {
                transcript: std::mem::take(&mut self.transcript),
                live_usage: self.live_usage.take(),
                context_stats: self.context_stats.take(),
                plan: std::mem::take(&mut self.plan),
                plan_explanation: self.plan_explanation.take(),
                active_tools: std::mem::take(&mut self.active_tools),
            };
            self.active_cache.save(old_id, snap);
        }
        let restored = self.active_cache.take(&work_id);
        if let Some(snap) = restored {
            self.transcript = snap.transcript;
            self.live_usage = snap.live_usage;
            self.context_stats = snap.context_stats;
            self.plan = snap.plan;
            self.plan_explanation = snap.plan_explanation;
            self.active_tools = snap.active_tools;
        } else {
            if !self.transcript.for_task(&work_id) {
                self.transcript = Default::default();
            }
            self.live_usage = None;
            self.context_stats = None;
            self.plan.clear();
            self.plan_explanation = None;
            self.active_tools.clear();
        }
        self.selected = Some(work_id);
        self.progress.restore(self.list.iter().find(|w| self.selected.as_ref() == Some(&w.id)));
        self.reviewed = None;
        self.workflow = None;
        self.detail = None;
        self.detail_loading = false;
        self.detail_failed = false;
        self.detail_too_large = None;
        self.diff = None;
        self.diff_loading = false;
        self.diff_error = None;
        self.refresh.forget_detail();
        self.refresh.forget_diff();
        self.last_rollback = None;
        self.evidence.clear();
        self.tool_receipts.clear();
        self.command_events.clear();
        self.workers.clear();
        self.dismiss_conflict();
    }

    /// A recovery barrier invalidates callbacks, including a pending force
    /// confirmation, even if the selected Work ID has not changed.
    pub fn invalidate_requests(&mut self) {
        self.workflow = None;
        self.transcript.interrupt();
        self.pending_start = None;
        self.injections.active.interrupt();
        self.selection = self.selection.wrapping_add(1);
        self.list_generation = self.list_generation.wrapping_add(1);
        self.loading = false;
        self.detail_loading = false;
        self.diff_loading = false;
        self.diff_error = None;
        self.live_usage = None;
        self.context_stats = None;
        self.active_tools.clear();
        self.active_cache.clear();
        self.refresh = Refresh::default();
        self.revoke_review();
        self.diff = None;
        self.dismiss_conflict();
    }

    pub fn discard_oversized_detail(&mut self, limit: u64) {
        self.workflow = None;
        self.transcript = Default::default();
        self.detail_too_large = Some(limit);
        self.detail = None;
        self.control_generation = self.control_generation.wrapping_add(1);
        self.workers.clear();
        self.plan.clear();
        self.plan_explanation = None;
        self.evidence.clear();
        self.tool_receipts.clear();
        self.command_events.clear();
        self.live_usage = None;
        self.context_stats = None;
        self.active_tools.clear();
        self.diff_error = None;
        self.last_rollback = None;
        self.detail_loading = false;
        self.detail_failed = true;
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.diff_loading = false;
        self.diff = None;
        self.revoke_review();
        self.dismiss_conflict();
        self.refresh.forget_diff();
        self.refresh.forget_detail();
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

    /// A continuation must not displace a list refresh or consume queued SSE
    /// changes. The shared generation also invalidates it on scope changes.
    pub(crate) fn begin_more(
        &mut self,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        project_only: bool,
    ) -> Option<WorkTicket> {
        if self.loading || self.next_after_id.is_none() {
            return None;
        }
        self.list_generation = self.list_generation.wrapping_add(1);
        self.loading = true;
        self.error = None;
        Some(self.ticket_scoped(Request::List, project_id, chat_id, project_only))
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
            chat_id: parent_filter(chat_id, work_scope_project_only).map(str::to_owned),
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
        if incoming.permission_revision < row.permission_revision
            || (incoming.permission_revision == row.permission_revision
                && incoming.updated_at_ms < row.updated_at_ms)
        {
            return;
        }
        if incoming.compact && !row.compact
                && incoming.updated_at_ms == row.updated_at_ms
                && incoming.status == row.status
                && incoming.phase == row.phase
                && incoming.checkpoint_seq == row.checkpoint_seq
                && incoming.checkpoint_sha256 == row.checkpoint_sha256
                && incoming.permission_tier == row.permission_tier
                && incoming.max_permission_tier == row.max_permission_tier
                && incoming.permission_revision == row.permission_revision
        {
            // Sidebar preferences are independent of execution timestamps.
            row.pinned = incoming.pinned;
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

    pub(crate) fn first_page(
        &mut self,
        list: Vec<WorkRecord>,
        next_after_id: Option<String>,
        recovering: bool,
    ) {
        // Keep the tail on background refresh only if it still overlaps the
        // new head. A gap requires a fresh cursor rather than skipped rows.
        self.extended = self.extended && !recovering && next_after_id.as_ref()
            .is_some_and(|id| self.list.iter().any(|row| &row.id == id));
        if !self.extended {
            self.next_after_id = next_after_id;
        }
        self.replace_list(list, recovering);
    }

    pub(crate) fn append_page(&mut self, rows: Vec<WorkRecord>, next_after_id: Option<String>) {
        // Existing rows may have been updated via SSE, an independent detail
        // request, or a write. Never replace them with an older list snapshot.
        // Index only the incoming page to keep scratch space O(page size).
        let mut new_ids: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
        for row in &self.list {
            new_ids.remove(&row.id);
        }
        self.list.extend(rows.into_iter().filter(|row| new_ids.remove(&row.id)));
        super::sidebar_order::order(&mut self.list);
        self.next_after_id = next_after_id;
        self.extended = true;
    }

    pub(crate) fn pinned(&mut self, id: &str, pinned: bool) {
        if let Some(detail) = self.detail.as_mut().filter(|w| w.id == id) {
            detail.pinned = pinned;
        }
        let retained = super::sidebar_order::repin(&mut self.list, &mut self.next_after_id, id, pinned);
        if self.loading || !retained {
            // A list read begun before PATCH can otherwise revert the pin.
            self.list_generation = self.list_generation.wrapping_add(1);
            self.loading = false;
            self.refresh.changed();
        }
    }

    pub(crate) fn reset_cursor(&mut self) {
        self.next_after_id = None;
        self.extended = false;
    }

    pub fn replace_list(&mut self, mut list: Vec<WorkRecord>, recovering: bool) {
        let prior = self.review_state();
        if recovering {
            self.revoke_review();
            self.workflow = None;
            self.phase_times.clear();
            self.progress.clear();
            self.detail = None;
            self.diff = None;
            self.last_rollback = None;
            self.live_usage = None;
            self.context_stats = None;
            self.active_tools.clear();
            self.active_cache.clear();
            self.plan.clear();
            self.plan_explanation = None;
            self.evidence.clear();
            self.tool_receipts.clear();
            self.command_events.clear();
            self.workers.clear();
        } else {
            // Index only the new head. Retain any previously paged tail in
            // its existing order without cloning full records or result JSON.
            let mut head = list.iter().enumerate()
                .map(|(i, row)| (row.id.clone(), i)).collect::<HashMap<_, _>>();
            let old = std::mem::take(&mut self.list);
            for row in old {
                if let Some(index) = head.remove(&row.id) {
                    let item = &mut list[index];
                    let incoming = std::mem::replace(item, row);
                    Self::merge_record(&mut self.phase_times, item, incoming);
                } else if self.extended {
                    list.push(row);
                } else if self.selected.as_ref() != Some(&row.id) {
                    self.phase_times.remove(&row.id);
                }
            }
            if let Some(id) = self.selected.as_deref() {
                let row = list.iter().find(|item| item.id == id);
                self.refresh.listed(id, row.is_some_and(|item| !item.compact));
                if let Some(item) = row.filter(|_| self.detail_too_large.is_none()) {
                    if !item.compact {
                        self.detail = Some(item.clone());
                    } else if self.detail.as_ref().is_some_and(|detail| {
                        detail.updated_at_ms < item.updated_at_ms || detail.status != item.status
                            || detail.phase != item.phase || detail.checkpoint_seq != item.checkpoint_seq
                            || detail.checkpoint_sha256 != item.checkpoint_sha256
                            || detail.permission_tier != item.permission_tier
                            || detail.max_permission_tier != item.max_permission_tier
                            || detail.permission_revision != item.permission_revision
                    }) {
                        self.detail = None;
                        self.refresh.request_detail();
                    }
                }
            }
        }
        self.refresh.completed(&list, crate::app::state::now_ms());
        self.list = list;
        self.progress.restore(self.detail.as_ref());
        if let Some(work) = &self.detail {
            self.transcript.reconcile(work);
        }
        self.check_review_state(prior);
    }

    pub fn upsert(&mut self, mut work: WorkRecord) {
        let prior = (self.selected.as_ref() == Some(&work.id)).then(|| self.review_state()).flatten();
        let row = if let Some(row) = self.list.iter_mut().find(|row| row.id == work.id) {
            // A detail or execution reply can predate a pin receipt. Only
            // list snapshots and validated pin writes change its placement.
            work.pinned = row.pinned;
            Self::merge_record(&mut self.phase_times, row, work);
            row
        } else {
            self.list.push(work);
            self.list.last_mut().expect("a Work was just appended")
        };
        if self.selected.as_ref() == Some(&row.id) && self.detail_too_large.is_none() {
            if row.compact {
                // A newer summary overtook this detail request. Fetch again
                // without turning the incomplete row into a writable detail.
                self.refresh.request_detail();
                return;
            }
            self.progress.restore(Some(row));
            self.transcript.reconcile(row);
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

    #[test]
    fn sidebar_contract_unpinning_a_cursor_keeps_all_rows_and_archive_groups() {
        let mut view = WorkView::default();
        let mut early = row("early", 2);
        let mut last = row("cursor", 1);
        early.pinned = true;
        last.pinned = true;
        view.first_page(vec![early, last], Some("cursor".into()), false);
        view.pinned("cursor", false);
        assert_eq!(view.next_after_id.as_deref(), Some("early"));
        let mut archived = row("archived", 9);
        archived.archived = true;
        archived.pinned = true;
        view.append_page(vec![row("new", 5), row("cursor", 1), archived], None);
        let ids = |v: &WorkView| v.list.iter().map(|w| w.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&view), ["early", "new", "cursor", "archived"]);
        view.pinned("early", false);
        assert_eq!(ids(&view), ["new", "early", "cursor", "archived"]);
        view.pinned("cursor", true);
        view.upsert(row("cursor", 1));
        assert!(view.list[0].pinned && view.list[0].id == "cursor");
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
                independent_workflow: None,
                context_stats: None,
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
                independent_workflow: None,
                context_stats: None,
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
