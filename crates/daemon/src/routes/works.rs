use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use openo1_heraclitus::WorkInjection;
use openo1_protocol::ReviewDecision;
use openo1_protocol::WorkerControlAction;
use openo1_runtime::ResumeWorkRequest;
use openo1_runtime::RollbackWorkRequest;
use openo1_runtime::StartWorkRequest;
use openo1_storage::WorkStatus;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::error::ApiError;
use crate::error::ApiJson;
use crate::error::ApiPath;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::state::DaemonState;

#[derive(Debug, Default, Deserialize)]
pub struct ListWorksQuery {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub parent_chat_id: Option<String>,
    #[serde(default)]
    pub status: Option<WorkStatus>,
    #[serde(default = "default_works_limit")]
    pub limit: usize,
}

fn default_works_limit() -> usize {
    100
}

/// `GET /v1/works`
pub async fn list_works(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListWorksQuery>,
) -> ApiResult<Json<Value>> {
    let works = state
        .runtime
        .list_works(
            query.project_id.as_deref(),
            query.parent_chat_id.as_deref(),
            query.status,
            query.limit,
        )
        .await?;
    Ok(Json(json!({ "works": works })))
}

/// `POST /v1/works`
pub async fn create_work(
    State(state): State<DaemonState>,
    ApiJson(req): ApiJson<StartWorkRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let work = state.runtime.create_work(req).await?;
    Ok((StatusCode::CREATED, Json(json!({ "work": work }))))
}

/// `GET /v1/works/{id}`
pub async fn get_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let work = state.runtime.get_work(&id).await?;
    let pending_approvals = state
        .runtime
        .list_pending_approvals(Some(&id), None)
        .await
        .unwrap_or_default();
    Ok(Json(json!({
        "work": work,
        "pending_approvals": pending_approvals,
    })))
}

/// `POST /v1/works/{id}/cancel`
pub async fn cancel_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let work = state.runtime.cancel_work(&id).await?;
    Ok(Json(json!({ "work": work })))
}

/// `POST /v1/works/{id}/resume`
pub async fn resume_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: ResumeWorkRequest = if body.is_empty() {
        ResumeWorkRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?
    };
    let work = state.runtime.resume_work(&id, req).await?;
    Ok(Json(json!({ "work": work })))
}

/// `POST /v1/works/{id}/inject`
pub async fn inject_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(injection): ApiJson<WorkInjection>,
) -> ApiResult<Json<Value>> {
    state.runtime.inject_work(&id, injection).await?;
    Ok(Json(json!({ "work_id": id, "accepted": true })))
}

/// `POST /v1/works/{id}/workers/{worker_id}/control`
pub async fn control_worker(
    State(state): State<DaemonState>,
    ApiPath((work_id, worker_id)): ApiPath<(String, String)>,
    ApiJson(action): ApiJson<WorkerControlAction>,
) -> ApiResult<Json<Value>> {
    state
        .runtime
        .control_worker(&work_id, worker_id.clone(), action)
        .await?;
    Ok(Json(json!({
        "work_id": work_id,
        "worker_id": worker_id,
        "applied": true,
    })))
}

/// `GET /v1/works/{id}/diff`
pub async fn get_work_diff(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let diff = state.runtime.get_work_diff(&id).await?;
    Ok(Json(serde_json::to_value(diff).map_err(|e| {
        ApiError::internal(format!("failed serializing work diff: {e}"))
    })?))
}

/// `POST /v1/works/{id}/rollback`
pub async fn rollback_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: RollbackWorkRequest = if body.is_empty() {
        RollbackWorkRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?
    };
    let outcome = state.runtime.rollback_work(&id, req).await?;
    Ok(Json(serde_json::to_value(outcome).map_err(|e| {
        ApiError::internal(format!("failed serializing rollback outcome: {e}"))
    })?))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListApprovalsQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub work_id: Option<String>,
    #[serde(default)]
    pub chat_id: Option<String>,
}

/// `GET /v1/approvals?status=pending&work_id=&chat_id=`
pub async fn list_approvals(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListApprovalsQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(ref st) = query.status
        && !st.eq_ignore_ascii_case("pending")
    {
        return Err(ApiError::bad_request(
            "invalid_argument",
            format!(
                "unsupported approvals status filter '{st}'; only 'pending' is currently supported"
            ),
        ));
    }
    let approvals = state
        .runtime
        .list_pending_approvals(query.work_id.as_deref(), query.chat_id.as_deref())
        .await?;
    Ok(Json(json!({ "approvals": approvals })))
}

#[derive(Debug, Deserialize)]
pub struct ResolveApprovalBody {
    pub decision: ReviewDecision,
    #[serde(default)]
    pub resolved_by: Option<String>,
}

/// `POST /v1/approvals/{approval_id}/resolve`
pub async fn resolve_approval(
    State(state): State<DaemonState>,
    ApiPath(approval_id): ApiPath<String>,
    ApiJson(body): ApiJson<ResolveApprovalBody>,
) -> ApiResult<Json<Value>> {
    let resolution = state
        .runtime
        .resolve_approval(&approval_id, body.decision, body.resolved_by)
        .await?;
    Ok(Json(serde_json::to_value(resolution).map_err(|e| {
        ApiError::internal(format!("failed serializing approval resolution: {e}"))
    })?))
}

/// `GET /v1/desktop/lease`
pub async fn get_desktop_lease(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let lease = state.runtime.desktop_lease_state();
    Ok(Json(json!({ "lease": lease })))
}

#[derive(Debug, Default, Deserialize)]
pub struct EmergencyStopBody {
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /v1/desktop/emergency-stop`
pub async fn post_desktop_emergency_stop(
    State(state): State<DaemonState>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let reason = if body.is_empty() {
        "Emergency stop triggered via /v1/desktop/emergency-stop".to_string()
    } else {
        let parsed: EmergencyStopBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?;
        parsed
            .reason
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                "Emergency stop triggered via /v1/desktop/emergency-stop".to_string()
            })
    };
    let lease = state.runtime.emergency_stop(reason).await;
    Ok(Json(json!({ "lease": lease })))
}

#[derive(Debug, Deserialize)]
pub struct ResetEmergencyStopBody {
    pub expected_stop_id: String,
}

/// `POST /v1/desktop/emergency-stop/reset`
pub async fn post_desktop_emergency_stop_reset(
    State(state): State<DaemonState>,
    ApiJson(body): ApiJson<ResetEmergencyStopBody>,
) -> ApiResult<Json<Value>> {
    if body.expected_stop_id.trim().is_empty() {
        return Err(ApiError::bad_request("invalid_argument", "expected_stop_id is required"));
    }
    let lease = state.runtime.reset_emergency_stop(&body.expected_stop_id).ok_or_else(|| {
        ApiError::conflict("emergency_stop_changed", "The desktop stop has changed. Review the current lease before resetting.")
    })?;
    Ok(Json(json!({ "lease": lease })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_runtime::OpenO1Runtime;
    use openo1_storage::UpdateWorkState;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn review_errors_survive_empty_and_legacy_http_requests() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let repo = runtime.storage().works();
        let work = repo
            .create_work(serde_json::from_value(json!({"prompt": "review"}))?)
            .await?;
        repo.update_work_state(
            &work.id,
            UpdateWorkState {
                status: Some(WorkStatus::Paused),
                phase: Some("workspace_review_required".into()),
                ..Default::default()
            },
        )
        .await?;
        let state = DaemonState::new(
            runtime,
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        let id = || ApiPath(work.id.clone());
        for body in [
            Bytes::new(),
            Bytes::from_static(br#"{"allow_workspace_drift":true,"inject_guidance":"go"}"#),
        ] {
            for err in [
                resume_work(State(state.clone()), id(), body.clone())
                    .await
                    .unwrap_err(),
                rollback_work(State(state.clone()), id(), body)
                    .await
                    .unwrap_err(),
            ] {
                assert_eq!(err.status, StatusCode::CONFLICT);
                assert_eq!(err.code, "work_workspace_review_required");
                assert_eq!(err.details, Some(json!({"work_id": work.id})));
            }
        }
        let malformed = Bytes::from_static(br#"{"reviewed_checkpoint":{"seq":7}}"#);
        let err = resume_work(State(state.clone()), id(), malformed)
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.code, "invalid_json");
        let Json(diff) = get_work_diff(State(state.clone()), id()).await.unwrap();
        assert_eq!(diff["workspace_review_required"], true);
        assert!(diff.get("checkpoint_sha256").is_none());
        state.runtime.shutdown().await?;
        Ok(())
    }
}
