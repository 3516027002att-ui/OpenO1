//! Binary artifacts (API §5).
//!
//! Raw binary upload, streamed from disk for files and from memory for a
//! screen capture. Query parameters win over the `X-Artifact-*` headers in the
//! daemon, so kind and original name are sent as query.

use std::path::Path;

use crate::api::Client;
use crate::api::dto::ArtifactUploadResponse;
use crate::api::error::ApiError;

/// The daemon allows 64 MiB artifacts. Chat thumbnails use a smaller transfer
/// cap so a single preview cannot buffer the full upload budget in the UI.
pub const MAX_PREVIEW_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Stream a file from disk without buffering it in memory.
pub fn upload_file(
    client: &Client,
    path: &Path,
    name: &str,
    mime: &str,
) -> Result<ArtifactUploadResponse, ApiError> {
    let query = [
        ("kind", kind_for_mime(mime).to_string()),
        ("original_name", name.to_string()),
    ];
    client.upload_file("/v1/artifacts", &query, mime, path, MAX_UPLOAD_BYTES)
}

/// Upload in-memory bytes (screen capture PNG).
pub fn upload_bytes(
    client: &Client,
    bytes: &[u8],
    name: &str,
    mime: &str,
) -> Result<ArtifactUploadResponse, ApiError> {
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(ApiError::Invalid("单个文件超过 64 MiB 上限".into()));
    }
    let query = [
        ("kind", kind_for_mime(mime).to_string()),
        ("original_name", name.to_string()),
    ];
    client.upload_bytes("/v1/artifacts", &query, mime, bytes)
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
    if mime.starts_with("image/") {
        "image"
    } else {
        "upload"
    }
}
