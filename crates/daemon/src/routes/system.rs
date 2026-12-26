use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use openo1_storage::ModelProviderKind;
use openo1_storage::UpsertModelBinding;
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
        "chat_branch_notifications": true,
        "temporary_chat_in_memory": true,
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
    Ok(Json(json!({ "bindings": bindings })))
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
    Ok(Json(json!({ "bindings": bindings })))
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
    Ok(Json(json!({ "deleted": true, "role": role })))
}
