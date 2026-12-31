use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use openo1_storage::ModelProviderKind;
use openo1_storage::UpsertModelBinding;
use openo1_storage::UpsertModelProfile;
use openo1_storage::UpsertModelProvider;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::error::ApiError;
use crate::error::ApiJson;
use crate::error::ApiPath;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::lock::API_VERSION;
use crate::state::DaemonState;

/// `GET /v1/health`
pub async fn get_health(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let rt = state.runtime.health().await;
    Ok(Json(json!({
        "status": rt.status,
        "api_version": API_VERSION,
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "idle_shutdown": true,
        "work_model_override": true,
        "work_permissions": true,
        "user_questions": true,
        "panel_requests": true,
        "work_intents": true,
        "work_boost_route": true,
        "work_command_history": true,
        "work_history": true,
        "chat_annotation_snapshots": true,
        "chat_typing_lease": true,
        "chat_interrupt_turn_id": true,
        "chat_cancel_work_ids": true,
        "chat_branch_notifications": true,
        "temporary_chat_in_memory": true,
        "chat_compact": true,
        "work_dynamic_workflow": true,
        "work_swarm": true,
        "artifact_library": true,
        "library_v2": true,
        "openui_v1": true,
        "pid": std::process::id(),
        "uptime_ms": state.uptime_ms(),
        "latest_event_seq": rt.latest_event_seq,
        "active_works": rt.active_works,
        "active_chats": rt.active_chats,
        "pending_approvals": rt.pending_approvals,
        "dream_running": rt.dream_running,
        "providers_configured": rt.providers_configured,
        "desktop_lease": rt.desktop_lease,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownRequest {
    expected_pid: u32,
    expected_started_at_ms: u64,
}

/// Acknowledge this instance only. Normal HTTP drain finishes delivering the
/// reply before the runtime and database close and discovery is withdrawn.
pub async fn shutdown(
    State(state): State<DaemonState>,
    ApiJson(request): ApiJson<ShutdownRequest>,
) -> ApiResult<Json<Value>> {
    if request.expected_pid != std::process::id()
        || request.expected_started_at_ms != state.started_at_ms
        || state.shutdown.is_cancelled()
    {
        return Err(ApiError::conflict("daemon_changed", "服务实例已变化，请重新连接。"));
    }
    state.runtime.prepare_idle_shutdown()?;
    state.shutdown.cancel();
    Ok(Json(json!({ "stopping": true, "pid": std::process::id() })))
}

/// `GET /v1/capabilities`
pub async fn get_capabilities(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let overview = state.runtime.capability_statuses();
    Ok(Json(serde_json::to_value(overview).map_err(|e| {
        ApiError::internal(format!("failed serializing capabilities: {e}"))
    })?))
}

/// `GET /v1/settings`
pub async fn get_settings(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let settings = state.runtime.list_settings().await?;
    Ok(Json(json!({ "settings": settings })))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum PutSettingsPayload {
    Wrapped { settings: BTreeMap<String, Value> },
    Flat(BTreeMap<String, Value>),
}

/// `PUT /v1/settings`
pub async fn put_settings(
    State(state): State<DaemonState>,
    ApiJson(payload): ApiJson<PutSettingsPayload>,
) -> ApiResult<Json<Value>> {
    let entries = match payload {
        PutSettingsPayload::Wrapped { settings } => settings,
        PutSettingsPayload::Flat(map) => map,
    };
    let updated = state.runtime.put_settings(entries).await?;
    Ok(Json(json!({ "settings": updated })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListProvidersQuery {
    #[serde(default)]
    pub kind: Option<ModelProviderKind>,
}

/// `GET /v1/models/providers`
pub async fn list_model_providers(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListProvidersQuery>,
) -> ApiResult<Json<Value>> {
    let providers = state.runtime.list_model_providers(query.kind).await?;
    Ok(Json(json!({ "providers": providers })))
}

/// `POST /v1/models/providers`
pub async fn upsert_model_provider(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<UpsertModelProvider>,
) -> ApiResult<Json<Value>> {
    let provider = state.runtime.upsert_model_provider(input).await?;
    Ok(Json(json!({ "provider": provider })))
}

/// `DELETE /v1/models/providers/{id}`
pub async fn delete_model_provider(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let deleted = state.runtime.delete_model_provider(&id).await?;
    if !deleted {
        return Err(ApiError::not_found("model_provider", id));
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

/// `PUT /v1/models/providers/{id}/models/{model_id}`
pub async fn upsert_model_profile(
    State(state): State<DaemonState>,
    ApiPath((provider_id, model_id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<UpsertModelProfile>,
) -> ApiResult<Json<Value>> {
    let profile = state
        .runtime
        .upsert_model_profile(&provider_id, &model_id, input)
        .await?;
    Ok(Json(json!({ "profile": profile })))
}

/// `DELETE /v1/models/providers/{id}/models/{model_id}`
pub async fn delete_model_profile(
    State(state): State<DaemonState>,
    ApiPath((provider_id, model_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let deleted = state
        .runtime
        .delete_model_profile(&provider_id, &model_id)
        .await?;
    if !deleted {
        return Err(ApiError::not_found(
            "model_profile",
            format!("{provider_id}:{model_id}"),
        ));
    }
    Ok(Json(json!({
        "deleted": true,
        "provider_id": provider_id,
        "model_id": model_id,
    })))
}

/// `POST /v1/models/providers/{id}/test`
pub async fn test_model_provider(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let result = state
        .until_shutdown(state.runtime.test_model_provider(&id))
        .await?;
    Ok(Json(serde_json::to_value(result).map_err(|e| {
        ApiError::internal(format!("failed serializing provider test result: {e}"))
    })?))
}

/// `GET /v1/models/bindings`
pub async fn list_model_bindings(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let bindings = state.runtime.list_model_bindings().await?;
    let resolved = state.runtime.resolved_model_bindings().await;
    Ok(Json(json!({ "bindings": bindings, "resolved": resolved })))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum PutBindingsPayload {
    Batch { bindings: Vec<UpsertModelBinding> },
    Single(UpsertModelBinding),
}

/// `PUT /v1/models/bindings`
pub async fn put_model_bindings(
    State(state): State<DaemonState>,
    ApiJson(payload): ApiJson<PutBindingsPayload>,
) -> ApiResult<Json<Value>> {
    let list = match payload {
        PutBindingsPayload::Batch { bindings } => bindings,
        PutBindingsPayload::Single(one) => vec![one],
    };
    let bindings = state.runtime.put_model_bindings(list).await?;
    let resolved = state.runtime.resolved_model_bindings().await;
    Ok(Json(json!({ "bindings": bindings, "resolved": resolved })))
}

/// `DELETE /v1/models/bindings/{role}`
pub async fn delete_model_binding(
    State(state): State<DaemonState>,
    ApiPath(role): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let deleted = state
        .runtime
        .storage()
        .settings()
        .delete_model_binding(&role)
        .await?;
    if !deleted {
        return Err(ApiError::not_found("model_binding", role));
    }
    state.runtime.model_pool().reload().await?;
    let resolved = state.runtime.resolved_model_bindings().await;
    Ok(Json(json!({ "deleted": true, "role": role, "resolved": resolved })))
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode, header};
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    #[tokio::test]
    async fn settings_route_roundtrips_and_validates_work_max_concurrent_agents()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = openo1_runtime::OpenO1Runtime::open_in_dir(home.path()).await?;
        let security = crate::security::SecurityConfig::new("test-token", 0, vec![]);
        let state = crate::DaemonState::new(runtime.clone(), security, 0, CancellationToken::new());
        let app = crate::build_router(state);

        let send = |method: Method, body: Option<Value>| {
            let mut builder = Request::builder()
                .method(method)
                .uri("/v1/settings")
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

        // Wrapped PUT sets valid value and updates live ConcurrencyGate.
        let put_ok = send(
            Method::PUT,
            Some(json!({ "settings": { "work_max_concurrent_agents": 12 } })),
        )
        .await?;
        assert_eq!(put_ok.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(put_ok.into_body(), 8192).await?)?;
        assert_eq!(body["settings"]["work_max_concurrent_agents"], json!(12));
        assert_eq!(runtime.work_manager().concurrency_gate().limit(), 12);

        // GET reflects persisted value.
        let get_ok = send(Method::GET, None).await?;
        assert_eq!(get_ok.status(), StatusCode::OK);
        let got: Value = serde_json::from_slice(&to_bytes(get_ok.into_body(), 8192).await?)?;
        assert_eq!(got["settings"]["work_max_concurrent_agents"], json!(12));

        // Invalid values rejected with 400 and leave gate intact.
        for bad in [json!(0), json!(257), json!("8"), json!(4.5)] {
            let res = send(
                Method::PUT,
                Some(json!({ "work_max_concurrent_agents": bad })),
            )
            .await?;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(runtime.work_manager().concurrency_gate().limit(), 12);

        // Flat PUT with null resets to CPU-derived default.
        let reset = send(
            Method::PUT,
            Some(json!({ "work_max_concurrent_agents": null })),
        )
        .await?;
        assert_eq!(reset.status(), StatusCode::OK);
        let cleared: Value = serde_json::from_slice(&to_bytes(reset.into_body(), 8192).await?)?;
        assert_eq!(cleared["settings"]["work_max_concurrent_agents"], Value::Null);
        assert_eq!(
            runtime.work_manager().concurrency_gate().limit(),
            openo1_heraclitus::dynamic_workflow::default_max_concurrent_agents()
        );

        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn model_profile_routes_handle_slash_ids_and_mask_secrets() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = openo1_runtime::OpenO1Runtime::open_in_dir(home.path()).await?;
        let security = crate::security::SecurityConfig::new("test-token", 0, vec![]);
        let state = crate::DaemonState::new(runtime.clone(), security, 0, CancellationToken::new());
        let app = crate::build_router(state);

        let provider = runtime
            .storage()
            .settings()
            .upsert_model_provider(serde_json::from_value(json!({
                "name": "openrouter",
                "dialect": "open_ai_compatible",
                "base_url": "https://openrouter.ai/api/v1",
                "models": ["deepseek/deepseek-v4"]
            }))?)
            .await?;
        let uri = format!(
            "/v1/models/providers/{}/models/deepseek%2Fdeepseek-v4",
            provider.id
        );
        let put_req = Request::builder()
            .method(Method::PUT)
            .uri(&uri)
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "override_api_key": "sk-super-secret-value-42",
                    "supports_vision": true,
                    "reasoning_replay_mode": "tool_history"
                })
                .to_string(),
            ))?;
        let put_res = app.clone().oneshot(put_req).await?;
        assert_eq!(put_res.status(), StatusCode::OK);
        let raw = String::from_utf8(to_bytes(put_res.into_body(), 16384).await?.to_vec())?;
        assert!(!raw.contains("sk-super-secret-value-42"), "secret must never be echoed");
        let parsed: Value = serde_json::from_str(&raw)?;
        assert_eq!(parsed["profile"]["model_id"], "deepseek/deepseek-v4");
        assert_eq!(parsed["profile"]["has_override_api_key"], true);
        assert_eq!(parsed["profile"]["reasoning_replay_mode"], "tool_history");

        let del_req = Request::builder()
            .method(Method::DELETE)
            .uri(&uri)
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())?;
        let del_res = app.clone().oneshot(del_req).await?;
        assert_eq!(del_res.status(), StatusCode::OK);
        assert!(
            runtime
                .storage()
                .settings()
                .get_model_profile(&provider.id, "deepseek/deepseek-v4")
                .await?
                .is_none()
        );
        runtime.shutdown().await?;
        Ok(())
    }
}
