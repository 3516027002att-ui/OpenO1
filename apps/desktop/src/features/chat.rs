//! L2 chats, the non-destructive session tree, and chat turns.

use crate::api::Client;
use crate::api::dto::{
    BranchNodeRequest, ChatDeleteResponse, ChatNodeMutationResult, ChatNodeWindow,
    ChatOutlineResponse, ChatResponse, ChatRevertResult, ChatTreeView, ChatsResponse, CreateChat,
    EditNodeRequest, InterruptChatResponse, NodeReactionsResponse, ReactionBody, RevertNodeRequest,
    SendMessageRequest, SendMessageResponse, UndoRevertResult, UpdateChat,
};
use crate::api::error::ApiError;

pub fn list(
    client: &Client,
    project_id: Option<&str>,
    include_archived: bool,
) -> Result<ChatsResponse, ApiError> {
    let mut query = vec![
        (
            "include_archived",
            if include_archived { "true" } else { "false" }.to_string(),
        ),
        ("limit", "500".to_string()),
    ];
    if let Some(p) = project_id {
        query.push(("project_id", p.to_string()));
    }
    client.get("/v1/chats", &query)
}

pub fn create(client: &Client, req: &CreateChat, idem: &str) -> Result<ChatResponse, ApiError> {
    client.post_json("/v1/chats", &[], req, Some(idem))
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

pub fn interrupt(client: &Client, chat_id: &str) -> Result<InterruptChatResponse, ApiError> {
    client.post_empty(&format!("/v1/chats/{chat_id}/interrupt"), &[], None)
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
