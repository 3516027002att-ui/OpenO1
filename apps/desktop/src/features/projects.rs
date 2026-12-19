//! L1 projects.

use crate::api::Client;
use crate::api::dto::{CreateProject, ProjectResponse, ProjectsResponse};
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
