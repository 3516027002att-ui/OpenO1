use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use openo1_runtime::BranchNodeRequest;
use openo1_runtime::EditNodeRequest;
use openo1_runtime::RevertNodeRequest;
use openo1_runtime::SendMessageRequest;
use openo1_storage::CreateChat;
use openo1_storage::UpdateChat;
use openo1_storage::WorkNotificationStatus;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::error::ApiError;
use crate::error::ApiJson;
use crate::error::ApiPatch;
use crate::error::ApiPath;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::state::DaemonState;

#[derive(Debug, Default, Deserialize)]
pub struct ListChatsQuery {
    #[serde(default)]
    pub unassigned: bool,
    #[serde(default)]
    pub compact: bool,
    #[serde(default)]
    pub after_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default = "default_list_limit")]
    pub limit: usize,
}

fn default_list_limit() -> usize {
    100
}

/// `GET /v1/chats`
pub async fn list_chats(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListChatsQuery>,
) -> ApiResult<Json<Value>> {
    let limit = query.limit.max(1);
    let mut chats = state.runtime.storage().chats()
        .list_page(query.project_id.as_deref(), query.unassigned, query.include_archived,
            query.after_id.as_deref(), limit.saturating_add(1), query.compact)
        .await.map_err(openo1_runtime::RuntimeError::from)?;
    let next = if chats.len() > limit {
        chats.pop();
        chats.last().map(|c| &c.id)
    } else { None };
    Ok(Json(json!({ "chats": chats, "next_after_id": next })))
}

/// `POST /v1/chats`
pub(super) async fn create_chat_with_receipt(
    State(state): State<DaemonState>,
    receipt: Option<axum::Extension<crate::security::ChatReceipt>>,
    ApiJson(mut input): ApiJson<CreateChat>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if let Some(axum::Extension(receipt)) = receipt {
        let id = input
            .id
            .take()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| openo1_storage::time::new_id(if input.temporary { "chat_tmp" } else { "chat" }));
        receipt.bind(&id);
        input.id = Some(id);
    }
    create_chat(State(state), ApiJson(input)).await
}

pub async fn create_chat(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<CreateChat>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let chat = state.runtime.create_chat(input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "chat": chat }))))
}

/// `GET /v1/chats/{id}`
pub async fn get_chat(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let chat = state.runtime.get_chat(&id).await?;
    Ok(Json(json!({ "chat": chat })))
}

/// `PATCH /v1/chats/{id}`
pub async fn update_chat(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiPatch(patch): ApiPatch<UpdateChat>,
) -> ApiResult<Json<Value>> {
    let chat = state.runtime.update_chat(&id, patch).await?;
    Ok(Json(json!({ "chat": chat })))
}

/// `POST /v1/chats/{id}/fork`
pub async fn fork_chat(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let chat = state.runtime.fork_chat(&id).await?;
    Ok((StatusCode::CREATED, Json(json!({ "chat": chat }))))
}

/// `DELETE /v1/chats/{id}`
pub async fn delete_chat(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    // A client can disconnect after the service accepts the delete. Keep cache
    // invalidation attached to the operation rather than its HTTP response.
    let operation_id = id.clone();
    let deleted = tokio::spawn(async move {
        let deleted = state.runtime.delete_chat(&operation_id).await?;
        if deleted {
            state.security.forget_chat_receipts(&operation_id);
        }
        Ok::<_, openo1_runtime::RuntimeError>(deleted)
    })
    .await
    .map_err(|_| ApiError::internal("chat deletion task interrupted"))??;
    if !deleted {
        return Err(ApiError::not_found("chat", id));
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ChatTreeQuery {
    #[serde(default)]
    pub include_reverted: bool,
}

/// `GET /v1/chats/{id}/tree`
pub async fn get_chat_tree(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ChatTreeQuery>,
) -> ApiResult<Json<Value>> {
    let tree = state
        .runtime
        .get_chat_tree(&id, query.include_reverted)
        .await?;
    let mut result = serde_json::to_value(tree)
        .map_err(|e| ApiError::internal(format!("failed serializing chat tree: {e}")))?;
    let turn = state.runtime.chat_engine().streaming_turn(&id);
    result["streaming_turn_start_seq"] = json!(turn.as_ref().and_then(|(_, seq)| *seq));
    result["streaming_turn_id"] = turn.map_or(Value::Null, |(id, _)| Value::String(id));
    match state.runtime.active_chat_branch_usage(&id).await {
        Ok(Some(usage)) => result["branch_usage"] = json!(usage),
        Ok(None) => result["branch_usage"] = Value::Null,
        Err(err) => {
            tracing::warn!(chat_id = %id, %err, "failed computing active branch usage");
            result["branch_usage"] = Value::Null;
        }
    }
    match state.runtime.chat_context_stats(&id).await {
        Ok(stats) => result["context_stats"] = json!(stats),
        Err(err) => {
            tracing::warn!(chat_id = %id, %err, "failed computing chat context stats");
            result["context_stats"] = Value::Null;
        }
    }
    Ok(Json(result))
}

#[derive(Debug, Default, Deserialize)]
pub struct CompactChatBody {
    #[serde(default)]
    pub expected_branch_id: Option<String>,
}

/// `POST /v1/chats/{id}/compact`
///
/// Manually triggers non-destructive context compaction on the chat's active branch.
pub async fn compact_chat(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let payload: CompactChatBody = if body.is_empty() {
        CompactChatBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?
    };
    let outcome = state
        .runtime
        .compact_chat(&chat_id, payload.expected_branch_id.as_deref())
        .await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing compact response: {e}"))
    })?))
}

#[derive(Debug, Default, Deserialize)]
pub struct ChatOutlineQuery {
    #[serde(default)]
    pub branch_id: Option<String>,
}

/// `GET /v1/chats/{id}/outline`
pub async fn get_chat_outline(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ChatOutlineQuery>,
) -> ApiResult<Json<Value>> {
    let items = state
        .runtime
        .get_chat_outline(&id, query.branch_id.as_deref())
        .await?;
    Ok(Json(json!({ "chat_id": id, "items": items })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ChatNodesQuery {
    #[serde(default)]
    pub branch_id: Option<String>,
    #[serde(default)]
    pub before_depth: Option<u32>,
    #[serde(default)]
    pub after_depth: Option<u32>,
    #[serde(default = "default_nodes_limit")]
    pub limit: usize,
}

fn default_nodes_limit() -> usize {
    30
}

/// `GET /v1/chats/{id}/nodes`
pub async fn get_chat_nodes(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ChatNodesQuery>,
) -> ApiResult<Json<Value>> {
    let window = state
        .runtime
        .get_chat_nodes(
            &id,
            query.branch_id.as_deref(),
            query.before_depth,
            query.after_depth,
            query.limit,
        )
        .await?;
    Ok(Json(serde_json::to_value(window).map_err(|e| {
        ApiError::internal(format!("failed serializing chat node window: {e}"))
    })?))
}

/// `POST /v1/chats/{id}/messages`
pub async fn send_chat_message(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<SendMessageRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let resp = state.runtime.send_message(&id, req).await?;
    let val = serde_json::to_value(resp).map_err(|e| {
        ApiError::internal(format!("failed serializing send_message response: {e}"))
    })?;
    Ok((StatusCode::ACCEPTED, Json(val)))
}

/// `POST /v1/chats/{id}/nodes/{node_id}/edit`
pub async fn edit_chat_node(
    State(state): State<DaemonState>,
    ApiPath((chat_id, node_id)): ApiPath<(String, String)>,
    ApiJson(req): ApiJson<EditNodeRequest>,
) -> ApiResult<Json<Value>> {
    let outcome = state.runtime.edit_node(&chat_id, &node_id, req).await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing edit_node outcome: {e}"))
    })?))
}

/// `POST /v1/chats/{id}/nodes/{node_id}/branch`
pub async fn branch_chat_node(
    State(state): State<DaemonState>,
    ApiPath((chat_id, node_id)): ApiPath<(String, String)>,
    ApiJson(req): ApiJson<BranchNodeRequest>,
) -> ApiResult<Json<Value>> {
    let outcome = state.runtime.branch_node(&chat_id, &node_id, req).await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing branch_node outcome: {e}"))
    })?))
}

/// `POST /v1/chats/{id}/nodes/{node_id}/revert`
pub async fn revert_chat_node(
    State(state): State<DaemonState>,
    ApiPath((chat_id, node_id)): ApiPath<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: RevertNodeRequest = if body.is_empty() {
        RevertNodeRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?
    };
    let outcome = state.runtime.revert_node(&chat_id, &node_id, req).await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing revert_node outcome: {e}"))
    })?))
}

/// `POST /v1/chats/{id}/reverts/{group_id}/undo`
pub async fn undo_chat_revert(
    State(state): State<DaemonState>,
    ApiPath((chat_id, group_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let outcome = state.runtime.undo_revert(&chat_id, &group_id).await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing undo_revert outcome: {e}"))
    })?))
}

/// `POST /v1/chats/{id}/branches/{branch_id}/activate`
pub async fn activate_chat_branch(
    State(state): State<DaemonState>,
    ApiPath((chat_id, branch_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let chat = state.runtime.activate_branch(&chat_id, &branch_id).await?;
    Ok(Json(json!({ "chat": chat })))
}

/// A separate URL ensures older daemons cannot silently discard a turn ID.
pub async fn interrupt_chat_turn(
    State(state): State<DaemonState>,
    ApiPath((chat_id, turn_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let interrupted = state.runtime.chat_engine().interrupt_turn(&chat_id, &turn_id);
    Ok(Json(json!({
        "chat_id": chat_id,
        "turn_id": turn_id,
        "interrupted": interrupted,
    })))
}

/// `POST /v1/chats/{id}/interrupt`
pub async fn interrupt_chat(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let interrupted = state.runtime.interrupt_chat(&chat_id).await?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "interrupted": interrupted,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ReactionBody {
    pub emoji: String,
    #[serde(default = "default_user_actor")]
    pub actor: String,
}

fn default_user_actor() -> String {
    "user".to_string()
}

/// `POST /v1/chats/{id}/nodes/{node_id}/reactions`
pub async fn add_node_reaction(
    State(state): State<DaemonState>,
    ApiPath((chat_id, node_id)): ApiPath<(String, String)>,
    ApiJson(body): ApiJson<ReactionBody>,
) -> ApiResult<Json<Value>> {
    let reactions = state
        .runtime
        .add_reaction(&chat_id, &node_id, body.emoji, body.actor)
        .await?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "node_id": node_id,
        "reactions": reactions,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct RemoveReactionQuery {
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
}

/// `DELETE /v1/chats/{id}/nodes/{node_id}/reactions?emoji=...&actor=user`
///
/// Also accepts optional JSON body `{ "emoji": "...", "actor"?: "user" }` if query params omitted.
pub async fn remove_node_reaction(
    State(state): State<DaemonState>,
    ApiPath((chat_id, node_id)): ApiPath<(String, String)>,
    ApiQuery(query): ApiQuery<RemoveReactionQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let (emoji, actor) = if let Some(emoji) = query.emoji.filter(|s| !s.is_empty()) {
        (emoji, query.actor.unwrap_or_else(default_user_actor))
    } else if !body.is_empty() {
        let parsed: ReactionBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?;
        (parsed.emoji, parsed.actor)
    } else {
        return Err(ApiError::bad_request(
            "invalid_argument",
            "DELETE reactions requires `emoji` query param or JSON body `{ \"emoji\": \"...\" }`",
        ));
    };

    let reactions = state
        .runtime
        .remove_reaction(&chat_id, &node_id, &emoji, &actor)
        .await?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "node_id": node_id,
        "reactions": reactions,
    })))
}

/// `POST /v1/chats/{id}/memory-snapshot/refresh`
///
/// Explicitly refreshes the Chat session's locked Zone-1 personal memory snapshot (PRD §4.2).
pub async fn refresh_chat_memory_snapshot(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let snapshot = state.runtime.refresh_chat_memory_snapshot(&chat_id).await?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "snapshot": snapshot,
    })))
}

#[derive(Debug, Deserialize)]
pub struct TypingStateBody {
    pub typing: bool,
}

/// `PUT /v1/chats/{id}/typing`
///
/// Signals whether the user is currently typing in this chat so Decision C Subagent Work
/// completion reports defer proactive wake-up until typing ends (PRD §4.1).
pub async fn put_chat_typing_state(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
    ApiJson(body): ApiJson<TypingStateBody>,
) -> ApiResult<Json<Value>> {
    let _ = state.runtime.get_chat(&chat_id).await?;
    state.runtime.set_chat_typing_state(&chat_id, body.typing);
    Ok(Json(json!({
        "chat_id": chat_id,
        "typing": body.typing,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListWorkNotificationsQuery {
    #[serde(default)]
    pub status: Option<WorkNotificationStatus>,
    #[serde(default = "default_notifications_limit")]
    pub limit: usize,
    pub before_id: Option<String>,
    pub branch_id: Option<String>,
    #[serde(default)]
    pub order: InboxOrder,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InboxOrder {
    #[default]
    Asc,
    Desc,
}

fn default_notifications_limit() -> usize {
    50
}

/// `GET /v1/chats/{id}/work-notifications?status=unread|delivered|acknowledged|dismissed&limit=50`
pub async fn list_chat_work_notifications(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ListWorkNotificationsQuery>,
) -> ApiResult<Json<Value>> {
    if state.runtime.storage().chats().is_temporary_id(&chat_id) {
        // Check existence, but never query a branch in the persistent Work database.
        state.runtime.get_chat(&chat_id).await?;
        return Ok(Json(json!({
            "chat_id": chat_id, "branch_id": query.branch_id,
            "next_before_id": null, "notifications": [],
        })));
    }
    let page = state.runtime.storage().works()
        .inbox_page(&chat_id, openo1_storage::repo::works::notifications::InboxQuery {
            status: query.status,
            branch_id: query.branch_id.clone(),
            before_id: query.before_id,
            descending: matches!(query.order, InboxOrder::Desc),
            proactive: false,
            limit: query.limit,
        })
        .await?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "branch_id": query.branch_id,
        "next_before_id": page.next_before_id,
        "notifications": page.notifications,
    })))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use openo1_core::ScriptedMockModelClient;
    use openo1_protocol::EventMsg;
    use openo1_runtime::{EventFilter, OpenO1Runtime};
    use tokio::time::{Duration, timeout};
    use tokio_util::sync::CancellationToken;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn chat_tree_pairs_the_start_cursor_with_its_turn_until_abort() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let model = ScriptedMockModelClient::new().with_delay(Duration::from_secs(60));
        runtime
            .model_pool()
            .set_override_client(Arc::new(model), "mock", false);
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let state = DaemonState::new(
            Arc::clone(&runtime),
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        let tree = || {
            get_chat_tree(
                State(state.clone()),
                ApiPath(chat.id.clone()),
                ApiQuery(ChatTreeQuery::default()),
            )
        };
        let mut events = runtime.subscribe_events(EventFilter::default());
        let sent = runtime
            .send_message(
                &chat.id,
                SendMessageRequest {
                    content: "question".into(),
                    expected_branch_id: Some(chat.active_branch_id.clone()),
                    ..Default::default()
                },
            )
            .await?;
        let seq = timeout(LIMIT, async {
            while let Some(event) = events.recv().await {
                if let EventMsg::TurnStarted { turn_id } = event.event {
                    assert_eq!(turn_id, sent.turn_id);
                    return event.seq;
                }
            }
            panic!("missing Chat start");
        })
        .await?;
        // Broadcast precedes delivery of the receipt to the publishing task.
        timeout(LIMIT, async {
            while let Some((_, None)) = runtime.chat_engine().streaming_turn(&chat.id) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let Json(view) = tree().await.unwrap();
        assert_eq!(view["streaming_turn_id"], sent.turn_id);
        assert_eq!(view["streaming_turn_start_seq"], seq);
        assert!(runtime.interrupt_chat(&chat.id).await?);
        timeout(LIMIT, runtime.wait_for_chat_turn(&chat.id)).await??;
        let Json(view) = tree().await.unwrap();
        assert_eq!(view.get("streaming_turn_id"), Some(&Value::Null));
        assert_eq!(view.get("streaming_turn_start_seq"), Some(&Value::Null));
        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn fork_chat_route_isolates_temporary_and_returns_created() -> anyhow::Result<()> {
        use axum::body::{Body, to_bytes};
        use axum::http::{Method, Request, header};
        use tower::ServiceExt;

        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let state = DaemonState::new(
            Arc::clone(&runtime),
            crate::SecurityConfig::new("test-token", 0, vec![]),
            0,
            CancellationToken::new(),
        );
        let app = crate::build_router(state);

        let src_tmp = runtime
            .create_chat(CreateChat {
                temporary: true,
                title: Some("Tmp HTTP".into()),
                ..Default::default()
            })
            .await?;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/chats/{}/fork", src_tmp.id))
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())?;
        let res = app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::CREATED);
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 16_384).await?)?;
        let forked_id = body["chat"]["id"].as_str().expect("forked id");
        assert!(forked_id.starts_with("chat_tmp_"));
        assert_ne!(forked_id, src_tmp.id);
        assert_eq!(body["chat"]["temporary"], json!(true));
        assert!(body["chat"]["external_source"].is_null());
        assert!(body["chat"]["external_id"].is_null());

        let disk_count: i64 = runtime
            .storage()
            .db()
            .read_interactive(|conn| {
                conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                    .map_err(Into::into)
            })
            .await?;
        assert_eq!(disk_count, 0, "temporary HTTP fork must not write openo1.db");

        let src_perm = runtime
            .create_chat(CreateChat {
                title: Some("Perm HTTP".into()),
                ..Default::default()
            })
            .await?;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/chats/{}/fork", src_perm.id))
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())?;
        let res = app.oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::CREATED);
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 16_384).await?)?;
        assert_eq!(body["chat"]["temporary"], json!(false));
        assert_ne!(body["chat"]["id"].as_str(), Some(src_perm.id.as_str()));

        runtime.shutdown().await?;
        Ok(())
    }
}
