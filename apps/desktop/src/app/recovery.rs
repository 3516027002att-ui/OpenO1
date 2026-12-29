//! Recovery uses one immutable selection. Errors have exactly the same
//! validity rules as successes. Validation and index building run off the
//! UI thread, leaving no fallible operation between installation and commit.

use crate::api::dto::{
    ApprovalsListResponse, ChatNodeWindow, ChatOutlineResponse, DesktopLeaseResponse,
    WorkDetailResponse, WorkDiffSummary, WorksResponse,
};
use crate::api::{ApiError, Client};
use crate::app::branches::IndexedTree;
use crate::app::window::{PAGE_SIZE, WindowRequest, validate_page, validate_replacement};
use crate::app::{AppState, ConnPhase, ToastKind, apply};
use crate::features;

#[derive(Debug, Clone)]
pub struct Recovery {
    pub latest: u64,
    generation: u64,
    chat_generation: u64,
    window_generation: u64,
    work_generation: u64,
    rollback_generation: u64,
    work_write_revision: u64,
    approvals_generation: u64,
    lease_generation: u64,
    project_id: Option<String>,
    temporary: bool,
    chat_id: Option<String>,
    work_project_only: bool,
    branch_id: Option<String>,
    work_id: Option<String>,
    position: WindowRequest,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Retired,
    SelectionChanged,
    Current,
}

impl Recovery {
    pub fn begin(app: &mut AppState, visible: std::ops::Range<usize>) -> Option<Self> {
        let latest = app.conn.resync_pending?;
        if app.conn.resync_in_flight {
            return None;
        }
        app.conn.resync_in_flight = true;
        app.conn.resync_generation = app.conn.resync_generation.wrapping_add(1);
        app.conn.resync_retry_at_ms = 0;
        Some(Self {
            latest,
            generation: app.conn.resync_generation,
            chat_generation: app.chat.generation,
            window_generation: app.chat.window_generation,
            work_generation: app.works.selection_generation(),
            rollback_generation: app.works.rollback_generation(),
            work_write_revision: app.works.writes.revision,
            approvals_generation: app.approvals_generation,
            lease_generation: app.lease_generation,
            project_id: app.nav.work_project().clone(),
            temporary: app.nav.temporary,
            chat_id: app.chat.chat_id.clone(),
            work_project_only: app.nav.work_scope_project_only,
            branch_id: app.chat.branch_id.clone(),
            work_id: app.works.selected.clone(),
            position: app.chat.refresh_request(visible),
        })
    }

    pub fn status(&self, app: &AppState) -> Status {
        if app.conn.resync_generation != self.generation
            || app.conn.resync_pending != Some(self.latest)
            || !app.conn.resync_in_flight
        {
            Status::Retired
        } else if app.chat.generation != self.chat_generation
            || app.chat.window_generation != self.window_generation
            || *app.nav.work_project() != self.project_id
            || app.chat.chat_id != self.chat_id
            || app.nav.work_scope_project_only != self.work_project_only
            || app.nav.temporary != self.temporary
            || app.chat.branch_id != self.branch_id
            || app.works.selected != self.work_id
            || app.works.selection_generation() != self.work_generation
            // A POST admitted before recovery can settle after the Diff GET.
            // Reject the old group once and refetch with the new generation.
            || app.works.rollback_generation() != self.rollback_generation
            || app.works.writes.revision != self.work_write_revision
            || app.approvals_generation != self.approvals_generation
            || app.lease_generation != self.lease_generation
        {
            Status::SelectionChanged
        } else {
            Status::Current
        }
    }

    fn work_parent(&self) -> Option<&str> {
        super::work::parent_filter(self.chat_id.as_deref(), self.work_project_only || self.temporary)
    }

    pub fn fetch(&self, client: &Client) -> Result<Snapshots, ApiError> {
        let chat = self.chat_id.as_deref()
            .map(|id| View::read(self.fetch_chat(client, id)))
            .transpose()?;

        let works = View::read(features::works::list(client, self.project_id.as_deref(), self.work_parent(), None))?;
        let selected = if let Some(id) = self.work_id.as_deref() {
            Some(match View::read(features::works::get(client, id))? {
                View::Ready(detail) => View::Ready((detail, View::read(features::works::diff(client, id))?)),
                View::TooLarge { limit } => View::TooLarge { limit },
            })
        } else {
            None
        };
        let empty = WorksResponse { works: Vec::new() };
        let rows = match &works {
            View::Ready(page) => &page.rows,
            View::TooLarge { .. } => &empty,
        };
        match selected.as_ref() {
            Some(View::TooLarge { .. }) => self.validate_list(rows)?,
            Some(View::Ready(item)) => self.validate_works(rows, Some(item))?,
            None => self.validate_works(rows, None)?,
        }
        let approvals = features::approvals::list_pending(client)?;
        let lease = features::system::lease(client)?;
        Ok(Snapshots { chat, works, selected, approvals, lease })
    }

    fn fetch_chat(&self, client: &Client, id: &str) -> Result<ChatSnapshot, ApiError> {
        // The active branch can change on another client. Shared ancestors
        // need not have the same branch ID as the requested page.
        let tree = features::chat::tree(client, id, true)?;
        if tree.chat_id != id || tree.active_branch_id.is_empty() {
            return Err(ApiError::Invalid("恢复快照的会话树标识不一致".into()));
        }
        let branch = Some(tree.active_branch_id.as_str());
        let outline = features::chat::outline(client, id, branch)?;
        if outline.chat_id != id {
            return Err(ApiError::Invalid("恢复快照的大纲标识不一致".into()));
        }
        let request = self.position_in(&outline);
        let cursor = request.replacement_cursor().ok_or_else(|| ApiError::Invalid("恢复窗口参数无效".into()))?;
        let page = features::chat::node_window(client, id, branch, cursor, PAGE_SIZE)?;
        ChatSnapshot::prepare(id, request, page, outline, tree.into())
    }

    /// Only an exact, structured tombstone can retire a selection. A missing
    /// route, branch, checkpoint, or any other entity is still a failed GET.
    pub fn retire_missing(&self, app: &mut AppState, error: &ApiError) -> bool {
        let ApiError::Api { status: 404, code, details, .. } = error else { return false };
        if code != "not_found" || self.status(app) != Status::Current {
            return false;
        }
        let Some(id) = details.get("id").and_then(|v| v.as_str()).filter(|id| !id.is_empty()) else {
            return false;
        };
        match details.get("entity").and_then(|v| v.as_str()) {
            Some("chat") if self.chat_id.as_deref() == Some(id) => {
                app.forget_chat_writes(id);
                app.chat.select(None, None);
                app.chats.retain(|chat| chat.id != id);
                if self.work_parent().is_some() {
                    app.works.clear_for_chat();
                }
                app.toast(ToastKind::Warning, "当前会话已不存在，已退出该会话");
            }
            Some("work") if self.work_id.as_deref() == Some(id) => {
                app.works.injections.forget_work(id);
                app.displays.works.remove(id);
                app.works.transcript = Default::default();
                app.works.clear_for_chat();
                app.toast(ToastKind::Warning, "所选 Work 已不存在，已取消选择");
            }
            _ => return false,
        }
        app.conn.resync_in_flight = false;
        app.conn.resync_retry_at_ms = 0;
        app.conn.resync_attempts = 0;
        true
    }

    fn position_in(&self, outline: &ChatOutlineResponse) -> WindowRequest {
        if let WindowRequest::Around { node_id, depth } = &self.position
            && outline.items.iter().any(|item| item.depth == *depth && item.id == *node_id)
        {
            return self.position.clone();
        }
        WindowRequest::Latest
    }

    fn validate_list(&self, list: &WorksResponse) -> Result<(), ApiError> {
        if list.works.iter().any(|w| !super::work::work_belongs(w, self.project_id.as_deref(), self.work_parent())) {
            return Err(ApiError::Invalid("恢复快照的 Work 列表归属不一致".into()));
        }
        Ok(())
    }

    fn validate_works(&self, list: &WorksResponse, selected: Option<&WorkSnapshot>) -> Result<(), ApiError> {
        let belongs = |w: &crate::api::dto::WorkRecord| {
            super::work::work_belongs(w, self.project_id.as_deref(), self.work_parent())
        };
        let matching = match (self.work_id.as_deref(), selected) {
            (None, None) => true,
            (Some(id), Some((detail, diff))) => {
                detail.work.id == id && belongs(&detail.work) && match diff {
                    View::Ready(diff) => diff.work_id == id,
                    View::TooLarge { .. } => true,
                }
            }
            _ => false,
        };
        self.validate_list(list)?;
        if !matching {
            return Err(ApiError::Invalid("恢复快照中的 Work、所属会话或 Diff 不一致".into()));
        }
        Ok(())
    }

    /// The adapter checks status before handling *any* result and runs this
    /// commit in the same update. No partial result escapes the worker.
    pub fn commit(self, app: &mut AppState, snapshots: Snapshots) {
        debug_assert_eq!(self.status(app), Status::Current);
        if let Some(View::TooLarge { limit }) = &snapshots.chat {
            // Retain the chat identity and park its draft, but never display
            // an unverified branch or let its composer target a different one.
            app.chat.select(self.chat_id.clone(), None);
            app.chat.error = Some(format!(
                "会话快照超过 {} MiB，原分支草稿已保留。可单独重新加载最新消息。",
                limit / (1024 * 1024)
            ));
        } else if let Some(View::Ready(snapshot)) = snapshots.chat {
            if app.chat.branch_id.as_ref() != Some(&snapshot.page.branch_id) {
                app.chat.switch_branch(snapshot.page.branch_id.clone());
            }
            if matches!(self.position, WindowRequest::Around { .. }) && snapshot.target.is_none() {
                app.toast(ToastKind::Info, "原来阅读的消息已不在当前分支，已显示最新消息");
            }
            app.chat.invalidate_window();
            app.chat.stale = false;
            app.chat.error = None;
            if app.conn.resync_replaces_transients() {
                app.chat.clear_transient_turns();
            }
            app.chat.reconcile_recovery(
                snapshot.tree.streaming_turn_id.as_deref(),
                snapshot.tree.streaming_turn_start_seq,
                self.latest,
            );
            if let Some(chat) = app.chats.iter_mut().find(|c| c.id == snapshot.page.chat_id) {
                chat.active_branch_id.clone_from(&snapshot.page.branch_id);
                chat.active_leaf_node_id.clone_from(&snapshot.tree.active_leaf_node_id);
            }
            app.chat.replace_page(snapshot.page, snapshot.target);
            app.chat.replace_outline(snapshot.outline.items);
            app.chat.replace_tree(snapshot.tree);
        }

        app.works.invalidate_requests();
        // replace_list uses this flag to discard a stale plan, diff and
        // live phase. Do not clear the barrier before installing the group.
        match snapshots.works {
            View::Ready(page) => { apply::work_page(app, Ok(page)); }
            View::TooLarge { limit } => {
                app.works.replace_list(Vec::new(), true);
                app.works.list_reduced = false;
                app.works.reset_cursor();
                app.works.error = Some(format!(
                    "单条任务记录超过 {} MiB。请缩小到具体项目或会话后重试。", limit / (1024 * 1024)
                ));
            }
        }
        match snapshots.selected {
            Some(View::Ready((detail, diff))) => {
                app.works.detail_too_large = None;
                apply::work_detail(app, Ok(detail));
                apply::diff(app, match diff {
                    View::Ready(diff) => Ok(diff),
                    View::TooLarge { limit } => Err(ApiError::ResponseTooLarge { limit }),
                });
            }
            Some(View::TooLarge { limit }) => app.works.discard_oversized_detail(limit),
            None => {}
        }
        if app.conn.resync_replaces_transients() {
            app.resolved_approvals.clear();
        }
        app.install_approvals(snapshots.approvals);
        app.set_lease(snapshots.lease.lease);
        app.lease_stale = false;

        let conn = &mut app.conn;
        conn.bootstrap_pending = true;
        conn.recovered_work_selection = Some(app.works.selection_generation());
        conn.applied_seq = self.latest;
        conn.has_applied_cursor = true;
        conn.commit_epoch();
        conn.received_seq = self.latest;
        conn.latest_seq = self.latest;
        conn.resync_pending = None;
        conn.resync_in_flight = false;
        conn.resync_rediscover = false;
        conn.last_resync_seq = Some(self.latest);
        conn.resync_retry_at_ms = 0;
        conn.last_error = None;
        conn.phase = ConnPhase::Connecting;
    }
}

/// Only an explicit local size ceiling can replace a view with an error
/// in the atomic group. Never commit a partial transport or decode failure.
enum View<T> {
    Ready(T),
    TooLarge { limit: u64 },
}

impl<T> View<T> {
    fn read(result: Result<T, ApiError>) -> Result<Self, ApiError> {
        match result {
            Ok(value) => Ok(Self::Ready(value)),
            Err(ApiError::ResponseTooLarge { limit }) => Ok(Self::TooLarge { limit }),
            Err(error) => Err(error),
        }
    }
}

type WorkSnapshot = (WorkDetailResponse, View<WorkDiffSummary>);

pub struct Snapshots {
    chat: Option<View<ChatSnapshot>>,
    works: View<features::works::WorkPage>,
    selected: Option<View<WorkSnapshot>>,
    approvals: ApprovalsListResponse,
    lease: DesktopLeaseResponse,
}

#[cfg(test)]
impl Snapshots {
    pub(super) fn work_only(work: crate::api::dto::WorkRecord, diff: WorkDiffSummary) -> Self {
        Self {
            chat: None,
            works: View::Ready(features::works::WorkPage {
                rows: WorksResponse { works: vec![work.clone()] }, next_after_id: None, compact: false, reduced: false,
            }),
            selected: Some(View::Ready((WorkDetailResponse { work, pending_approvals: vec![], independent_workflow: None, context_stats: None }, View::Ready(diff)))),
            approvals: ApprovalsListResponse { approvals: vec![] },
            lease: DesktopLeaseResponse { lease: crate::api::dto::DesktopLeaseState::Free },
        }
    }
}

struct ChatSnapshot {
    page: ChatNodeWindow,
    target: Option<String>,
    outline: ChatOutlineResponse,
    tree: IndexedTree,
}

impl ChatSnapshot {
    fn prepare(id: &str, request: WindowRequest, page: ChatNodeWindow,
               outline: ChatOutlineResponse, tree: IndexedTree) -> Result<Self, ApiError> {
        validate_page(&page, id, Some(&tree.active_branch_id))?;
        let target = validate_replacement(&request, &page)?;
        let items = &outline.items;
        // The outline has no branch field at the top level. Check the actual
        // lineage and leaf instead of treating every ancestor as branch-local.
        if tree.chat_id != id || outline.chat_id != id
            || tree.streaming_turn_id.as_ref().is_some_and(|id| id.trim().is_empty())
            || tree.streaming_turn_start_seq == Some(0)
            || (tree.streaming_turn_start_seq.is_some() && tree.streaming_turn_id.is_none())
            || items.len() != page.total_in_lineage as usize
            || items.last().map(|i| &i.id) != tree.active_leaf_node_id.as_ref()
            || !items.windows(2).all(|pair| {
                pair[0].depth.checked_add(1) == Some(pair[1].depth)
                    && pair[1].parent_id.as_ref() == Some(&pair[0].id)
            })
        {
            return Err(ApiError::Invalid("会话树、大纲与消息窗口不一致，正在重新获取".into()));
        }
        if let Some(first) = page.nodes.first() {
            let start = items.partition_point(|i| i.depth < first.depth);
            let end = start + page.nodes.len();
            if end > items.len() || page.has_more_before != (start > 0)
                || page.has_more_after != (end < items.len())
                || !items[start..end].iter().zip(&page.nodes).all(|(i,n)| {
                    i.id == n.id && i.depth == n.depth && i.parent_id == n.parent_id && i.branch_id == n.branch_id
                })
            {
                return Err(ApiError::Invalid("消息窗口已不在当前大纲中".into()));
            }
        }
        Ok(Self { page, target, outline, tree })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{ChatOutlineItem, ChatTreeView, DesktopLeaseState, WorkRecord};
    use crate::app::window::fixture_node;
    use serde_json::json;

    fn recovering() -> AppState {
        let mut app = AppState::default();
        app.chat.select(Some("a".into()), Some("old".into()));
        app.chat.stale = true;
        app.conn.applied_seq = 900;
        app.conn.has_applied_cursor = true;
        app.conn.applied_epoch = Some("old".into());
        app.conn.stream_epoch = Some("new".into());
        app.conn.resync_pending = Some(0);
        app
    }

    fn parts() -> (ChatNodeWindow, ChatOutlineResponse, ChatTreeView) {
        let n = fixture_node(0);
        let outline = ChatOutlineResponse {
            chat_id: "a".into(),
            items: vec![ChatOutlineItem {
                id: n.id.clone(), depth: n.depth, branch_id: n.branch_id.clone(), parent_id: None,
                seq: n.seq, role: n.role, preview_text: String::new(), has_attachments: false,
                annotation_count: 0, reaction_count: 0, created_at_ms: 0,
            }],
        };
        let tree = ChatTreeView {
            chat_id: "a".into(), active_branch_id: "main".into(),
            streaming_turn_id: None, streaming_turn_start_seq: None,
            branch_usage: None, context_stats: None,
            active_leaf_node_id: Some(n.id.clone()), branches: vec![], nodes: vec![],
        };
        let page = ChatNodeWindow {
            chat_id: "a".into(), branch_id: "main".into(), nodes: vec![n],
            total_in_lineage: 1, has_more_before: false, has_more_after: false,
        };
        (page, outline, tree)
    }

    #[test]
    fn recovery_distinguishes_a_final_answer_from_an_interrupted_or_replaced_stream() {
        for (changed, final_reply, current, expected) in [
            (false, true, None, Some("t")),
            (true, true, None, None),
            (false, false, None, None),
            (false, true, Some("next"), Some("next")),
            (false, false, Some("t"), Some("t")),
        ] {
            let mut app = recovering();
            app.chat.select(Some("a".into()), Some("main".into()));
            app.chat.live = Some(crate::app::state::LiveTurn {
                turn_id: Some("t".into()), final_reply, active: !final_reply,
                reasoning: crate::app::thinking::Reasoning::interrupted(), message: "body".into(), ..Default::default()
            });
            if !changed { app.conn.stream_epoch.clone_from(&app.conn.applied_epoch); }
            let ticket = Recovery::begin(&mut app, 0..0).unwrap();
            let (page, outline, mut tree) = parts();
            tree.streaming_turn_id = current.map(str::to_owned);
            let chat = ChatSnapshot::prepare("a", WindowRequest::Latest, page, outline, tree.into()).unwrap();
            ticket.commit(&mut app, Snapshots {
                chat: Some(View::Ready(chat)), works: View::Ready(features::works::WorkPage { rows: WorksResponse { works: vec![] }, next_after_id: None, compact: false, reduced: false }), selected: None,
                approvals: ApprovalsListResponse { approvals: vec![] },
                lease: DesktopLeaseResponse { lease: DesktopLeaseState::Free },
            });
            let live = app.chat.live.as_ref();
            assert_eq!(live.and_then(|l| l.turn_id.as_deref()), expected);
            assert_eq!(live.is_some_and(|l| l.active), current.is_some());
            assert_eq!(live.is_some_and(|l| l.message == "body"), expected == Some("t"));
            assert_eq!(app.chat.recent_reasoning.get("t").is_some_and(|r| r.incomplete), !changed && expected != Some("t"));
        }
    }

    #[test]
    fn unqualified_positive_cursor_only_discards_transient_turns_on_resync() {
        let mut app = recovering();
        app.conn.applied_epoch = None;
        app.conn.resync_pending = None;
        assert!(!app.conn.resync_replaces_transients());
        app.conn.resync_pending = Some(1);
        app.conn.applied_seq = 0;
        assert!(!app.conn.resync_replaces_transients());
        app.conn.applied_seq = 900;
        assert!(app.conn.resync_replaces_transients());
        app.chat.select(Some("a".into()), Some("main".into()));
        app.chat.live = Some(crate::app::state::LiveTurn {
            turn_id: Some("old".into()), final_reply: true, message: "old".into(), ..Default::default()
        });
        app.composer.branch_from = Some("draft-parent".into());
        let key = ("a".to_owned(), "main".to_owned());
        app.saved_drafts.entry(key.clone()).or_default().content = "draft".into();
        let ticket = Recovery::begin(&mut app, 0..0).unwrap();
        let (page, outline, tree) = parts();
        let chat = ChatSnapshot::prepare("a", WindowRequest::Latest, page, outline, tree.into()).unwrap();
        ticket.commit(&mut app, Snapshots {
            chat: Some(View::Ready(chat)), works: View::Ready(features::works::WorkPage { rows: WorksResponse { works: vec![] }, next_after_id: None, compact: false, reduced: false }), selected: None,
            approvals: ApprovalsListResponse { approvals: vec![] },
            lease: DesktopLeaseResponse { lease: DesktopLeaseState::Free },
        });
        assert!(app.chat.live.is_none() && app.chat.recent_reasoning.get("old").is_none());
        assert_eq!(app.composer.branch_from.as_deref(), Some("draft-parent"));
        assert_eq!(app.saved_drafts[&key].content, "draft");
        assert_eq!(app.conn.applied_seq, 1);
        assert_eq!(app.conn.applied_epoch.as_deref(), Some("new"));
    }

    #[test]
    fn new_active_branch_and_zero_cursor_commit_only_as_one_complete_group() {
        let mut app = recovering();
        app.chat.nodes = vec![fixture_node(2)];
        app.chat.has_more_after = true;
        app.works.evidence = vec!["old".into()];
        let ticket = Recovery::begin(&mut app, 0..1).unwrap();
        assert!(Recovery::begin(&mut app, 0..1).is_none());
        let (page, outline, tree) = parts();
        let position = ticket.position_in(&outline);
        assert_eq!(position, WindowRequest::Latest);
        let chat = ChatSnapshot::prepare("a", position, page, outline, tree.into()).unwrap();
        assert_eq!(app.conn.applied_seq, 900);
        assert_eq!(app.conn.applied_epoch.as_deref(), Some("old"));
        assert_eq!(app.chat.branch_id.as_deref(), Some("old"));
        ticket.commit(&mut app, Snapshots {
            chat: Some(View::Ready(chat)), works: View::Ready(features::works::WorkPage { rows: WorksResponse { works: vec![] }, next_after_id: None, compact: false, reduced: false }), selected: None,
            approvals: ApprovalsListResponse { approvals: vec![] },
            lease: DesktopLeaseResponse { lease: DesktopLeaseState::Free },
        });
        assert_eq!(app.chat.branch_id.as_deref(), Some("main"));
        assert_eq!(app.chat.nodes[0].id, "n0");
        assert_eq!(app.chat.outline[0].id, "n0");
        assert!(app.chat.tree.is_some() && !app.chat.stale && app.works.evidence.is_empty());
        assert_eq!(app.conn.applied_seq, 0);
        assert!(app.conn.has_applied_cursor && app.conn.resync_pending.is_none());
        assert_eq!(app.conn.applied_epoch.as_deref(), Some("new"));
        assert!(app.toasts.iter().any(|t| t.message.contains("已显示最新消息")));
    }

    #[test]
    fn preserve_an_existing_anchor_and_reject_inconsistent_snapshot_parts() {
        let mut app = recovering();
        app.chat.nodes = vec![fixture_node(0)];
        app.chat.has_more_after = true;
        let ticket = Recovery::begin(&mut app, 0..1).unwrap();
        for case in 0..10 {
            let (mut page, mut outline, mut tree) = parts();
            let position = ticket.position_in(&outline);
            assert_eq!(position, WindowRequest::Around { node_id:"n0".into(), depth:0 });
            match case {
                0 => tree.chat_id = "other".into(),
                1 => tree.active_branch_id = "other".into(),
                2 => page.nodes[0].id = "other".into(),
                3 => outline.items[0].depth = 42,
                4 => outline.chat_id = "other".into(),
                5 => page.has_more_after = true,
                6 => page.nodes.clear(),
                7 => tree.active_leaf_node_id = None,
                8 => tree.streaming_turn_start_seq = Some(1),
                _ => {
                    tree.streaming_turn_id = Some("turn".into());
                    tree.streaming_turn_start_seq = Some(0);
                }
            }
            assert!(ChatSnapshot::prepare("a", position, page, outline, tree.into()).is_err());
        }
        let (page, outline, tree) = parts();
        let valid = ChatSnapshot::prepare("a", ticket.position_in(&outline), page, outline, tree.into()).unwrap();
        assert_eq!(valid.target.as_deref(), Some("n0"));
        assert_eq!(app.conn.applied_seq, 900);
        assert!(app.conn.resync_in_flight);
    }

    #[test]
    fn only_the_explicit_read_ceiling_can_degrade_a_view() {
        let limit = crate::api::client::JSON_GET_LIMIT;
        for err in [ApiError::Transport("断开".into()), ApiError::Decode("格式".into()),
                    ApiError::Invalid("大小".into()), ApiError::Http { status: 413, body: String::new() }] {
            assert!(View::<ChatSnapshot>::read(Err(err)).is_err());
        }
        let mut app = recovering();
        app.chat.nodes = vec![fixture_node(0)];
        let ticket = Recovery::begin(&mut app, 0..0).unwrap();
        let chat = View::read(Err(ApiError::ResponseTooLarge { limit })).ok();
        ticket.commit(&mut app, Snapshots {
            chat, works: View::Ready(features::works::WorkPage { rows: WorksResponse { works: vec![] }, next_after_id: None, compact: false, reduced: false }), selected: None,
            approvals: ApprovalsListResponse { approvals: vec![] },
            lease: DesktopLeaseResponse { lease: DesktopLeaseState::Free },
        });
        assert_eq!(app.chat.chat_id.as_deref(), Some("a"));
        assert!(app.chat.branch_id.is_none() && app.chat.nodes.is_empty() && !app.chat.stale);
        assert!(app.chat.error.as_deref().unwrap().contains("10 MiB"));
        assert!(app.conn.resync_pending.is_none());
        assert_eq!(app.conn.applied_epoch.as_deref(), Some("new"));
    }

    #[test]
    fn wrong_work_or_parent_cannot_be_hidden_by_an_otherwise_valid_group() {
        let mut app = recovering();
        app.works.select("w".into());
        app.nav.project_id = Some("chat-project".into());
        app.nav.work_project_id = Some("p".into());
        let ticket = Recovery::begin(&mut app, 0..0).unwrap();
        let row: WorkRecord = serde_json::from_value(json!({
            "id":"w", "project_id":"p", "parent_chat_id":"a", "title":"", "prompt":"",
            "execution_tier":"standard", "budget_mode":{"mode":"unlimited"},
            "status":"running", "phase":"stored", "callback_policy":"report_on_complete",
            "checkpoint_seq":0, "usage":{}, "pinned":false, "archived":false,
            "created_at_ms":1, "updated_at_ms":1
        })).unwrap();
        let mut list = WorksResponse { works:vec![row.clone()] };
        let mut selected = (WorkDetailResponse { work:row, pending_approvals:vec![], independent_workflow: None, context_stats: None },
            View::Ready(WorkDiffSummary { work_id:"w".into(), checkpoint_seq:None, checkpoint_sha256:None, workspace_review_required:false, files:vec![], total_additions:0, total_deletions:0 }));
        assert!(ticket.validate_works(&list, Some(&selected)).is_ok());
        assert!(ticket.validate_works(&list, None).is_err());
        let empty = WorksResponse { works: Vec::new() };
        assert!(ticket.validate_works(&empty, Some(&selected)).is_ok());
        assert_eq!(ticket.work_parent(), Some("a"));
        assert!(ticket.project_id.is_none());
        if let View::Ready(diff) = &mut selected.1 { diff.work_id = "wrong".into(); }
        assert!(ticket.validate_works(&list, Some(&selected)).is_err());
        selected.1 = View::TooLarge { limit: crate::api::client::JSON_GET_LIMIT };
        assert!(ticket.validate_works(&list, Some(&selected)).is_ok());
        selected.0.work.parent_chat_id = None;
        assert!(ticket.validate_works(&list, Some(&selected)).is_err());
        selected.0.work.parent_chat_id = Some("a".into());
        list.works[0].parent_chat_id = Some("other".into());
        assert!(ticket.validate_works(&list, Some(&selected)).is_err());

        // Reconnecting in the project view preserves the open Chat while
        // accepting independent tasks and children of other Chats in it.
        app.nav.work_scope_project_only = true;
        assert_eq!(ticket.status(&app), Status::SelectionChanged);
        app.conn.resync_in_flight = false;
        let project = Recovery::begin(&mut app, 0..0).unwrap();
        assert_eq!(project.chat_id.as_deref(), Some("a"));
        assert_eq!(project.work_parent(), None);
        assert_eq!(project.project_id.as_deref(), Some("p"));
        selected.0.work.project_id = Some("other".into());
        assert!(project.validate_works(&empty, Some(&selected)).is_err());
        selected.0.work.project_id = Some("p".into());
        selected.0.work.parent_chat_id = None;
        assert!(project.validate_works(&list, Some(&selected)).is_ok());
        list.works[0].project_id = None;
        assert!(project.validate_works(&list, Some(&selected)).is_err());
        list.works[0].project_id = Some("other".into());
        assert!(project.validate_works(&list, Some(&selected)).is_err());
        app.nav.work_project_id = Some("other".into());
        assert_eq!(project.status(&app), Status::SelectionChanged);
    }
}
