use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use openo1_storage::CreateMemory;
use openo1_storage::CreateThinkingThread;
use openo1_storage::DreamConfig;
use openo1_storage::DreamTriggerKind;
use openo1_storage::MemoryLayer;
use openo1_storage::MemoryStatus;
use openo1_storage::RecallRequest;
use openo1_storage::ThinkingThreadStatus;
use openo1_storage::UpdateMemoryPatch;
use openo1_storage::UpdateThinkingThread;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::error::ApiError;
use crate::error::ApiJson;
use crate::error::ApiPatch;
use crate::error::ApiPath;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::routes::projects::ExpectedVersionQuery;
use crate::routes::projects::resolve_expected_version;
use crate::state::DaemonState;

#[derive(Debug, Default, Deserialize)]
pub struct ListMemoriesQuery {
    #[serde(default)]
    pub layer: Option<MemoryLayer>,
    #[serde(default)]
    pub status: Option<MemoryStatus>,
}

/// `GET /v1/memories`
pub async fn list_memories(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListMemoriesQuery>,
) -> ApiResult<Json<Value>> {
    let memories = state
        .runtime
        .list_memories(query.layer, query.status)
        .await?;
    Ok(Json(json!({ "memories": memories })))
}

/// `POST /v1/memories`
pub async fn create_memory(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<CreateMemory>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let memory = state.runtime.create_memory(input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "memory": memory }))))
}

#[derive(Debug, Default, Deserialize)]
pub struct GetMemoryQuery {
    #[serde(default)]
    pub include_chain: bool,
}

/// `GET /v1/memories/{id}`
pub async fn get_memory(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<GetMemoryQuery>,
) -> ApiResult<Json<Value>> {
    let storage = state.runtime.storage().memory();
    let Some(memory) = storage.get_memory(&id).await? else {
        return Err(ApiError::not_found("memory", id));
    };
    if query.include_chain {
        let chain = storage.get_memory_version_chain(&memory.chain_id).await?;
        Ok(Json(json!({ "memory": memory, "version_chain": chain })))
    } else {
        Ok(Json(json!({ "memory": memory })))
    }
}

/// `PATCH /v1/memories/{id}`
pub async fn update_memory(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiPatch(patch): ApiPatch<UpdateMemoryPatch>,
) -> ApiResult<Json<Value>> {
    let memory = state.runtime.update_memory(&id, patch).await?;
    Ok(Json(json!({ "memory": memory })))
}

/// `DELETE /v1/memories/{id}?expected_version=<u64>`
pub async fn delete_memory(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ExpectedVersionQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let expected_version = resolve_expected_version(query.expected_version, &body)?;
    state.runtime.delete_memory(&id, expected_version).await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

/// `POST /v1/memories/{id}/restore`
pub async fn restore_memory(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let memory = state.runtime.restore_memory(&id).await?;
    Ok(Json(json!({ "memory": memory })))
}

/// `POST /v1/memories/recall`
pub async fn recall_memories(
    State(state): State<DaemonState>,
    ApiJson(req): ApiJson<RecallRequest>,
) -> ApiResult<Json<Value>> {
    let hits = state.runtime.recall_memories(req).await?;
    Ok(Json(json!({ "hits": hits })))
}

#[derive(Debug, Default, Deserialize)]
pub struct MemoryMeshQuery {
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default = "default_mesh_limit")]
    pub limit: usize,
}

fn default_mesh_limit() -> usize {
    200
}

/// `GET /v1/memory-mesh`
pub async fn list_memory_mesh(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<MemoryMeshQuery>,
) -> ApiResult<Json<Value>> {
    let edges = state
        .runtime
        .list_memory_mesh(query.node_id.as_deref(), query.limit)
        .await?;
    Ok(Json(json!({ "edges": edges })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListThinkingThreadsQuery {
    #[serde(default)]
    pub status: Option<ThinkingThreadStatus>,
}

/// `GET /v1/thinking-threads`
pub async fn list_thinking_threads(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListThinkingThreadsQuery>,
) -> ApiResult<Json<Value>> {
    let threads = state.runtime.list_thinking_threads(query.status).await?;
    Ok(Json(json!({ "threads": threads })))
}

/// `POST /v1/thinking-threads`
pub async fn create_thinking_thread(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<CreateThinkingThread>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let thread = state.runtime.create_thinking_thread(input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "thread": thread }))))
}

#[derive(Debug, Deserialize)]
pub struct PatchThinkingThreadBody {
    #[serde(default)]
    pub expected_version: Option<u64>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub summary_line: Option<String>,
    #[serde(default)]
    pub status: Option<ThinkingThreadStatus>,
    #[serde(default)]
    pub user_locked: Option<bool>,
    /// Optional target thread ID to merge this thread into.
    #[serde(default)]
    pub merge_into_thread_id: Option<String>,
}

/// `PATCH /v1/thinking-threads/{id}`
pub async fn update_thinking_thread(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<PatchThinkingThreadBody>,
) -> ApiResult<Json<Value>> {
    apply_thinking_thread_patch(&state, id, body).await
}

#[derive(Debug, Deserialize)]
pub struct PatchThinkingThreadCollectionBody {
    pub id: String,
    #[serde(flatten)]
    pub patch: PatchThinkingThreadBody,
}

/// `PATCH /v1/thinking-threads` (collection form carrying `{ "id": "thd_...", ... }`).
pub async fn update_thinking_thread_collection(
    State(state): State<DaemonState>,
    ApiJson(body): ApiJson<PatchThinkingThreadCollectionBody>,
) -> ApiResult<Json<Value>> {
    apply_thinking_thread_patch(&state, body.id, body.patch).await
}

async fn apply_thinking_thread_patch(
    state: &DaemonState,
    id: String,
    body: PatchThinkingThreadBody,
) -> ApiResult<Json<Value>> {
    if let Some(target_id) = body.merge_into_thread_id {
        let moved_entries = state
            .runtime
            .storage()
            .memory()
            .merge_thinking_threads(&id, &target_id)
            .await?;
        return Ok(Json(json!({
            "merged": true,
            "source_thread_id": id,
            "target_thread_id": target_id,
            "moved_entries": moved_entries,
        })));
    }

    let expected_version = body.expected_version.ok_or_else(|| {
        ApiError::bad_request(
            "invalid_argument",
            "PATCH thinking-thread requires `expected_version` (or `merge_into_thread_id`)",
        )
    })?;
    let patch = UpdateThinkingThread {
        expected_version,
        topic: body.topic,
        summary_line: body.summary_line,
        status: body.status,
        user_locked: body.user_locked,
    };
    let thread = state.runtime.update_thinking_thread(&id, patch).await?;
    Ok(Json(json!({ "thread": thread })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ThinkingEntriesQuery {
    #[serde(default = "default_entries_limit")]
    pub limit: usize,
}

fn default_entries_limit() -> usize {
    200
}

/// `GET /v1/thinking-threads/{id}/entries`
pub async fn list_thinking_thread_entries(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ThinkingEntriesQuery>,
) -> ApiResult<Json<Value>> {
    let entries = state
        .runtime
        .list_thinking_thread_entries(&id, query.limit)
        .await?;
    Ok(Json(json!({ "thread_id": id, "entries": entries })))
}

/// `GET /v1/dream/config`
pub async fn get_dream_config(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let config = state.runtime.get_dream_config().await?;
    let pending_turns = state
        .runtime
        .storage()
        .chats()
        .count_pending_dream_turns()
        .await
        .unwrap_or(0);
    let day_ago_ms = crate::lock::now_epoch_ms().saturating_sub(24 * 60 * 60 * 1_000);
    let tokens_used_24h = state
        .runtime
        .storage()
        .memory()
        .dream_tokens_used_since(day_ago_ms)
        .await
        .unwrap_or(0);
    Ok(Json(json!({
        "config": config,
        "pending_turns": pending_turns,
        "tokens_used_24h": tokens_used_24h,
    })))
}

/// `PUT /v1/dream/config`
pub async fn put_dream_config(
    State(state): State<DaemonState>,
    ApiJson(cfg): ApiJson<DreamConfig>,
) -> ApiResult<Json<Value>> {
    let config = state.runtime.put_dream_config(cfg).await?;
    Ok(Json(json!({ "config": config })))
}

#[derive(Debug, Default, Deserialize)]
pub struct TriggerDreamBody {
    #[serde(default)]
    pub trigger_kind: Option<DreamTriggerKind>,
}

/// `POST /v1/dream/trigger`
///
/// Spawns the single-flight Dream consolidation run on a detached Tokio task so HTTP client
/// disconnect never aborts an in-progress consolidation, and returns `200 OK` with the
/// completed `DreamRun` (or `409 Conflict` `dream_already_running`).
pub async fn trigger_dream(
    State(state): State<DaemonState>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let trigger = if body.is_empty() {
        DreamTriggerKind::Manual
    } else {
        let parsed: TriggerDreamBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?;
        parsed.trigger_kind.unwrap_or(DreamTriggerKind::Manual)
    };
    // The HTTP waiter may disappear, but the detached task still observes
    // daemon shutdown even when the idle/nightly scheduler is disabled.
    let run = tokio::spawn(async move {
        state
            .until_shutdown(state.runtime.trigger_dream(trigger))
            .await
    })
    .await
    .map_err(|e| ApiError::internal(format!("dream task panicked or was aborted: {e}")))??;
    Ok(Json(json!({ "run": run })))
}

/// `POST /v1/dream/cancel`
pub async fn cancel_dream(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let cancelled = state.runtime.cancel_dream().await?;
    Ok(Json(json!({ "cancelled": cancelled })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListDreamRunsQuery {
    #[serde(default = "default_dream_runs_limit")]
    pub limit: usize,
}

fn default_dream_runs_limit() -> usize {
    50
}

/// `GET /v1/dream/runs`
pub async fn list_dream_runs(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListDreamRunsQuery>,
) -> ApiResult<Json<Value>> {
    let runs = state.runtime.list_dream_runs(query.limit).await?;
    Ok(Json(json!({ "runs": runs })))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use openo1_core::{ModelResponse, ScriptedMockModelClient};
    use openo1_protocol::{EventMsg, ResponseItem, Role};
    use openo1_runtime::{EventFilter, EventSubscription, OpenO1Runtime};
    use openo1_storage::{DreamRunStatus, Storage};
    use tokio::time::{Duration, timeout};
    use tokio_util::sync::CancellationToken;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(5);

    async fn fixture(
        model: ScriptedMockModelClient,
    ) -> anyhow::Result<(tempfile::TempDir, DaemonState)> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        runtime
            .model_pool()
            .set_override_client(Arc::new(model), "mock", false);
        let chat = runtime.create_chat(Default::default()).await?;
        runtime
            .storage()
            .chats()
            .append_node(serde_json::from_value(json!({
                "chat_id": chat.id, "role": "user", "content_text": "Pending Dream input"
            }))?)
            .await?;
        // No scheduler. The daemon token must reach manual runs independently.
        let state = DaemonState::new(
            runtime,
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        Ok((home, state))
    }

    async fn next_dream_event(events: &mut EventSubscription, expected: &str) -> String {
        timeout(LIMIT, async {
            while let Some(event) = events.recv().await {
                if let EventMsg::DreamLifecycle { run_id, status, .. } = event.event {
                    assert_eq!(status, expected);
                    return run_id;
                }
            }
            panic!("missing Dream lifecycle event");
        })
        .await
        .expect("Dream lifecycle stalled")
    }

    #[tokio::test]
    async fn manual_dream_releases_http_drain_before_runtime_shutdown() -> anyhow::Result<()> {
        let (home, state) =
            fixture(ScriptedMockModelClient::new().with_delay(Duration::from_secs(60))).await?;
        let mut events = state.runtime.subscribe_events(EventFilter::default());
        let request = tokio::spawn(trigger_dream(State(state.clone()), Bytes::new()));
        let run_id = next_dream_event(&mut events, "running").await;
        state.shutdown.cancel();
        let error = timeout(LIMIT, request).await??.unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.code, "runtime_shutting_down");
        // Axum must drain first. Calling runtime.shutdown earlier could mask a missing cancel.
        assert_eq!(next_dream_event(&mut events, "cancelled").await, run_id);
        timeout(LIMIT, state.runtime.shutdown()).await??;
        // Bypass runtime startup recovery, which would hide an orphaned row.
        let storage = Storage::open_in_dir(home.path())?;
        let runs = storage.memory().list_dream_runs(2).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run_id);
        assert_eq!(runs[0].status, DreamRunStatus::Cancelled);
        assert!(runs[0].finished_at_ms.is_some());
        assert_eq!(storage.chats().count_pending_dream_turns().await?, 1);
        storage.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn client_disconnect_keeps_manual_dream_alive() -> anyhow::Result<()> {
        let model = ScriptedMockModelClient::new();
        model
            .push_response(ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "{}")],
                usage: Default::default(),
            })
            .await;
        let (_home, state) = fixture(model).await?;
        let mut events = state.runtime.subscribe_events(EventFilter::default());
        let mut request = Box::pin(trigger_dream(State(state.clone()), Bytes::new()));
        assert!(futures::poll!(&mut request).is_pending());
        let run_id = next_dream_event(&mut events, "running").await;
        drop(request);
        assert_eq!(next_dream_event(&mut events, "completed").await, run_id);
        let runs = state.runtime.list_dream_runs(2).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run_id);
        assert_eq!(runs[0].nodes_digested, 1);
        state.runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn explicit_cancel_preserves_the_single_active_run() -> anyhow::Result<()> {
        let (_home, state) =
            fixture(ScriptedMockModelClient::new().with_delay(Duration::from_secs(60))).await?;
        let mut events = state.runtime.subscribe_events(EventFilter::default());
        let request = tokio::spawn(trigger_dream(State(state.clone()), Bytes::new()));
        let run_id = next_dream_event(&mut events, "running").await;
        let error = timeout(LIMIT, trigger_dream(State(state.clone()), Bytes::new()))
            .await?
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.code, "dream_already_running");
        let Json(response) = cancel_dream(State(state.clone())).await.unwrap();
        assert_eq!(response["cancelled"], true);
        let Json(response) = timeout(LIMIT, request).await??.unwrap();
        assert_eq!(response["run"]["id"], run_id);
        assert_eq!(response["run"]["status"], "cancelled");
        assert_eq!(state.runtime.list_dream_runs(2).await?.len(), 1);
        state.runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn already_stopping_daemon_rejects_dream_and_provider_probe() -> anyhow::Result<()> {
        let (_home, state) = fixture(ScriptedMockModelClient::new()).await?;
        state.shutdown.cancel();
        let dream = trigger_dream(State(state.clone()), Bytes::new())
            .await
            .unwrap_err();
        let probe = crate::routes::system::test_model_provider(
            State(state.clone()),
            ApiPath("missing".into()),
        )
        .await
        .unwrap_err();
        for error in [dream, probe] {
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert_eq!(error.code, "runtime_shutting_down");
        }
        assert!(state.runtime.list_dream_runs(1).await?.is_empty());
        state.runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn la2_http_routes_reject_create_patch_restore_but_allow_delete() -> anyhow::Result<()> {
        use axum::body::{Body, to_bytes};
        use axum::http::{Method, Request, header};
        use openo1_runtime::{SaveExplicitMemoryInput, SaveExplicitMemoryOutcome};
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

        let send = |method: Method, uri: String, body: Option<Value>| {
            let mut builder = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::AUTHORIZATION, "Bearer test-token");
            let payload = match body {
                Some(val) => {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                    Body::from(val.to_string())
                }
                None => Body::empty(),
            };
            app.clone().oneshot(builder.body(payload).unwrap())
        };

        let create_res = send(
            Method::POST,
            "/v1/memories".into(),
            Some(json!({
                "layer": "L-A2",
                "title": "manual",
                "summary_text": "blocked"
            })),
        )
        .await?;
        assert_eq!(create_res.status(), StatusCode::BAD_REQUEST);

        let input_v1: SaveExplicitMemoryInput = serde_json::from_value(json!({
            "title": "lang",
            "summary_text": "Prefer Rust",
            "attribution": "explicit_remember",
            "scope": "long_term",
            "source_chat_id": "c1",
            "source_node_range": "n1"
        }))?;
        let SaveExplicitMemoryOutcome::Created(v1) = runtime
            .memory_service()
            .save_explicit_memory_from_chat(input_v1)
            .await?
        else {
            panic!("expected Created");
        };
        let input_v2: SaveExplicitMemoryInput = serde_json::from_value(json!({
            "title": "lang",
            "summary_text": "Prefer Rust and Zig",
            "attribution": "explicit_remember",
            "scope": "long_term",
            "supersede_memory_id": v1.id,
            "source_chat_id": "c1",
            "source_node_range": "n2"
        }))?;
        let SaveExplicitMemoryOutcome::Updated(v2) = runtime
            .memory_service()
            .save_explicit_memory_from_chat(input_v2)
            .await?
        else {
            panic!("expected Updated");
        };

        let patch_res = send(
            Method::PATCH,
            format!("/v1/memories/{}", v2.id),
            Some(json!({ "expected_version": v2.version, "summary_text": "tamper" })),
        )
        .await?;
        assert_eq!(patch_res.status(), StatusCode::BAD_REQUEST);

        let restore_v1 = send(
            Method::POST,
            format!("/v1/memories/{}/restore", v1.id),
            None,
        )
        .await?;
        assert_eq!(restore_v1.status(), StatusCode::BAD_REQUEST);

        let delete_res = send(
            Method::DELETE,
            format!("/v1/memories/{}?expected_version={}", v2.id, v2.version),
            None,
        )
        .await?;
        assert_eq!(delete_res.status(), StatusCode::OK);
        let deleted_body: Value = serde_json::from_slice(&to_bytes(delete_res.into_body(), 8192).await?)?;
        assert_eq!(deleted_body["deleted"], json!(true));

        let restore_v2 = send(
            Method::POST,
            format!("/v1/memories/{}/restore", v2.id),
            None,
        )
        .await?;
        assert_eq!(restore_v2.status(), StatusCode::BAD_REQUEST);

        runtime.shutdown().await?;
        Ok(())
    }
}
