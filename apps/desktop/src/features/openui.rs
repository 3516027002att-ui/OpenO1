//! OpenUI Lang document, state CAS, read-only query RPC, and Edit Mode endpoints.

use crate::api::Client;
use crate::api::dto::{
    OpenUiDocument, OpenUiDocumentResponse, OpenUiDocumentsResponse, OpenUiPatchSourceRequest,
    OpenUiPatchStateRequest, OpenUiQueryRequest, OpenUiQueryResponse, OpenUiSubmitEventRequest,
    OpenUiSubmitEventResponse,
};
use crate::api::error::ApiError;

pub fn get_document(
    client: &Client,
    doc_id: &str,
    chat_id: Option<&str>,
) -> Result<OpenUiDocument, ApiError> {
    let mut query = Vec::new();
    if let Some(cid) = chat_id {
        query.push(("chat_id", cid.to_owned()));
    }
    let resp: OpenUiDocumentResponse =
        client.get(&format!("/v1/openui/documents/{doc_id}"), &query)?;
    Ok(resp.document)
}

pub fn list_chat_documents(
    client: &Client,
    chat_id: &str,
    branch_id: Option<&str>,
) -> Result<Vec<OpenUiDocument>, ApiError> {
    let mut query = vec![("chat_id", chat_id.to_owned())];
    if let Some(br) = branch_id {
        query.push(("branch_id", br.to_owned()));
    }
    let resp: OpenUiDocumentsResponse = client.get("/v1/openui/documents", &query)?;
    Ok(resp.documents)
}

pub fn list_work_documents(
    client: &Client,
    work_id: &str,
) -> Result<Vec<OpenUiDocument>, ApiError> {
    let query = [("work_id", work_id.to_owned())];
    let resp: OpenUiDocumentsResponse = client.get("/v1/openui/documents", &query)?;
    Ok(resp.documents)
}

pub fn patch_state(
    client: &Client,
    doc_id: &str,
    body: &OpenUiPatchStateRequest,
) -> Result<OpenUiDocument, ApiError> {
    let resp: OpenUiDocumentResponse = client.patch_json(
        &format!("/v1/openui/documents/{doc_id}/state"),
        &[],
        body,
    )?;
    Ok(resp.document)
}

pub fn patch_source(
    client: &Client,
    doc_id: &str,
    body: &OpenUiPatchSourceRequest,
    idem_key: &str,
) -> Result<OpenUiDocument, ApiError> {
    let resp: OpenUiDocumentResponse = client.post_json(
        &format!("/v1/openui/documents/{doc_id}/patch"),
        &[],
        body,
        Some(idem_key),
    )?;
    Ok(resp.document)
}

pub fn submit_event(
    client: &Client,
    doc_id: &str,
    body: &OpenUiSubmitEventRequest,
    idem_key: &str,
) -> Result<OpenUiSubmitEventResponse, ApiError> {
    client.post_json(
        &format!("/v1/openui/documents/{doc_id}/events"),
        &[],
        body,
        Some(idem_key),
    )
}

pub fn execute_query(
    client: &Client,
    body: &OpenUiQueryRequest,
) -> Result<OpenUiQueryResponse, ApiError> {
    client.post_json("/v1/openui/query", &[], body, None)
}
