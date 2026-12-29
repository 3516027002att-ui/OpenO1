//! Binary artifacts (API §5).
//!
//! Raw binary upload, streamed from disk for files and from memory for a
//! screen capture. Query parameters win over the `X-Artifact-*` headers in the
//! daemon, so kind and original name are sent as query.

use std::path::Path;

use crate::api::Client;
use crate::api::dto::{
    ArtifactCategory, ArtifactLibraryPage, ArtifactMetaResponse, ArtifactUploadResponse,
    ComposerDraft, ComposerDraftsResponse, DeleteLibraryEntryResponse, ExternalRefLocateResponse,
    ExternalRefResponse, GcReport, InterruptedTurnResponse, LibraryEntryPage,
    LibraryEntryResponse, LibraryStorageUsage, RegisterExternalRefRequest,
    RegisterExternalRefResponse, SendMessageResponse, StoragePolicy, StoragePolicyBody,
    UpdateArtifactRequest, UpdateLibraryEntryRequest,
};
use crate::api::error::ApiError;

/// The daemon allows 64 MiB artifacts. Chat thumbnails use a smaller transfer
/// cap so a single preview cannot buffer the full upload budget in the UI.
pub const MAX_PREVIEW_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LibraryQuery {
    pub q: String,
    pub category: ArtifactCategory,
    pub only_archived: bool,
    pub limit: usize,
    pub before_ts_ms: Option<u64>,
    pub before_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UploadSource {
    pub project_id: Option<String>,
    pub source_chat_id: Option<String>,
    pub source_work_id: Option<String>,
    pub source_path: Option<String>,
}

/// Stream a file from disk without buffering it in memory.
pub fn upload_file(
    client: &Client,
    path: &Path,
    name: &str,
    mime: &str,
    source: &UploadSource,
) -> Result<ArtifactUploadResponse, ApiError> {
    let mut query = vec![
        ("kind", kind_for_mime(mime).to_string()),
        ("original_name", name.to_string()),
        ("library", "true".to_string()),
        ("encoding", "raw".to_string()),
    ];
    push_upload_source(&mut query, source);
    client.upload_file("/v1/artifacts", &query, mime, path, MAX_UPLOAD_BYTES)
}

/// Upload in-memory bytes (screen capture PNG or dirty editor buffer).
pub fn upload_bytes(
    client: &Client,
    bytes: &[u8],
    name: &str,
    mime: &str,
) -> Result<ArtifactUploadResponse, ApiError> {
    upload_bytes_with_source(client, bytes, name, mime, &UploadSource::default())
}

pub fn upload_bytes_with_source(
    client: &Client,
    bytes: &[u8],
    name: &str,
    mime: &str,
    source: &UploadSource,
) -> Result<ArtifactUploadResponse, ApiError> {
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(ApiError::Invalid("单个文件超过 64 MiB 上限".into()));
    }
    let mut query = vec![
        ("kind", kind_for_mime(mime).to_string()),
        ("original_name", name.to_string()),
        ("library", "true".to_string()),
        ("encoding", "raw".to_string()),
    ];
    push_upload_source(&mut query, source);
    client.upload_bytes("/v1/artifacts", &query, mime, bytes)
}

fn push_upload_source(query: &mut Vec<(&str, String)>, source: &UploadSource) {
    if let Some(v) = source.project_id.as_deref().filter(|s| !s.trim().is_empty()) {
        query.push(("project_id", v.to_owned()));
    }
    if let Some(v) = source.source_chat_id.as_deref().filter(|s| !s.trim().is_empty()) {
        query.push(("source_chat_id", v.to_owned()));
    }
    if let Some(v) = source.source_work_id.as_deref().filter(|s| !s.trim().is_empty()) {
        query.push(("source_work_id", v.to_owned()));
    }
    if let Some(v) = source.source_path.as_deref().filter(|s| !s.trim().is_empty()) {
        query.push(("source_path", v.to_owned()));
    }
}

pub fn list(client: &Client, params: &LibraryQuery) -> Result<ArtifactLibraryPage, ApiError> {
    let mut query: Vec<(&str, String)> = Vec::with_capacity(6);
    if !params.q.trim().is_empty() {
        query.push(("q", params.q.trim().to_string()));
    }
    if params.category != ArtifactCategory::All {
        query.push(("category", params.category.as_str().to_string()));
    }
    if params.only_archived {
        query.push(("only_archived", "true".to_string()));
    }
    if params.limit > 0 {
        query.push(("limit", params.limit.to_string()));
    }
    if let (Some(ts), Some(id)) = (params.before_ts_ms, params.before_id.as_deref())
        && !id.is_empty()
    {
        query.push(("before_ts_ms", ts.to_string()));
        query.push(("before_id", id.to_string()));
    }
    client.get("/v1/artifacts", &query)
}

pub fn update(
    client: &Client,
    artifact_id: &str,
    req: &UpdateArtifactRequest,
) -> Result<ArtifactMetaResponse, ApiError> {
    client.patch_json(&format!("/v1/artifacts/{artifact_id}"), &[], req)
}

pub fn list_entries(client: &Client, params: &LibraryQuery) -> Result<LibraryEntryPage, ApiError> {
    let mut query: Vec<(&str, String)> = Vec::with_capacity(6);
    if !params.q.trim().is_empty() {
        query.push(("q", params.q.trim().to_string()));
    }
    if params.category != ArtifactCategory::All {
        query.push(("category", params.category.as_str().to_string()));
    }
    if params.only_archived {
        query.push(("only_archived", "true".to_string()));
    }
    if params.limit > 0 {
        query.push(("limit", params.limit.to_string()));
    }
    if let (Some(ts), Some(id)) = (params.before_ts_ms, params.before_id.as_deref())
        && !id.is_empty()
    {
        query.push(("before_ts_ms", ts.to_string()));
        query.push(("before_id", id.to_string()));
    }
    client.get("/v1/library/entries", &query)
}

pub fn update_entry(
    client: &Client,
    entry_id: &str,
    req: &UpdateLibraryEntryRequest,
) -> Result<LibraryEntryResponse, ApiError> {
    client.patch_json(&format!("/v1/library/entries/{entry_id}"), &[], req)
}

pub fn delete_entry(
    client: &Client,
    entry_id: &str,
) -> Result<DeleteLibraryEntryResponse, ApiError> {
    client.delete(&format!("/v1/library/entries/{entry_id}"), &[])
}

pub fn pin_entry(client: &Client, entry_id: &str) -> Result<LibraryEntryResponse, ApiError> {
    client.post_json(
        &format!("/v1/library/entries/{entry_id}/pin"),
        &[],
        &serde_json::json!({}),
        None,
    )
}

pub fn register_external_ref(
    client: &Client,
    req: &RegisterExternalRefRequest,
) -> Result<RegisterExternalRefResponse, ApiError> {
    client.post_json("/v1/library/external-refs", &[], req, None)
}

pub fn verify_external_ref(
    client: &Client,
    ref_id: &str,
    project_root: Option<&str>,
) -> Result<ExternalRefLocateResponse, ApiError> {
    client.post_json(
        &format!("/v1/library/external-refs/{ref_id}/verify"),
        &[],
        &serde_json::json!({ "project_root": project_root }),
        None,
    )
}

pub fn relocate_external_ref(
    client: &Client,
    ref_id: &str,
    path: &str,
) -> Result<ExternalRefResponse, ApiError> {
    client.post_json(
        &format!("/v1/library/external-refs/{ref_id}/relocate"),
        &[],
        &serde_json::json!({ "path": path }),
        None,
    )
}

pub fn storage_usage(client: &Client) -> Result<LibraryStorageUsage, ApiError> {
    client.get("/v1/library/storage-usage", &[])
}

pub fn run_gc(client: &Client) -> Result<GcReport, ApiError> {
    client.post_json("/v1/library/gc", &[], &serde_json::json!({}), None)
}

pub fn get_storage_policy(client: &Client) -> Result<StoragePolicyBody, ApiError> {
    client.get("/v1/library/storage-policy", &[])
}

pub fn put_storage_policy(
    client: &Client,
    policy: StoragePolicy,
) -> Result<StoragePolicyBody, ApiError> {
    client.put_json(
        "/v1/library/storage-policy",
        &[],
        &StoragePolicyBody { policy },
    )
}

pub fn list_composer_drafts(client: &Client) -> Result<ComposerDraftsResponse, ApiError> {
    client.get("/v1/composer-drafts", &[])
}

pub fn put_composer_draft(
    client: &Client,
    draft: &ComposerDraft,
) -> Result<serde_json::Value, ApiError> {
    client.put_json(
        &format!("/v1/composer-drafts/{}", draft.draft_key),
        &[],
        draft,
    )
}

pub fn delete_composer_draft(client: &Client, key: &str) -> Result<serde_json::Value, ApiError> {
    client.delete(&format!("/v1/composer-drafts/{key}"), &[])
}

pub fn latest_interrupted_turn(
    client: &Client,
    chat_id: &str,
    branch_id: Option<&str>,
) -> Result<InterruptedTurnResponse, ApiError> {
    let mut query = Vec::new();
    if let Some(bid) = branch_id
        && !bid.is_empty()
    {
        query.push(("branch_id", bid.to_owned()));
    }
    client.get(&format!("/v1/chats/{chat_id}/interrupted-turn"), &query)
}

pub fn continue_interrupted_turn(
    client: &Client,
    chat_id: &str,
    turn_id: &str,
) -> Result<SendMessageResponse, ApiError> {
    client.post_json(
        &format!("/v1/chats/{chat_id}/turns/{turn_id}/continue"),
        &[],
        &serde_json::json!({}),
        None,
    )
}

pub fn is_text_mime(mime: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.starts_with("text/") {
        return true;
    }
    matches!(
        base.as_str(),
        "application/json"
            | "application/xml"
            | "application/javascript"
            | "application/x-javascript"
            | "application/ecmascript"
            | "application/typescript"
            | "application/x-sh"
            | "application/yaml"
            | "application/x-yaml"
            | "application/toml"
            | "application/x-toml"
            | "application/sql"
            | "application/graphql"
            | "application/csv"
            | "application/ndjson"
            | "application/x-ndjson"
            | "application/x-www-form-urlencoded"
            | "image/svg+xml"
    ) || (base.starts_with("application/") && (base.ends_with("+json") || base.ends_with("+xml")))
}

pub fn download(client: &Client, artifact_id: &str) -> Result<Vec<u8>, ApiError> {
    client.get_bytes_limited(
        &format!("/v1/artifacts/{artifact_id}"),
        &[],
        MAX_PREVIEW_DOWNLOAD_BYTES,
    )
}

pub fn download_to_file(client: &Client, artifact_id: &str, dest: &Path) -> Result<u64, ApiError> {
    client.download_to_file(
        &format!("/v1/artifacts/{artifact_id}"),
        &[],
        dest,
        MAX_UPLOAD_BYTES,
    )
}

fn kind_for_mime(mime: &str) -> &'static str {
    if mime.starts_with("image/") && !mime.eq_ignore_ascii_case("image/svg+xml") {
        "image"
    } else {
        "upload"
    }
}
