use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use openo1_heraclitus::WorkInjection;
use openo1_protocol::ReviewDecision;
use openo1_protocol::SwarmBoard;
use openo1_protocol::WorkCommandPage;
use openo1_protocol::WorkHistoryPage;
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
    pub after_id: Option<String>,
    #[serde(default)]
    pub compact: bool,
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
    let limit = query.limit.max(1);
    let mut works = state
        .runtime
        .storage()
        .works()
        .list_works_page(
            query.project_id.as_deref(),
            query.parent_chat_id.as_deref(),
            query.status,
            query.after_id.as_deref(),
            limit.saturating_add(1),
            query.compact,
        )
        .await
        .map_err(openo1_runtime::RuntimeError::from)?;
    let next = if works.len() > limit {
        works.pop();
        works.last().map(|work| &work.id)
    } else {
        None
    };
    Ok(Json(json!({ "works": works, "next_after_id": next, "compact": query.compact })))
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
    let context_stats = state.runtime.work_manager().get_work_context_stats(&id).await;
    let mut response = json!({
        "work": work,
        "pending_approvals": pending_approvals,
        "context_stats": context_stats,
    });
    if state.runtime.work_manager().is_independent_workflow(&work).await {
        response["independent_workflow"] = Value::Bool(true);
    }
    Ok(Json(response))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkPermissionChange {
    permission_tier: openo1_protocol::PermissionTier,
    expected_permission_revision: u64,
    parent_chat_id: Option<String>,
    branch_id: Option<String>,
}

pub async fn set_work_permission(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<WorkPermissionChange>,
) -> ApiResult<Json<Value>> {
    let parent = match (req.parent_chat_id, req.branch_id) {
        (None, None) => None,
        (Some(chat_id), Some(branch_id)) if !chat_id.trim().is_empty() && !branch_id.trim().is_empty() =>
            Some(openo1_storage::repo::works::workspace::PermissionParent {
                chat_id, branch_id, user_node_id: None,
            }),
        _ => return Err(ApiError::bad_request("invalid_argument", "请同时指定会话和分支。")),
    };
    let work = state.runtime.work_manager().set_work_permission(
        &id, req.permission_tier, req.expected_permission_revision, parent,
    ).await?;
    Ok(Json(json!({ "work": work })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkPin {
    pinned: bool,
}

/// `PATCH /v1/works/{id}` changes sidebar placement only.
pub async fn pin_work(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(WorkPin { pinned }): ApiJson<WorkPin>,
) -> ApiResult<Json<Value>> {
    state.runtime.storage().works().set_work_pinned(&id, pinned).await?;
    Ok(Json(json!({ "id": id, "pinned": pinned })))
}

#[derive(Debug, Deserialize)]
pub struct WorkEventsQuery {
    pub before: Option<u64>,
    pub limit: Option<usize>,
}

/// `GET /v1/works/{id}/commands` uses a durable cursor independent of SSE.
pub async fn get_work_commands(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<WorkEventsQuery>,
) -> ApiResult<Json<WorkCommandPage>> {
    let page = state
        .runtime
        .storage()
        .works()
        .work_commands(&id, query.before, query.limit.unwrap_or(64))
        .await?;
    Ok(Json(page))
}

/// `GET /v1/works/{id}/history` uses the durable Work log, never the SSE ring.
pub async fn get_work_history(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<WorkEventsQuery>,
) -> ApiResult<Json<WorkHistoryPage>> {
    let page = state
        .runtime
        .storage()
        .works()
        .work_history(&id, query.before, query.limit.unwrap_or(64))
        .await?;
    Ok(Json(page))
}

pub async fn get_work_swarm(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<WorkEventsQuery>,
) -> ApiResult<Json<SwarmBoard>> {
    let board = state
        .runtime
        .storage()
        .works()
        .swarm_page(&id, query.before, query.limit.unwrap_or(64))
        .await?;
    Ok(Json(board))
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

pub async fn list_questions(State(state): State<DaemonState>) -> Json<Value> {
    Json(json!({"questions":state.runtime.work_manager().questions.list()}))
}

pub async fn answer_question(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(answer): ApiJson<openo1_runtime::interactions::Answer>,
) -> ApiResult<Json<Value>> {
    state.runtime.work_manager().questions.answer(&id, answer)?;
    Ok(Json(json!({"ok":true})))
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
    async fn swarm_work_routes_guard_creation_and_page_only_the_public_board() -> anyhow::Result<()>
    {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, header};
        use openo1_protocol::{SwarmPost, SwarmPostKind, SwarmState};
        use tower::ServiceExt;

        let home = tempfile::tempdir()?;
        let state = DaemonState::new(
            OpenO1Runtime::open_in_dir(home.path()).await?,
            crate::SecurityConfig::new("test", 0, vec![]),
            0,
            CancellationToken::new(),
        );
        for invalid in [
            json!({"execution_tier":"swarm", "prompt":"/plan inspect"}),
            json!({"execution_tier":"swarm", "prompt":"inspect", "boost_route":"implementer"}),
            json!({"execution_tier":"swarm", "prompt":"inspect", "workflow_json":{}}),
        ] {
            let req = serde_json::from_value(invalid)?;
            let err = create_work(State(state.clone()), ApiJson(req))
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert!(err.message.contains("Swarm"));
        }
        let repo = state.runtime.storage().works();
        assert!(repo.list_works(None, None, None, 1).await?.is_empty());
        for tier in ["swarm", "standard"] {
            repo.create_work(serde_json::from_value(json!({
                "id":tier, "execution_tier":tier, "prompt":"private work prompt",
            }))?)
            .await?;
        }
        let app = crate::build_router(state.clone());
        let get = |path: &str| {
            let req = Request::get(path)
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, "Bearer test")
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(req)
        };
        let health = get("/v1/health").await?;
        assert_eq!(health.status(), StatusCode::OK);
        let health: Value =
            serde_json::from_slice(&to_bytes(health.into_body(), 128 * 1024).await?)?;
        for feature in [
            "work_swarm",
            "work_history",
            "work_dynamic_workflow",
            "work_boost_route",
        ] {
            assert_eq!(health[feature], true, "{feature}");
        }
        assert_eq!(
            get("/v1/works/missing/swarm").await?.status(),
            StatusCode::NOT_FOUND
        );
        for path in ["/v1/works/standard/swarm", "/v1/works/swarm/swarm?limit=0"] {
            assert_eq!(get(path).await?.status(), StatusCode::BAD_REQUEST);
        }
        let board = |path: &str| {
            let response = get(path);
            async move {
                let response = response.await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
                assert!(
                    !std::str::from_utf8(&bytes)
                        .unwrap()
                        .contains("private work prompt")
                );
                serde_json::from_slice::<SwarmBoard>(&bytes).unwrap()
            }
        };
        let mut snapshot = SwarmState::empty("swarm".into());
        assert_eq!(board("/v1/works/swarm/swarm").await.state, snapshot);
        snapshot.revision = 1;
        snapshot.head_seq = 66;
        let posts = (1..=66)
            .map(|seq| SwarmPost {
                seq,
                ts_ms: seq,
                sender: "coordinator".into(),
                recipients: vec![],
                kind: SwarmPostKind::Message,
                body: format!("post {seq}"),
                reply_to: None,
            })
            .collect::<Vec<_>>();
        repo.publish_swarm(&snapshot, &posts).await?;
        let page = board("/v1/works/swarm/swarm").await;
        assert_eq!(page.state, snapshot);
        assert_eq!(page.posts, posts[2..]);
        assert_eq!(page.next_before, Some(3));
        let older = board("/v1/works/swarm/swarm?before=3&limit=1").await;
        assert_eq!(older.posts, posts[1..2]);
        assert_eq!(older.next_before, Some(2));
        state.runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn locked_tier_rejects_new_work_and_rechecks_legacy_workflow_on_resume() -> anyhow::Result<()> {
        use openo1_heraclitus::{
            CheckpointStore, ImmutableGoal, OrchestrationProfile, RoleDefinition, SharedState,
            TaskKind, VerificationMode, WorkerArchetype,
        };
        use openo1_protocol::{OrchestrationProfileKind, SandboxPolicy};

        let home = tempfile::tempdir()?;
        let state = DaemonState::new(
            OpenO1Runtime::open_in_dir(home.path()).await?,
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        let locked = |err: ApiError| {
            assert_eq!(err.status, StatusCode::LOCKED);
            assert_eq!(err.code, "work_tier_locked");
            assert_eq!(err.details, Some(json!({"execution_tier":"pro"})));
        };
        for tier in ["pro", "deep_research", "deep-research"] {
            for prompt in ["inspect", "/plan inspect"] {
                let req = serde_json::from_value(json!({
                    "execution_tier":tier, "prompt":prompt, "workflow_json":{},
                    "dispatch_spec":{"artifact_ids":["missing"]}
                }))?;
                locked(create_work(State(state.clone()), ApiJson(req)).await.unwrap_err());
            }
        }
        let repo = state.runtime.storage().works();
        assert!(repo.list_works(None, None, None, 1).await?.is_empty());
        let work = repo.create_work(serde_json::from_value(json!({
            "prompt":"inspect", "execution_tier":"pro"
        }))?).await?;
        let before = repo.update_work_state(&work.id, UpdateWorkState {
            status: Some(WorkStatus::Paused),
            phase: Some("workspace_review_required".into()),
            ..Default::default()
        }).await?;
        let id = || ApiPath(work.id.clone());
        let dir = state.runtime.work_manager().work_runtime_dir(&work.id);
        let detail = || get_work(State(state.clone()), id());
        let resume = || resume_work(State(state.clone()), id(), Bytes::new());
        assert!(detail().await.unwrap().0.get("independent_workflow").is_none());
        locked(resume().await.unwrap_err());
        assert!(!dir.join("checkpoints").exists());
        let store = CheckpointStore::new(dir.join("checkpoints"))?;
        let mut saved = SharedState::new(
            &work.id,
            ImmutableGoal::new("goal", "inspect", TaskKind::Investigation,
                VerificationMode::CitationAndEvidence, vec![]),
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro),
            Default::default(), "baseline",
        );
        saved.checkpoint_seq = 1;
        store.save(&work.id, 1, &saved)?;
        locked(resume().await.unwrap_err());
        let mut payload = serde_json::to_value(&saved)?;
        payload["workflow_checkpoint"] = json!({
            "bundle": {
                "entry":{"id":"inspect","version":1},
                "roles":[RoleDefinition::new("Observer", WorkerArchetype::Investigator)],
                "workflows":[{"id":"inspect","version":1,
                    "stages":[{"id":"read","role":"Observer"}], "outputs":["read"]}]
            },
            "sandbox":SandboxPolicy::ReadOnly
        });
        store.save(&work.id, 1, &payload)?;
        assert_eq!(detail().await.unwrap().0["independent_workflow"], true);
        assert_eq!(resume().await.unwrap_err().code, "work_workspace_review_required");
        // Replacing the formerly verified workflow with a plain Pro checkpoint
        // cannot grant the old hint any authority over a future resume.
        store.save(&work.id, 1, &saved)?;
        locked(resume().await.unwrap_err());
        assert_eq!(state.runtime.get_work(&work.id).await?, before);
        assert_eq!(state.runtime.work_manager().active_work_count(), 0);
        state.runtime.shutdown().await?;
        Ok(())
    }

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
