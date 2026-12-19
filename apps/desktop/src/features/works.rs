//! T0 Works, diff and CAS rollback (API §9.1–9.2).

use crate::api::Client;
use crate::api::dto::{
    ResumeWorkRequest, RollbackWorkRequest, StartWorkRequest, WorkDetailResponse, WorkDiffSummary,
    WorkInjectResponse, WorkInjection, WorkResponse, WorkRollbackOutcome, WorkerControlAction,
    WorkerControlResponse, WorksResponse,
};
use crate::api::error::ApiError;

pub fn list(
    client: &Client,
    project_id: Option<&str>,
    parent_chat_id: Option<&str>,
) -> Result<WorksResponse, ApiError> {
    let mut query: Vec<(&str, String)> = Vec::new();
    if let Some(p) = project_id {
        query.push(("project_id", p.to_string()));
    }
    if let Some(c) = parent_chat_id {
        query.push(("parent_chat_id", c.to_string()));
    }
    client.get("/v1/works", &query)
}

pub fn get(client: &Client, work_id: &str) -> Result<WorkDetailResponse, ApiError> {
    client.get(&format!("/v1/works/{work_id}"), &[])
}

pub fn start(
    client: &Client,
    req: &StartWorkRequest,
    idem: &str,
) -> Result<WorkResponse, ApiError> {
    client.post_json("/v1/works", &[], req, Some(idem))
}

pub fn cancel(client: &Client, work_id: &str, idem: &str) -> Result<WorkResponse, ApiError> {
    client.post_empty(&format!("/v1/works/{work_id}/cancel"), &[], Some(idem))
}

pub fn resume(
    client: &Client,
    work_id: &str,
    req: &ResumeWorkRequest,
    idem: &str,
) -> Result<WorkResponse, ApiError> {
    client.post_json(&format!("/v1/works/{work_id}/resume"), &[], req, Some(idem))
}

/// Mid-flight steering and/or additional uploaded files.
pub fn inject(
    client: &Client,
    work_id: &str,
    req: &WorkInjection,
    idem: &str,
) -> Result<WorkInjectResponse, ApiError> {
    client.post_json(&format!("/v1/works/{work_id}/inject"), &[], req, Some(idem))
}

pub fn control_worker(
    client: &Client,
    work_id: &str,
    worker_id: &str,
    action: &WorkerControlAction,
) -> Result<WorkerControlResponse, ApiError> {
    client.post_json(
        &format!("/v1/works/{work_id}/workers/{worker_id}/control"),
        &[],
        action,
        None,
    )
}

pub fn diff(client: &Client, work_id: &str) -> Result<WorkDiffSummary, ApiError> {
    client.get(&format!("/v1/works/{work_id}/diff"), &[])
}

/// CAS-guarded rollback. A `409 work_rollback_conflict` must be surfaced, never retried.
pub fn rollback(
    client: &Client,
    work_id: &str,
    req: &RollbackWorkRequest,
    idem: &str,
) -> Result<WorkRollbackOutcome, ApiError> {
    client.post_json(
        &format!("/v1/works/{work_id}/rollback"),
        &[],
        req,
        Some(idem),
    )
}
