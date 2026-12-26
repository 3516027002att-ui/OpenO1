//! Bounded, identity-checked navigation on one branch's visible lineage.

use crate::api::dto::{ChatNode, ChatNodeWindow};
use crate::api::ApiError;
use crate::app::state::ChatView;
use crate::features::chat::NodeCursor;

pub const PAGE_SIZE: u32 = 30;
pub const WINDOW_CAP: usize = 3 * PAGE_SIZE as usize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRequest {
    Latest,
    Older,
    Newer,
    Around { node_id: String, depth: u32 },
}

impl WindowRequest {
    pub fn cursor(&self, chat: &ChatView) -> Option<NodeCursor> {
        match self {
            Self::Older if chat.has_more_before => Some(NodeCursor::Before(chat.nodes.first()?.depth)),
            Self::Newer if chat.has_more_after => Some(NodeCursor::After(chat.nodes.last()?.depth)),
            _ => self.replacement_cursor(),
        }
    }

    pub fn replacement_cursor(&self) -> Option<NodeCursor> {
        Some(match self {
            Self::Latest => NodeCursor::Latest,
            // Up to half a page after the target. Near u32::MAX use the
            // lower bound so the exclusive cursor still includes the target.
            Self::Around { depth, .. } => match depth.checked_add(PAGE_SIZE / 2 + 1) {
                Some(before) => NodeCursor::Before(before),
                None => NodeCursor::After(depth.saturating_sub(PAGE_SIZE / 2)),
            },
            _ => return None,
        })
    }
}

fn adjacent(left: &ChatNode, right: &ChatNode) -> bool {
    left.depth.checked_add(1) == Some(right.depth)
        && left.id != right.id
        && right.parent_id.as_deref() == Some(left.id.as_str())
}

/// Ancestors can have a different branch ID. Check the window branch, then
/// the actual parent links, rather than rejecting valid shared history.
pub fn validate_page(page: &ChatNodeWindow, chat: &str, branch: Option<&str>) -> Result<(), ApiError> {
    if page.chat_id != chat
        || page.branch_id.is_empty()
        || branch.is_some_and(|b| b != page.branch_id)
        || page.nodes.len() > PAGE_SIZE as usize
        || page.nodes.len() > page.total_in_lineage as usize
        || page.nodes.iter().any(|n| n.chat_id != chat || n.id.is_empty()
            || n.visibility != crate::api::dto::NodeVisibility::Visible)
        || page.nodes.iter().enumerate().any(|(i, n)| page.nodes[..i].iter().any(|prev| prev.id == n.id))
        || !page.nodes.windows(2).all(|pair| adjacent(&pair[0], &pair[1]))
    {
        return Err(ApiError::Invalid("消息窗口与请求的会话、分支或节点链不一致".into()));
    }
    Ok(())
}

impl ChatView {
    /// Refresh the current history range without yanking a reader to the tail.
    pub fn refresh_request(&self, visible: std::ops::Range<usize>) -> WindowRequest {
        let offset = usize::from(self.has_more_before);
        let start = visible.start.saturating_sub(offset).min(self.nodes.len());
        let end = visible.end.saturating_sub(offset).min(self.nodes.len());
        // A pending jump takes priority over the previous frame's viewport.
        let anchor = self.scroll_to_node.as_deref().and_then(|id| self.node(id))
            .or_else(|| {
                if start < end && (self.has_more_after || end < self.nodes.len()) {
                    self.nodes.get(start + (end - start) / 2)
                } else if self.has_more_after {
                    self.nodes.get(self.nodes.len() / 2)
                } else {
                    None
                }
            });
        match anchor {
            Some(n) => WindowRequest::Around { node_id: n.id.clone(), depth: n.depth },
            None => WindowRequest::Latest,
        }
    }

    pub fn invalidate_window(&mut self) {
        self.window_generation = self.window_generation.wrapping_add(1);
        self.loading = false;
        self.scroll_to_node = None;
    }

    pub fn merge_page(&mut self, request: &WindowRequest, mut page: ChatNodeWindow) -> Result<(), ApiError> {
        let id = self.chat_id.as_deref().ok_or_else(|| ApiError::Invalid("尚未选择会话".into()))?;
        validate_page(&page, id, self.branch_id.as_deref())?;
        let target;
        match request {
            WindowRequest::Older | WindowRequest::Newer => {
                let older = matches!(request, WindowRequest::Older);
                let edge = if older {
                    page.nodes.last().zip(self.nodes.first())
                } else {
                    self.nodes.last().zip(page.nodes.first())
                };
                if !edge.is_some_and(|(left, right)| adjacent(left, right))
                    || page.nodes.len() + self.nodes.len() > page.total_in_lineage as usize
                    || page.nodes.iter().any(|n| self.node(&n.id).is_some()) {
                    return Err(ApiError::Invalid("会话内容已变化，无法拼接这页消息".into()));
                }
                let overflow = (page.nodes.len() + self.nodes.len()).saturating_sub(WINDOW_CAP);
                if older {
                    target = self.nodes.first().map(|n| n.id.clone());
                    page.nodes.append(&mut self.nodes);
                    page.nodes.truncate(WINDOW_CAP);
                    page.has_more_after = self.has_more_after || overflow != 0;
                } else {
                    target = self.nodes.last().map(|n| n.id.clone());
                    self.nodes.append(&mut page.nodes);
                    self.nodes.drain(..overflow);
                    page.nodes = std::mem::take(&mut self.nodes);
                    page.has_more_before = self.has_more_before || overflow != 0;
                }
            }
            _ => target = validate_replacement(request, &page)?,
        }
        self.replace_page(page, target);
        Ok(())
    }

    /// Recovery has already verified identity and the target on its worker.
    /// The UI-thread commit only moves data and reconciles the live turn.
    pub(super) fn replace_page(&mut self, page: ChatNodeWindow, target: Option<String>) {
        self.scroll_to_node = target;
        self.branch_id = Some(page.branch_id);
        self.total_in_lineage = page.total_in_lineage;
        self.has_more_before = page.has_more_before;
        self.has_more_after = page.has_more_after;
        self.page_revision = self.page_revision.wrapping_add(1);
        self.nodes = page.nodes;
        if self.stopped.as_ref().is_some_and(|s| self.contains_reply(&s.turn_id)) {
            self.stopped = None;
        }
        if self.live.as_ref().and_then(|live| live.turn_id.as_deref())
            .is_some_and(|turn| self.contains_reply(turn))
        {
            self.forget_live();
        }
    }
}

/// Validate the non-incremental part of a page before committing a recovery
/// group. An invalid jump or a truncated tail cannot advance the SSE cursor.
pub(super) fn validate_replacement(request: &WindowRequest, page: &ChatNodeWindow) -> Result<Option<String>, ApiError> {
    match request {
        WindowRequest::Around { node_id, depth } => {
            if !page.nodes.iter().any(|n| n.id == *node_id && n.depth == *depth) {
                return Err(ApiError::Invalid("目标消息已不在当前分支".into()));
            }
            Ok(Some(node_id.clone()))
        }
        WindowRequest::Latest if !page.has_more_after
            && (page.nodes.len() == (page.total_in_lineage.min(PAGE_SIZE) as usize))
            && page.has_more_before == (page.total_in_lineage > PAGE_SIZE) => Ok(None),
        _ => Err(ApiError::Invalid("最新消息窗口没有覆盖分支末尾".into())),
    }
}

#[cfg(test)]
pub(crate) fn fixture_node(depth: u32) -> ChatNode {
    use crate::api::dto::{BranchRole, ChatRole, DreamState, NodeVisibility};
    ChatNode {
        id: format!("n{depth}"),
        parent_id: depth.checked_sub(1).map(|d| format!("n{d}")),
        chat_id: "a".into(),
        branch_id: "main".into(),
        branch_role: BranchRole::Active,
        visibility: NodeVisibility::Visible,
        revert_group_id: None,
        dream_state: DreamState::Pending,
        depth, seq: u64::from(depth),
        role: ChatRole::User,
        content_text: String::new(), preview_text: String::new(),
        reasoning_text: None,
        attachments: vec![], annotations: vec![], reactions: vec![],
        tool_calls: vec![], usage: None, metadata: serde_json::Value::Null, created_at_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(range: std::ops::Range<u32>) -> ChatNodeWindow {
        ChatNodeWindow {
            chat_id: "a".into(), branch_id: "main".into(),
            has_more_before: range.start != 0, has_more_after: range.end != 120,
            total_in_lineage: 120, nodes: range.map(fixture_node).collect(),
        }
    }

    fn selected() -> ChatView {
        let mut view = ChatView::default();
        view.select(Some("a".into()), None);
        view
    }

    #[test]
    fn pages_in_both_directions_keep_the_shared_edge_and_bound_the_body() {
        use WindowRequest::*;
        let mut view = selected();
        assert_eq!(Latest.cursor(&view), Some(NodeCursor::Latest));
        view.merge_page(&Latest, page(90..120)).unwrap();
        assert_eq!(Newer.cursor(&view), None);
        for start in [60, 30, 0] {
            let edge = start + PAGE_SIZE;
            assert_eq!(Older.cursor(&view), Some(NodeCursor::Before(edge)));
            view.merge_page(&Older, page(start..edge)).unwrap();
            assert_eq!(view.scroll_to_node, Some(format!("n{edge}")));
            assert!(view.nodes.len() <= WINDOW_CAP);
        }
        assert_eq!(Older.cursor(&view), None);
        assert_eq!(Newer.cursor(&view), Some(NodeCursor::After(89)));
        view.merge_page(&Newer, page(90..120)).unwrap();
        assert_eq!(view.scroll_to_node.as_deref(), Some("n89"));
        assert_eq!(view.nodes.len(), WINDOW_CAP);
        assert_eq!(view.nodes[0].depth, 30);
        assert!(view.has_more_before && !view.has_more_after);
        assert!(view.nodes.windows(2).all(|p| adjacent(&p[0], &p[1])));
    }

    #[test]
    fn ancestors_may_be_shared_but_bad_pages_must_not_replace_history() {
        let mut view = selected();
        let mut tail = page(90..120);
        tail.nodes[0].branch_id = "ancestor".into();
        view.merge_page(&WindowRequest::Latest, tail).unwrap();
        let original = view.nodes.clone();
        for case in 0..6 {
            let mut older = page(60..90);
            match case {
                0 => older.chat_id = "b".into(),
                1 => older.branch_id = "b".into(),
                2 => older.nodes[1].parent_id = Some("bad".into()),
                3 => older.nodes[29].id = "does-not-link".into(),
                4 => older.nodes[0].chat_id = "b".into(),
                _ => older.nodes.clear(),
            }
            assert!(view.merge_page(&WindowRequest::Older, older).is_err());
            assert_eq!(view.nodes, original);
            assert!(view.scroll_to_node.is_none());
        }
    }

    #[test]
    fn around_uses_real_depth_and_requires_the_requested_id_at_that_depth() {
        let mut view = selected();
        let around = |depth| WindowRequest::Around { node_id: format!("n{depth}"), depth };
        assert_eq!(around(0).cursor(&view), Some(NodeCursor::Before(16)));
        assert_eq!(around(u32::MAX).cursor(&view), Some(NodeCursor::After(u32::MAX - 15)));
        let wrong_depth = WindowRequest::Around { node_id: "n12".into(), depth: 11 };
        assert!(view.merge_page(&wrong_depth, page(0..16)).is_err());
        assert!(view.merge_page(&around(38), page(0..16)).is_err());
        assert!(view.nodes.is_empty() && view.scroll_to_node.is_none());
        view.merge_page(&around(0), page(0..16)).unwrap();
        assert_eq!(view.scroll_to_node.as_deref(), Some("n0"));
    }

    #[test]
    fn refresh_prefers_pending_jump_then_the_visible_body_including_the_paging_offset() {
        let mut view = selected();
        view.merge_page(&WindowRequest::Latest, page(90..120)).unwrap();
        assert_eq!(view.refresh_request(27..31), WindowRequest::Latest);
        assert_eq!(view.refresh_request(3..8), WindowRequest::Around { node_id: "n94".into(), depth: 94 });
        view.scroll_to_node = Some("n116".into());
        assert_eq!(view.refresh_request(3..8), WindowRequest::Around { node_id: "n116".into(), depth: 116 });
    }
}
