//! L2 chats, the non-destructive session tree, and chat turns.

use crate::api::Client;
use crate::api::dto::{
    BranchNodeRequest, Chat, ChatDeleteResponse, ChatNodeMutationResult, ChatNodeWindow,
    ChatOutlineResponse, ChatResponse, ChatRevertResult, ChatTreeView, ChatsResponse,
    CompactChatRequest, CompactChatResponse, CreateChat, EditNodeRequest, InterruptChatResponse,
    NodeReactionsResponse, ReactionBody, RevertNodeRequest, SendMessageRequest,
    SendMessageResponse, TypingStateRequest, TypingStateResponse, UndoRevertResult, UpdateChat,
    WorkNotificationsResponse,
};
use crate::api::error::ApiError;

impl Chat {
    /// Earlier services stored an English placeholder. A locked or imported
    /// title with the same spelling is still the user's title.
    pub(crate) fn needs_title(&self) -> bool {
        !self.temporary && !self.title_locked
            && self.external_source.is_none() && self.external_id.is_none()
            && matches!(self.title.trim(), "" | "New Chat" | "新对话")
    }

    pub(crate) fn display_title(&self) -> &str {
        if self.temporary {
            "临时聊天"
        } else if self.title.trim().is_empty() || self.needs_title() {
            "新对话"
        } else {
            &self.title
        }
    }
}

pub struct ChatPage {
    pub chats: Vec<Chat>,
    pub next_after_id: Option<String>,
    pub legacy_partial: bool,
}

pub fn list(
    client: &Client,
    project_id: Option<&str>,
    unassigned: bool,
    include_archived: bool,
    after_id: Option<&str>,
) -> Result<ChatPage, ApiError> {
    if project_id.is_some() && unassigned {
        return Err(ApiError::Invalid("不能同时查询项目对话和未归入项目的对话。".into()));
    }
    let mut query = vec![
        (
            "include_archived",
            if include_archived { "true" } else { "false" }.to_string(),
        ),
        ("unassigned", unassigned.to_string()),
        ("compact", "true".to_owned()),
    ];
    if let Some(p) = project_id {
        query.push(("project_id", p.to_string()));
    }
    if let Some(id) = after_id { query.push(("after_id", id.to_owned())); }
    // Older services also ignore compact=true and may return large snapshots.
    // Keep the byte budget and retry only oversized reads with a smaller page.
    let mut limit = 60;
    loop {
        query.push(("limit", limit.to_string()));
        match client.get::<ChatsResponse>("/v1/chats", &query) {
            Err(ApiError::ResponseTooLarge { .. }) if limit > 1 => {
                query.pop();
                limit /= 2;
            }
            page => return checked_page(page?, project_id, unassigned, include_archived, after_id, limit),
        }
    }
}

fn checked_page(
    page: ChatsResponse,
    project_id: Option<&str>,
    unassigned: bool,
    include_archived: bool,
    after_id: Option<&str>,
    limit: usize,
) -> Result<ChatPage, ApiError> {
    let legacy = page.next_after_id.is_none();
    let next_after_id = page.next_after_id.flatten();
    let mut chats = page.chats;
    let mut seen = std::collections::HashSet::with_capacity(chats.len().min(limit));
    if chats.len() > limit
        || (legacy && after_id.is_some())
        || chats.iter().any(|row| {
            row.temporary || row.id.trim().is_empty() || !seen.insert(row.id.as_str())
                || after_id == Some(row.id.as_str())
                || (!include_archived && row.archived)
                || (unassigned && !legacy && row.project_id.is_some())
                || project_id.is_some_and(|id| row.project_id.as_deref() != Some(id))
        })
        || next_after_id.as_ref().is_some_and(|next| {
            chats.last().is_none_or(|row| &row.id != next)
        })
    {
        return Err(ApiError::Invalid("聊天列表的归属或分页位置有误，请刷新。".into()));
    }
    // A pre-pagination daemon returns a global prefix for unassigned=true.
    // Validate even the discarded rows. Never expose other projects, invent
    // a continuation cursor, or infer that an empty filtered prefix is final.
    let legacy_partial = legacy && chats.len() == limit;
    if legacy {
        if unassigned {
            chats.retain(|row| row.project_id.is_none());
        }
        for row in &mut chats {
            row.memory_snapshot_json = None;
            row.metadata = serde_json::json!({});
        }
    }
    Ok(ChatPage { chats, next_after_id, legacy_partial })
}

#[cfg(test)]
#[test]
fn sidebar_contract_distinguishes_a_legacy_prefix_from_an_explicit_final_page() {
    use serde_json::json;
    let mut wire = json!({"chats": [{
        "id": "a", "project_id": "p", "title": "", "title_locked": false,
        "pinned": false, "archived": false, "active_branch_id": "main",
        "memory_snapshot_version": 0, "created_at_ms": 0, "updated_at_ms": 0,
        "last_message_at_ms": 0
    }]});
    let legacy: ChatsResponse = serde_json::from_value(wire.clone()).unwrap();
    let page = checked_page(legacy.clone(), None, true, false, None, 1).unwrap();
    assert!(page.legacy_partial && page.chats.is_empty() && page.next_after_id.is_none());
    assert!(checked_page(legacy.clone(), None, true, false, Some("earlier"), 1).is_err());
    assert!(checked_page(legacy, Some("other"), false, false, None, 1).is_err());
    wire["next_after_id"] = json!(null);
    let current: ChatsResponse = serde_json::from_value(wire).unwrap();
    assert!(checked_page(current.clone(), None, true, false, None, 1).is_err());
    let page = checked_page(current, Some("p"), false, false, None, 1).unwrap();
    assert!(!page.legacy_partial && page.chats.len() == 1 && page.next_after_id.is_none());
}

pub fn create(client: &Client, req: &CreateChat, idem: &str) -> Result<ChatResponse, ApiError> {
    client.post_json("/v1/chats", &[], req, Some(idem))
}

pub fn fork(client: &Client, chat_id: &str) -> Result<ChatResponse, ApiError> {
    client.post_empty(&format!("/v1/chats/{chat_id}/fork"), &[], None)
}

pub fn get(client: &Client, chat_id: &str) -> Result<ChatResponse, ApiError> {
    client.get(&format!("/v1/chats/{chat_id}"), &[])
}

pub fn update(client: &Client, chat_id: &str, req: &UpdateChat) -> Result<ChatResponse, ApiError> {
    client.merge_patch_json(&format!("/v1/chats/{chat_id}"), &[], req)
}

pub fn delete(client: &Client, chat_id: &str) -> Result<ChatDeleteResponse, ApiError> {
    client.delete(&format!("/v1/chats/{chat_id}"), &[])
}

/// The absence of both depth arguments means "tail". Depth zero is real.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeCursor {
    Latest,
    Before(u32),
    After(u32),
}

fn window_query(branch_id: Option<&str>, cursor: NodeCursor, limit: u32) -> Vec<(&'static str, String)> {
    let mut query = vec![("limit", limit.clamp(1, 200).to_string())];
    match cursor {
        NodeCursor::Latest => {}
        NodeCursor::Before(depth) => query.push(("before_depth", depth.to_string())),
        NodeCursor::After(depth) => query.push(("after_depth", depth.to_string())),
    }
    if let Some(b) = branch_id {
        query.push(("branch_id", b.to_owned()));
    }
    query
}

/// Virtualized node window (API §7.2).
pub fn node_window(
    client: &Client,
    chat_id: &str,
    branch_id: Option<&str>,
    cursor: NodeCursor,
    limit: u32,
) -> Result<ChatNodeWindow, ApiError> {
    let query = window_query(branch_id, cursor, limit);
    client.get(&format!("/v1/chats/{chat_id}/nodes"), &query)
}

#[cfg(test)]
#[test]
fn window_cursors_are_exclusive_and_zero_is_not_omission() {
    assert_eq!(window_query(None, NodeCursor::Latest, 30), [("limit", "30".into())]);
    assert_eq!(window_query(None, NodeCursor::Before(0), 300), [("limit", "200".into()), ("before_depth", "0".into())]);
    assert_eq!(window_query(Some("b"), NodeCursor::After(0), 0), [("limit", "1".into()), ("after_depth", "0".into()), ("branch_id", "b".into())]);
}

/// Lightweight spine for the compression navigation strip.
pub fn outline(
    client: &Client,
    chat_id: &str,
    branch_id: Option<&str>,
) -> Result<ChatOutlineResponse, ApiError> {
    let query: Vec<(&str, String)> = branch_id
        .map(|b| vec![("branch_id", b.to_string())])
        .unwrap_or_default();
    client.get(&format!("/v1/chats/{chat_id}/outline"), &query)
}

pub fn tree(
    client: &Client,
    chat_id: &str,
    include_reverted: bool,
) -> Result<ChatTreeView, ApiError> {
    let query = [(
        "include_reverted",
        if include_reverted { "true" } else { "false" }.to_string(),
    )];
    client.get(&format!("/v1/chats/{chat_id}/tree"), &query)
}

pub fn send_message(
    client: &Client,
    chat_id: &str,
    req: &SendMessageRequest,
    idem: &str,
) -> Result<SendMessageResponse, ApiError> {
    client.post_json(
        &format!("/v1/chats/{chat_id}/messages"),
        &[],
        req,
        Some(idem),
    )
}

/// Never fall back to the chat-wide route. A delayed request can outlive its turn.
pub fn interrupt(client: &Client, chat_id: &str, turn_id: &str) -> Result<InterruptChatResponse, ApiError> {
    client.post_empty(&format!("/v1/chats/{chat_id}/turns/{turn_id}/interrupt"), &[], None)
}

pub fn typing(client: &Client, chat_id: &str, typing: bool) -> Result<(), ApiError> {
    let receipt: TypingStateResponse = client.put_json(
        &format!("/v1/chats/{chat_id}/typing"), &[], &TypingStateRequest { typing },
    )?;
    if receipt.chat_id != chat_id || receipt.typing != typing {
        return Err(ApiError::Decode("输入状态回执与当前会话不符".into()));
    }
    Ok(())
}

pub fn work_notifications(
    client: &Client,
    chat_id: &str,
    branch_id: &str,
    before_id: Option<&str>,
    limit: usize,
) -> Result<WorkNotificationsResponse, ApiError> {
    let mut query = vec![
        ("branch_id", branch_id.to_owned()),
        ("order", "desc".into()),
        ("status", "unread".into()),
        ("limit", limit.to_string()),
    ];
    if let Some(cursor) = before_id {
        query.push(("before_id", cursor.to_owned()));
    }
    let page: WorkNotificationsResponse = client.get(
        &format!("/v1/chats/{chat_id}/work-notifications"), &query,
    )?;
    if page.chat_id != chat_id || page.branch_id.as_deref() != Some(branch_id)
        || page.notifications.len() > limit
        || page.notifications.iter().any(|n|
            n.chat_id != chat_id || n.id.trim().is_empty() || n.work_id.trim().is_empty()
            || n.status != crate::api::dto::WorkNotificationStatus::Unread
            || Some(n.id.as_str()) == before_id)
        || !page.notifications.windows(2).all(|pair|
            (pair[0].created_at_ms, &pair[0].id) > (pair[1].created_at_ms, &pair[1].id))
        || page.next_before_id.as_ref().is_some_and(|cursor|
            page.notifications.last().is_none_or(|n| &n.id != cursor))
    {
        return Err(ApiError::Decode("任务汇报与当前会话、分支或翻页位置不符".into()));
    }
    Ok(page)
}

pub fn edit_node(
    client: &Client,
    chat_id: &str,
    node_id: &str,
    req: &EditNodeRequest,
    idem: &str,
) -> Result<ChatNodeMutationResult, ApiError> {
    client.post_json(
        &format!("/v1/chats/{chat_id}/nodes/{node_id}/edit"),
        &[],
        req,
        Some(idem),
    )
}

pub fn branch_node(
    client: &Client,
    chat_id: &str,
    node_id: &str,
    req: &BranchNodeRequest,
    idem: &str,
) -> Result<ChatNodeMutationResult, ApiError> {
    client.post_json(
        &format!("/v1/chats/{chat_id}/nodes/{node_id}/branch"),
        &[],
        req,
        Some(idem),
    )
}

pub fn revert_node(
    client: &Client,
    chat_id: &str,
    node_id: &str,
    req: &RevertNodeRequest,
    idem: &str,
) -> Result<ChatRevertResult, ApiError> {
    client.post_json(
        &format!("/v1/chats/{chat_id}/nodes/{node_id}/revert"),
        &[],
        req,
        Some(idem),
    )
}

pub fn undo_revert(
    client: &Client,
    chat_id: &str,
    group_id: &str,
) -> Result<UndoRevertResult, ApiError> {
    client.post_empty(
        &format!("/v1/chats/{chat_id}/reverts/{group_id}/undo"),
        &[],
        None,
    )
}

pub fn activate_branch(
    client: &Client,
    chat_id: &str,
    branch_id: &str,
) -> Result<ChatResponse, ApiError> {
    client.post_empty(
        &format!("/v1/chats/{chat_id}/branches/{branch_id}/activate"),
        &[],
        None,
    )
}

pub fn add_reaction(
    client: &Client,
    chat_id: &str,
    node_id: &str,
    emoji: &str,
) -> Result<NodeReactionsResponse, ApiError> {
    let body = ReactionBody {
        emoji: emoji.to_string(),
        actor: "user".to_string(),
    };
    client.post_json(
        &format!("/v1/chats/{chat_id}/nodes/{node_id}/reactions"),
        &[],
        &body,
        None,
    )
}

pub fn remove_reaction(
    client: &Client,
    chat_id: &str,
    node_id: &str,
    emoji: &str,
) -> Result<NodeReactionsResponse, ApiError> {
    let query = [("emoji", emoji.to_string()), ("actor", "user".to_string())];
    client.delete(
        &format!("/v1/chats/{chat_id}/nodes/{node_id}/reactions"),
        &query,
    )
}

pub fn compact(
    client: &Client,
    chat_id: &str,
    expected_branch_id: Option<String>,
) -> Result<CompactChatResponse, ApiError> {
    let body = CompactChatRequest { expected_branch_id };
    client.post_json(&format!("/v1/chats/{chat_id}/compact"), &[], &body, None)
}
