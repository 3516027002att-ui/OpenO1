//! HTTP endpoints for OpenUI Lang (`/v1/openui/*`).
//!
//! All routes sit behind `security_and_idempotency_middleware` (`4 MiB` JSON body cap,
//! Host/Origin/CORS checks, constant-time Bearer auth, and idempotency cache).
//! - `POST /v1/openui/documents/{id}/events` and `POST /v1/openui/documents/{id}/patch`
//!   additionally require an explicit non-empty `Idempotency-Key` header.
//! - `POST /v1/openui/query` only dispatches allowlisted read-only UI tools and never
//!   writes to LLM `tool_calls` history.

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use openo1_runtime::{PatchSourceInput, PatchStateInput, QueryRpcInput, SubmitEventInput};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};
use crate::state::DaemonState;

#[derive(Debug, Default, Deserialize)]
pub struct ListOpenUiQuery {
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub branch_id: Option<String>,
    #[serde(default)]
    pub work_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct GetOpenUiQuery {
    #[serde(default)]
    pub chat_id: Option<String>,
}

fn require_idempotency_key(headers: &HeaderMap) -> ApiResult<()> {
    let present = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    if !present {
        return Err(ApiError::bad_request(
            "idempotency_key_required",
            "该接口要求提供非空的 Idempotency-Key 请求头。",
        ));
    }
    Ok(())
}

/// `GET /v1/openui/library`
pub async fn get_library(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let spec = state.runtime.openui().library_spec();
    let allowed_tools = state.runtime.openui().allowed_tools();
    Ok(Json(json!({
        "library": spec,
        "mode": "read_only",
        "allowed_tools": allowed_tools,
    })))
}

/// `GET /v1/openui/documents?chat_id=...&branch_id=...&work_id=...`
pub async fn list_documents(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListOpenUiQuery>,
) -> ApiResult<Json<Value>> {
    let docs = if let Some(chat_id) = query.chat_id.as_deref() {
        state
            .runtime
            .openui()
            .list_chat_documents(chat_id, query.branch_id.as_deref())
            .await?
    } else if let Some(work_id) = query.work_id.as_deref() {
        state.runtime.openui().list_work_documents(work_id).await?
    } else {
        return Err(ApiError::bad_request(
            "invalid_query",
            "请提供 chat_id 或 work_id 查询参数。",
        ));
    };
    Ok(Json(json!({ "documents": docs })))
}

/// `GET /v1/openui/documents/{id}?chat_id=...`
pub async fn get_document(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<GetOpenUiQuery>,
) -> ApiResult<Json<Value>> {
    let doc = state
        .runtime
        .openui()
        .get_document(&id, query.chat_id.as_deref())
        .await?;
    Ok(Json(json!({ "document": doc })))
}

/// `PATCH /v1/openui/documents/{id}/state`
pub async fn patch_state(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(payload): ApiJson<PatchStateInput>,
) -> ApiResult<Json<Value>> {
    let doc = state.runtime.openui().patch_state(&id, payload).await?;
    Ok(Json(json!({ "document": doc })))
}

/// `POST /v1/openui/documents/{id}/events` (`@ToAssistant`, requires `Idempotency-Key`)
pub async fn submit_event(
    State(state): State<DaemonState>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    ApiJson(payload): ApiJson<SubmitEventInput>,
) -> ApiResult<Json<Value>> {
    require_idempotency_key(&headers)?;
    let resp = state.runtime.openui().submit_event(&id, payload).await?;
    Ok(Json(serde_json::to_value(resp).map_err(|e| {
        ApiError::internal(format!("failed serializing event response: {e}"))
    })?))
}

/// `POST /v1/openui/query` (read-only allowlisted UI tools; never enters LLM `tool_calls`)
pub async fn execute_query(
    State(state): State<DaemonState>,
    ApiJson(payload): ApiJson<QueryRpcInput>,
) -> ApiResult<Json<Value>> {
    let resp = state.runtime.openui().execute_query(payload).await?;
    Ok(Json(serde_json::to_value(resp).map_err(|e| {
        ApiError::internal(format!("failed serializing query response: {e}"))
    })?))
}

/// `POST /v1/openui/documents/{id}/patch` (Canvas Edit Mode atomic merge, requires `Idempotency-Key`)
pub async fn patch_source(
    State(state): State<DaemonState>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    ApiJson(payload): ApiJson<PatchSourceInput>,
) -> ApiResult<Json<Value>> {
    require_idempotency_key(&headers)?;
    let doc = state.runtime.openui().patch_source(&id, payload).await?;
    Ok(Json(json!({ "document": doc })))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use openo1_protocol::EventScope;
    use openo1_runtime::OpenO1Runtime;
    use openo1_storage::{
        AppendChatNode, ChatRole, CreateChat, DreamState, OpenUiOwnerKind, OpenUiSurface,
        UpsertOpenUiDocument, sha256_hex,
    };
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    use crate::{DaemonState, SecurityConfig, build_router};

    fn req(method: &str, path: &str, idem: Option<&str>, body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("Host", "127.0.0.1:3000")
            .header("Authorization", "Bearer test");
        if let Some(k) = idem {
            builder = builder.header("Idempotency-Key", k);
        }
        if let Some(val) = body {
            builder = builder.header("Content-Type", "application/json");
            builder.body(Body::from(val.to_string())).unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        }
    }

    async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn openui_http_security_cas_lineage_temp_isolation_and_delete_cleanup()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let router = build_router(DaemonState::new(
            Arc::clone(&runtime),
            SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        ));

        // 1. Health advertises openui_v1.
        let (st, health) = read_json(
            router
                .clone()
                .oneshot(req("GET", "/v1/health", None, None))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health["openui_v1"], true);

        // 2. Persistent chat + node + OpenUI document.
        let chat = runtime
            .storage()
            .chats()
            .create_chat(CreateChat {
                title: Some("OpenUI test".into()),
                ..Default::default()
            })
            .await?;
        let node = runtime
            .storage()
            .chats()
            .append_node(AppendChatNode {
                id: None,
                chat_id: chat.id.clone(),
                parent_id: None,
                branch_id: Some(chat.active_branch_id.clone()),
                role: ChatRole::Assistant,
                content_text: String::new(),
                reasoning_text: None,
                attachments: Vec::new(),
                annotations: Vec::new(),
                tool_calls: Vec::new(),
                usage: None,
                metadata: json!({}),
                dream_state: DreamState::Skipped,
            })
            .await?;

        let source = "root = Text(\"hello\")";
        let doc = runtime
            .openui()
            .save_document(
                EventScope {
                    project_id: None,
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                UpsertOpenUiDocument {
                    doc_id: Some("ouid_test_1".into()),
                    owner_kind: OpenUiOwnerKind::ChatNode,
                    chat_id: Some(chat.id.clone()),
                    branch_id: Some(node.branch_id.clone()),
                    node_id: Some(node.id.clone()),
                    work_id: None,
                    title: "Demo".into(),
                    surface: OpenUiSurface::Canvas,
                    library_id: "openo1-core".into(),
                    library_version: "1.0.0".into(),
                    source_text: source.into(),
                    state_json: Some("{}".into()),
                    saved_queries_json: Some("{}".into()),
                },
            )
            .await?;
        assert_eq!(doc.revision, 1);

        // 3. Cross-owner overwrite must be rejected.
        let other_chat = runtime
            .storage()
            .chats()
            .create_chat(CreateChat {
                title: Some("Other".into()),
                ..Default::default()
            })
            .await?;
        let clash = runtime
            .storage()
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: Some("ouid_test_1".into()),
                owner_kind: OpenUiOwnerKind::ChatNode,
                chat_id: Some(other_chat.id.clone()),
                branch_id: Some(other_chat.active_branch_id.clone()),
                node_id: None,
                work_id: None,
                title: "Hijack".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"hijack\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await;
        assert!(clash.is_err(), "cross-owner doc_id overwrite must fail");

        // 4. `validate_read_only_source` rejects forbidden Query("shell", {}).
        assert!(
            runtime
                .openui()
                .validate_read_only_source("q = Query(\"shell\", {})\nroot = Text(\"x\")")
                .is_err()
        );

        // 5. Missing Idempotency-Key returns 400 on /events and /patch.
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/events",
                    None,
                    Some(json!({ "message": "hi" })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/patch",
                    None,
                    Some(json!({ "expected_revision": 1, "patch_source": "root = Text(\"v2\")" })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 6. Half-specified CAS and syntax error return 400; stale slice_hash returns 409; valid CAS succeeds.
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/patch",
                    Some("k-half"),
                    Some(json!({
                        "expected_revision": 1,
                        "patch_source": "root = Text(\"v2\")",
                        "component_id": "root"
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/patch",
                    Some("k-syntax"),
                    Some(json!({
                        "expected_revision": 1,
                        "patch_source": "root = Text("
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/patch",
                    Some("k-stale"),
                    Some(json!({
                        "expected_revision": 1,
                        "patch_source": "root = Text(\"v2\")",
                        "component_id": "root",
                        "expected_slice_hash": "deadbeef"
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        let good_hash = sha256_hex(b"Text(\"hello\")");
        let (st, patched) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/patch",
                    Some("k-ok"),
                    Some(json!({
                        "expected_revision": 1,
                        "patch_source": "root = Text(\"v2\")",
                        "component_id": "root",
                        "expected_slice_hash": good_hash
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "patch body: {patched}");
        assert_eq!(patched["document"]["revision"], 2);

        // 7. PATCH /state uses independent `state_revision` (unaffected by source patch above).
        let (st, st_ok) = read_json(
            router
                .clone()
                .oneshot(req(
                    "PATCH",
                    "/v1/openui/documents/ouid_test_1/state",
                    None,
                    Some(json!({ "expected_state_revision": 1, "state_json": "{\"$x\":1}" })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(st_ok["document"]["state_revision"], 2);
        assert_eq!(st_ok["document"]["source_revision"], 2);
        // Stale state_revision must still conflict with 409.
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "PATCH",
                    "/v1/openui/documents/ouid_test_1/state",
                    None,
                    Some(json!({ "expected_state_revision": 1, "state_json": "{\"$x\":2}" })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(st_ok["document"]["revision"], 3);

        // 8. Query RPC allowlist + forbidden tool rejection + Work/Chat isolation.
        let (st, q_ok) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/query",
                    None,
                    Some(json!({
                        "doc_id": "ouid_test_1",
                        "tool_name": "openui.library_info",
                        "args": {}
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(q_ok["data"]["id"], "openo1-core");

        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/query",
                    None,
                    Some(json!({
                        "doc_id": "ouid_test_1",
                        "tool_name": "shell",
                        "args": {}
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/query",
                    None,
                    Some(json!({
                        "doc_id": "ouid_test_1",
                        "tool_name": "nonexistent.tool",
                        "args": {}
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Work-scoped doc cannot read chat_outline.
        runtime
            .storage()
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: Some("ouid_work_1".into()),
                owner_kind: OpenUiOwnerKind::Work,
                chat_id: None,
                branch_id: None,
                node_id: None,
                work_id: Some("work_demo".into()),
                title: "Work".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"work\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await?;
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/query",
                    None,
                    Some(json!({
                        "doc_id": "ouid_work_1",
                        "tool_name": "openui.chat_outline",
                        "args": {}
                    })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 9. Stale branch rejects @ToAssistant with 409 Conflict.
        let _reverted = runtime
            .storage()
            .chats()
            .edit_node(&chat.id, &node.id, "edited".into(), None, None)
            .await?;
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "POST",
                    "/v1/openui/documents/ouid_test_1/events",
                    Some("k-stale-branch"),
                    Some(json!({ "message": "should fail" })),
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 10. Temporary chat doc stays strictly in-memory and disappears on delete.
        let temp_chat = runtime
            .storage()
            .chats()
            .create_chat(CreateChat {
                title: Some("Temp".into()),
                temporary: true,
                ..Default::default()
            })
            .await?;
        runtime
            .storage()
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: Some("ouid_temp_1".into()),
                owner_kind: OpenUiOwnerKind::ChatCanvas,
                chat_id: Some(temp_chat.id.clone()),
                branch_id: Some(temp_chat.active_branch_id.clone()),
                node_id: None,
                work_id: None,
                title: "Secret".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"ephemeral\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await?;
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req("GET", "/v1/openui/documents/ouid_temp_1", None, None))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        // Querying with a persistent chat_id hint must NOT leak temp doc.
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req(
                    "GET",
                    &format!("/v1/openui/documents/ouid_temp_1?chat_id={}", chat.id),
                    None,
                    None,
                ))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        runtime.storage().chats().delete_chat(&temp_chat.id).await?;
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req("GET", "/v1/openui/documents/ouid_temp_1", None, None))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // 11. Upload real `art_*` artifact, reference it alongside decoy `part_<id>`
        // (and verify a second real artifact whose suffix matches `part_<hex>` is NOT matched),
        // then assert `artifact_refs` drops to 0 after `delete_chat`.
        let (_, real_art) = runtime
            .storage()
            .settings()
            .put_artifact_bytes(
                b"hello openui image".to_vec(),
                openo1_storage::PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/plain".into(),
                    original_name: Some("real.txt".into()),
                    width: None,
                    height: None,
                    vision_caption: None,
                    perceptual_hash: None,
                    metadata: json!({}),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;
        let (_, decoy_art) = runtime
            .storage()
            .settings()
            .put_artifact_bytes(
                b"decoy artifact never referenced".to_vec(),
                openo1_storage::PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/plain".into(),
                    original_name: Some("decoy.txt".into()),
                    width: None,
                    height: None,
                    vision_caption: None,
                    perceptual_hash: None,
                    metadata: json!({}),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;
        let art_src = format!(
            "root = Stack(\"vertical\", 8, \"start\", [Text(\"p{}\"), Text(\"{}z\"), Text(\"art_1234_{}\"), Text(\"art_1234-{}\")])",
            decoy_art.artifact_id,
            decoy_art.artifact_id,
            decoy_art.artifact_id,
            real_art.artifact_id
        );
        runtime
            .openui()
            .save_document(
                EventScope {
                    project_id: None,
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                UpsertOpenUiDocument {
                    doc_id: Some("ouid_art_1".into()),
                    owner_kind: OpenUiOwnerKind::ChatCanvas,
                    chat_id: Some(chat.id.clone()),
                    branch_id: Some(chat.active_branch_id.clone()),
                    node_id: None,
                    work_id: None,
                    title: "ArtifactRef".into(),
                    surface: OpenUiSurface::Canvas,
                    library_id: "openo1-core".into(),
                    library_version: "1.0.0".into(),
                    source_text: art_src,
                    state_json: Some("{}".into()),
                    saved_queries_json: Some("{}".into()),
                },
            )
            .await?;
        let refs_before: Vec<String> = runtime
            .storage()
            .db()
            .read_interactive(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT artifact_id FROM artifact_refs
                     WHERE owner_kind = 'openui_document' AND owner_id = 'ouid_art_1'",
                )?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await?;
        assert_eq!(
            refs_before,
            vec![real_art.artifact_id.clone()],
            "word-boundary check must keep only real_art and ignore p<decoy_art>"
        );

        // 12. Deleting persistent chat cleans up its openui_documents rows and artifact_refs.
        runtime.storage().chats().delete_chat(&chat.id).await?;
        let (st, _) = read_json(
            router
                .clone()
                .oneshot(req("GET", "/v1/openui/documents/ouid_test_1", None, None))
                .await?,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let refs_after: i64 = runtime
            .storage()
            .db()
            .read_interactive(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM artifact_refs
                     WHERE owner_kind = 'openui_document' AND owner_id = 'ouid_art_1'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await?;
        assert_eq!(refs_after, 0, "artifact_refs must drop to 0 after delete_chat");

        runtime.shutdown().await?;
        drop(router);
        drop(runtime);
        home.close()?;
        Ok(())
    }
}
