//! L1 projects and work-isolated project memories.

use crate::api::Client;
use crate::api::dto::{
    CreateProject, CreateProjectMemory, ProjectDeleteResponse, ProjectMemoriesResponse,
    ProjectMemoryDeleteResponse, ProjectMemoryResponse, ProjectResponse, ProjectsResponse,
    UpdateProject, UpdateProjectMemory,
};
use crate::api::error::ApiError;

pub fn list(client: &Client, include_archived: bool) -> Result<ProjectsResponse, ApiError> {
    let query = [(
        "include_archived",
        if include_archived { "true" } else { "false" }.to_string(),
    )];
    client.get("/v1/projects", &query)
}

pub fn create(
    client: &Client,
    req: &CreateProject,
    idem: &str,
) -> Result<ProjectResponse, ApiError> {
    client.post_json("/v1/projects", &[], req, Some(idem))
}

pub fn update(
    client: &Client,
    project_id: &str,
    req: &UpdateProject,
) -> Result<ProjectResponse, ApiError> {
    client.merge_patch_json(&format!("/v1/projects/{project_id}"), &[], req)
}

pub fn delete(client: &Client, project_id: &str) -> Result<ProjectDeleteResponse, ApiError> {
    client.delete(&format!("/v1/projects/{project_id}"), &[])
}

pub fn memories(
    client: &Client,
    project_id: &str,
    include_inactive: bool,
) -> Result<ProjectMemoriesResponse, ApiError> {
    let query = [(
        "include_inactive",
        if include_inactive { "true" } else { "false" }.to_string(),
    )];
    client.get(&format!("/v1/projects/{project_id}/memories"), &query)
}

pub fn create_memory(
    client: &Client,
    project_id: &str,
    req: &CreateProjectMemory,
) -> Result<ProjectMemoryResponse, ApiError> {
    client.post_json(&format!("/v1/projects/{project_id}/memories"), &[], req, None)
}

pub fn update_memory(
    client: &Client,
    project_id: &str,
    memory_id: &str,
    req: &UpdateProjectMemory,
) -> Result<ProjectMemoryResponse, ApiError> {
    client.patch_json(
        &format!("/v1/projects/{project_id}/memories/{memory_id}"),
        &[],
        req,
    )
}

pub fn delete_memory(
    client: &Client,
    project_id: &str,
    memory_id: &str,
    expected_version: u64,
) -> Result<ProjectMemoryDeleteResponse, ApiError> {
    client.delete(
        &format!("/v1/projects/{project_id}/memories/{memory_id}"),
        &[("expected_version", expected_version.to_string())],
    )
}

pub fn chat_memories(client: &Client, project: &str) -> Result<crate::api::dto::ChatProjectMemoriesResponse, ApiError> {
    client.get(&format!("/v1/projects/{project}/chat-memories"), &[])
}

pub fn forget_chat_memory(client: &Client, project: &str, memory: &str) -> Result<serde_json::Value, ApiError> {
    client.delete(&format!("/v1/projects/{project}/chat-memories/{memory}"), &[])
}
