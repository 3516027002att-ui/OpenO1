use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use openo1_storage::CreateProject;
use openo1_storage::CreateProjectMemory;
use openo1_storage::UpdateProject;
use openo1_storage::UpdateProjectMemory;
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
pub struct ListProjectsQuery {
    pub project_kind: Option<openo1_storage::ProjectKind>,
    #[serde(default)]
    pub include_archived: bool,
}

/// `GET /v1/projects`
pub async fn list_projects(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListProjectsQuery>,
) -> ApiResult<Json<Value>> {
    let mut projects = state.runtime.list_projects(query.include_archived).await?;
    if let Some(kind) = query.project_kind {
        projects.retain(|p| p.project_kind == kind);
    }
    Ok(Json(json!({ "projects": projects })))
}

/// `POST /v1/projects`
pub async fn create_project(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<CreateProject>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let project = state.runtime.create_project(input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "project": project }))))
}

/// `GET /v1/projects/{id}`
pub async fn get_project(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let project = state.runtime.get_project(&id).await?;
    Ok(Json(json!({ "project": project })))
}

/// `PATCH /v1/projects/{id}`
pub async fn update_project(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiPatch(patch): ApiPatch<UpdateProject>,
) -> ApiResult<Json<Value>> {
    let project = state.runtime.update_project(&id, patch).await?;
    Ok(Json(json!({ "project": project })))
}

/// `DELETE /v1/projects/{id}`
pub async fn delete_project(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let deleted = state.runtime.delete_project(&id).await?;
    if !deleted {
        return Err(ApiError::not_found("project", id));
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListProjectMemoriesQuery {
    #[serde(default)]
    pub include_inactive: bool,
}

/// `GET /v1/projects/{id}/memories`
pub async fn list_project_memories(
    State(state): State<DaemonState>,
    ApiPath(project_id): ApiPath<String>,
    ApiQuery(query): ApiQuery<ListProjectMemoriesQuery>,
) -> ApiResult<Json<Value>> {
    let memories = state
        .runtime
        .list_project_memories(&project_id, query.include_inactive)
        .await?;
    Ok(Json(json!({ "memories": memories })))
}

#[derive(Debug, Deserialize)]
pub struct CreateProjectMemoryBody {
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub source_work_id: Option<String>,
}

fn default_category() -> String {
    "architecture".to_string()
}

/// `POST /v1/projects/{id}/memories`
pub async fn create_project_memory(
    State(state): State<DaemonState>,
    ApiPath(project_id): ApiPath<String>,
    ApiJson(body): ApiJson<CreateProjectMemoryBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let memory = state
        .runtime
        .create_project_memory(CreateProjectMemory {
            project_id,
            category: body.category,
            title: body.title,
            content: body.content,
            user_locked: body.user_locked,
            source_work_id: body.source_work_id,
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "memory": memory }))))
}

/// `PATCH /v1/projects/{id}/memories/{memory_id}`
pub async fn update_project_memory(
    State(state): State<DaemonState>,
    ApiPath((project_id, memory_id)): ApiPath<(String, String)>,
    ApiJson(patch): ApiJson<UpdateProjectMemory>,
) -> ApiResult<Json<Value>> {
    ensure_project_memory_belongs_to_project(&state, &project_id, &memory_id).await?;
    let memory = state
        .runtime
        .update_project_memory(&memory_id, patch)
        .await?;
    Ok(Json(json!({ "memory": memory })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ExpectedVersionQuery {
    #[serde(default)]
    pub expected_version: Option<u64>,
}

/// `DELETE /v1/projects/{id}/memories/{memory_id}?expected_version=<u64>`
///
/// Also accepts optional JSON body `{ "expected_version": <u64> }` when query param is omitted.
pub async fn delete_project_memory(
    State(state): State<DaemonState>,
    ApiPath((project_id, memory_id)): ApiPath<(String, String)>,
    ApiQuery(query): ApiQuery<ExpectedVersionQuery>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    ensure_project_memory_belongs_to_project(&state, &project_id, &memory_id).await?;
    let expected_version = resolve_expected_version(query.expected_version, &body)?;
    state
        .runtime
        .delete_project_memory(&memory_id, expected_version)
        .await?;
    Ok(Json(json!({ "deleted": true, "id": memory_id })))
}

async fn ensure_project_memory_belongs_to_project(
    state: &DaemonState,
    project_id: &str,
    memory_id: &str,
) -> ApiResult<()> {
    let existing = state
        .runtime
        .list_project_memories(project_id, true)
        .await?;
    if !existing.iter().any(|m| m.id == memory_id) {
        return Err(ApiError::not_found("project_memory", memory_id));
    }
    Ok(())
}

pub fn resolve_expected_version(query_val: Option<u64>, body: &[u8]) -> ApiResult<u64> {
    if let Some(v) = query_val {
        return Ok(v);
    }
    if !body.is_empty() {
        #[derive(Deserialize)]
        struct BodyVer {
            expected_version: u64,
        }
        let parsed: BodyVer = serde_json::from_slice(body).map_err(|e| {
            ApiError::bad_request(
                "invalid_json",
                format!("expected `expected_version` query param or JSON body: {e}"),
            )
        })?;
        return Ok(parsed.expected_version);
    }
    Err(ApiError::bad_request(
        "invalid_argument",
        "DELETE requires `expected_version` query parameter or JSON body `{ \"expected_version\": <u64> }`",
    ))
}

async fn ensure_chat_project(state: &DaemonState, id: &str) -> ApiResult<()> {
    if state.runtime.get_project(id).await?.project_kind != openo1_storage::ProjectKind::Chat {
        return Err(ApiError::not_found("chat_project", id.to_owned()));
    }
    Ok(())
}

pub async fn list_chat_project_memories(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    ensure_chat_project(&state, &id).await?;
    let memories = state.runtime.storage().memory().chat_project_memories(&id)
        .await.map_err(openo1_runtime::RuntimeError::from)?;
    Ok(Json(json!({ "memories": memories })))
}

pub async fn delete_chat_project_memory(
    State(state): State<DaemonState>,
    ApiPath((id, memory_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    ensure_chat_project(&state, &id).await?;
    let removed = state.runtime.storage().memory().delete_chat_project_memory(&id, &memory_id)
        .await.map_err(openo1_runtime::RuntimeError::from)?;
    if !removed {
        return Err(ApiError::not_found("chat_project_memory", memory_id));
    }
    Ok(Json(json!({ "deleted": true, "id": memory_id })))
}
