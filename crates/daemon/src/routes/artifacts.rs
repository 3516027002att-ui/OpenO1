use std::path::PathBuf;

use axum::Json;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::response::Response;
use futures::StreamExt;
use futures::stream;
use openo1_storage::ArtifactCategory;
use openo1_storage::ArtifactLibraryQuery;
use openo1_storage::ComposerDraft;
use openo1_storage::LibraryEntryQuery;
use openo1_storage::LibraryStorageMode;
use openo1_storage::PutArtifactMeta;
use openo1_storage::RegisterExternalRefInput;
use openo1_storage::StoragePolicy;
use openo1_storage::UpdateArtifactRequest;
use openo1_storage::UpdateLibraryEntryRequest;
use openo1_storage::inspect_file_identity;
use openo1_storage::normalize_local_path;
use openo1_storage::sniff_mime_type;
use openo1_storage::validate_artifact_id;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::error::ApiError;
use crate::error::ApiJson;
use crate::error::ApiPath;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::state::DaemonState;

pub const MAX_ARTIFACT_UPLOAD_BYTES: usize = 64 * 1024 * 1024; // 64 MiB
const MAX_JSON_ARTIFACT_BODY_BYTES: usize = 44 * 1024 * 1024; // ~32 MiB raw base64
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;

static HEADER_ARTIFACT_KIND: HeaderName = HeaderName::from_static("x-artifact-kind");
static HEADER_ARTIFACT_NAME: HeaderName = HeaderName::from_static("x-artifact-name");
static HEADER_ARTIFACT_LIBRARY: HeaderName = HeaderName::from_static("x-artifact-library");
static HEADER_ARTIFACT_ENCODING: HeaderName = HeaderName::from_static("x-artifact-encoding");
const SNIFF_HEAD_BYTES: usize = 512;

#[derive(Debug, Default, Deserialize)]
pub struct UploadArtifactQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub original_name: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub library: bool,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub source_work_id: Option<String>,
    #[serde(default)]
    pub source_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListArtifactsQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub category: Option<ArtifactCategory>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub only_archived: bool,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub before_ts_ms: Option<u64>,
    #[serde(default)]
    pub before_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JsonArtifactUpload {
    base64: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    original_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    library: bool,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    source_chat_id: Option<String>,
    #[serde(default)]
    source_node_id: Option<String>,
    #[serde(default)]
    source_work_id: Option<String>,
    #[serde(default)]
    source_path: Option<String>,
}

async fn resolve_source_identity(
    source_path: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(raw) = source_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    else {
        return (None, None, None);
    };
    let norm = normalize_local_path(&raw);
    let source_path_norm = (!norm.is_empty()).then_some(norm);
    let probed = tokio::task::spawn_blocking(move || {
        inspect_file_identity(std::path::Path::new(&raw)).ok()
    })
    .await
    .ok()
    .flatten();
    let (vol, fid, final_norm) = match probed {
        Some(id) => {
            let final_path = id
                .resolved_path
                .as_ref()
                .map(|p| normalize_local_path(&p.to_string_lossy()))
                .filter(|s| !s.is_empty())
                .or(source_path_norm);
            (
                id.volume_guid_path,
                id.file_id_128.map(|s| s.to_ascii_lowercase()),
                final_path,
            )
        }
        None => (None, None, source_path_norm),
    };
    (vol, fid, final_norm)
}

fn non_empty_opt(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn header_bool(headers: &HeaderMap, name: &HeaderName) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("true") || s == "1")
}

struct AsyncTempFileGuard {
    path: Option<PathBuf>,
}

impl AsyncTempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
}

impl Drop for AsyncTempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `POST /v1/artifacts`
///
/// Supports:
/// - Raw binary upload (constant ~64 KiB RAM streaming into content-addressed staging up to 64 MiB)
/// - `application/json` base64 upload (`{ base64, kind?, mime_type?, original_name?, width?, height?, metadata? }`)
pub async fn upload_artifact(
    State(state): State<DaemonState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<UploadArtifactQuery>,
    body: Body,
) -> ApiResult<Response> {
    let content_type_raw = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");

    let encoding_override = query
        .encoding
        .as_deref()
        .or_else(|| {
            headers
                .get(&HEADER_ARTIFACT_ENCODING)
                .and_then(|v| v.to_str().ok())
        })
        .map(|s| s.trim().to_ascii_lowercase());
    let has_raw_name = query
        .original_name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || headers.contains_key(&HEADER_ARTIFACT_NAME);
    // Disambiguate raw `.json` file uploads from legacy Base64 JSON envelopes:
    // - `X-Artifact-Encoding: raw` / `?encoding=raw` ALWAYS forces raw streaming upload.
    // - `X-Artifact-Encoding: base64-json` / `?encoding=base64` ALWAYS selects Base64 envelope.
    // - Otherwise, `application/json` is treated as Base64 envelope ONLY when no raw filename
    //   query/header was provided (so uploading `foo.json` never collides with the envelope).
    let is_json_envelope = match encoding_override.as_deref() {
        Some("raw") => false,
        Some("base64") | Some("base64-json") => true,
        _ => {
            !has_raw_name
                && content_type_raw
                    .to_ascii_lowercase()
                    .starts_with("application/json")
        }
    };

    if is_json_envelope {
        let raw_json = axum::body::to_bytes(body, MAX_JSON_ARTIFACT_BODY_BYTES)
            .await
            .map_err(|_| {
                ApiError::payload_too_large(format!(
                    "JSON artifact payload exceeds limit ({MAX_JSON_ARTIFACT_BODY_BYTES} bytes); use raw binary upload for larger files"
                ))
            })?;
        let payload: JsonArtifactUpload = serde_json::from_slice(&raw_json)
            .map_err(|e| ApiError::bad_request("invalid_json", e.to_string()))?;
        let decoded = decode_base64(&payload.base64)
            .map_err(|msg| ApiError::bad_request("invalid_argument", msg))?;
        if decoded.len() > MAX_ARTIFACT_UPLOAD_BYTES {
            return Err(ApiError::payload_too_large(format!(
                "decoded artifact exceeds maximum size ({MAX_ARTIFACT_UPLOAD_BYTES} bytes)"
            )));
        }

        let mime_type = payload
            .mime_type
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sniff_mime_type(&decoded).to_string());
        let kind = payload
            .kind
            .or(query.kind)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_kind_for_mime(&mime_type).to_string());

        let header_library = header_bool(&headers, &HEADER_ARTIFACT_LIBRARY);
        let add_to_library = !matches!(kind.as_str(), "raw_tool_output" | "imported_reasoning_archive")
            && (payload.library
                || query.library
                || header_library
                || matches!(kind.as_str(), "upload" | "image"));

        let (source_volume_guid, source_file_id_128, source_path_norm) =
            resolve_source_identity(payload.source_path.or(query.source_path)).await;
        let meta = PutArtifactMeta {
            kind,
            mime_type,
            original_name: payload.original_name.or(query.original_name),
            width: payload.width.or(query.width),
            height: payload.height.or(query.height),
            vision_caption: None,
            perceptual_hash: None,
            metadata: payload.metadata.unwrap_or_else(|| json!({})),
            add_to_library,
            project_id: non_empty_opt(payload.project_id.or(query.project_id)),
            source_chat_id: non_empty_opt(payload.source_chat_id.or(query.source_chat_id)),
            source_node_id: non_empty_opt(payload.source_node_id.or(query.source_node_id)),
            source_work_id: non_empty_opt(payload.source_work_id.or(query.source_work_id)),
            source_volume_guid,
            source_file_id_128,
            source_path_norm,
        };

        let (blob_ref, artifact) = state
            .runtime
            .storage()
            .settings()
            .put_artifact_bytes(decoded, meta)
            .await?;

        return Ok((
            StatusCode::CREATED,
            Json(json!({
                "artifact": artifact,
                "deduplicated": blob_ref.deduplicated,
            })),
        )
            .into_response());
    }

    // Raw binary streaming upload: stream chunks directly into a same-volume staging file
    // so uploading up to 64 MiB uses constant memory.
    let artifacts = state.runtime.storage().artifacts();
    let staging_dir = artifacts.root_dir().join(".staging");
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(|e| ApiError::internal(format!("failed creating artifact staging dir: {e}")))?;

    let tmp_path = staging_dir.join(format!(".upload-{}.tmp", Uuid::new_v4().simple()));
    let _tmp_guard = AsyncTempFileGuard::new(tmp_path.clone());

    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| ApiError::internal(format!("failed creating upload temp file: {e}")))?;

    let mut stream = body.into_data_stream();
    let mut total_bytes: usize = 0;
    let mut sniff_head: Vec<u8> = Vec::with_capacity(SNIFF_HEAD_BYTES);

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(chunk) => chunk,
            Err(e) => {
                // A write_all may still own a background file handle. Finish
                // it before the staging guard removes this partial upload.
                let _ = file.flush().await;
                return Err(ApiError::bad_request(
                    "invalid_argument",
                    format!("failed reading upload stream: {e}"),
                ));
            }
        };
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > MAX_ARTIFACT_UPLOAD_BYTES {
            let _ = file.flush().await;
            return Err(ApiError::payload_too_large(format!(
                "artifact upload exceeds maximum size ({MAX_ARTIFACT_UPLOAD_BYTES} bytes)"
            )));
        }
        if sniff_head.len() < SNIFF_HEAD_BYTES {
            let take = (SNIFF_HEAD_BYTES - sniff_head.len()).min(chunk.len());
            sniff_head.extend_from_slice(&chunk[..take]);
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| ApiError::internal(format!("failed writing upload chunk: {e}")))?;
    }
    file.flush()
        .await
        .map_err(|e| ApiError::internal(format!("failed flushing upload temp file: {e}")))?;
    drop(file);

    let blob_ref = artifacts.put_file_async(tmp_path).await?;

    let header_mime = content_type_raw
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("application/octet-stream"));
    let mime_type = header_mime
        .map(str::to_string)
        .unwrap_or_else(|| sniff_mime_type(&sniff_head).to_string());

    let header_kind = headers
        .get(&HEADER_ARTIFACT_KIND)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let header_name = headers
        .get(&HEADER_ARTIFACT_NAME)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let kind = query
        .kind
        .or(header_kind)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_kind_for_mime(&mime_type).to_string());

    let header_library = header_bool(&headers, &HEADER_ARTIFACT_LIBRARY);
    let add_to_library = !matches!(kind.as_str(), "raw_tool_output" | "imported_reasoning_archive")
        && (query.library || header_library || matches!(kind.as_str(), "upload" | "image"));

    let (source_volume_guid, source_file_id_128, source_path_norm) =
        resolve_source_identity(query.source_path).await;
    let meta = PutArtifactMeta {
        kind,
        mime_type,
        original_name: query.original_name.or(header_name),
        width: query.width,
        height: query.height,
        vision_caption: None,
        perceptual_hash: None,
        metadata: json!({}),
        add_to_library,
        project_id: non_empty_opt(query.project_id),
        source_chat_id: non_empty_opt(query.source_chat_id),
        source_node_id: non_empty_opt(query.source_node_id),
        source_work_id: non_empty_opt(query.source_work_id),
        source_volume_guid,
        source_file_id_128,
        source_path_norm,
    };

    let artifact = state
        .runtime
        .storage()
        .settings()
        .register_artifact_meta(&blob_ref, meta)
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "artifact": artifact,
            "deduplicated": blob_ref.deduplicated,
        })),
    )
        .into_response())
}

/// `GET /v1/artifacts/{id}` — constant-memory 64 KiB streaming download with `ETag` & `304`.
pub async fn download_artifact(
    State(state): State<DaemonState>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Response> {
    validate_artifact_id(&id)?;
    let etag_value = format!("\"{id}\"");

    // Verify blob exists BEFORE answering `304 Not Modified`.
    let storage = state.runtime.storage();
    if !storage.artifacts().exists(&id)? {
        return Err(ApiError::not_found("artifact", id));
    }

    if let Some(if_none_match) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && if_none_match_matches(if_none_match, &etag_value)
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        set_artifact_cache_headers(resp.headers_mut(), &etag_value);
        return Ok(resp);
    }

    let (mime_type, file) = match state.runtime.open_artifact_read(&id).await {
        Ok((meta, file)) => (meta.mime_type, file),
        Err(openo1_runtime::RuntimeError::NotFound { .. }) => {
            // Blob exists in sharded ArtifactStore without a SQLite metadata row (e.g. diff blob).
            let mut file = storage.artifacts().open_read_async(&id).await?;
            let mut probe = [0u8; SNIFF_HEAD_BYTES];
            let n = file
                .read(&mut probe)
                .await
                .map_err(|e| ApiError::internal(format!("failed probing artifact header: {e}")))?;
            file.seek(std::io::SeekFrom::Start(0))
                .await
                .map_err(|e| ApiError::internal(format!("failed seeking artifact start: {e}")))?;
            (sniff_mime_type(&probe[..n]).to_string(), file)
        }
        Err(err) => return Err(err.into()),
    };
    let file_len = file
        .metadata()
        .await
        .map_err(|e| ApiError::internal(format!("failed reading artifact file metadata: {e}")))?
        .len();

    let byte_stream = stream::try_unfold(file, |mut f| async move {
        let mut buf = vec![0u8; STREAM_READ_CHUNK_BYTES];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            Ok::<_, std::io::Error>(None)
        } else {
            buf.truncate(n);
            Ok(Some((Bytes::from(buf), f)))
        }
    });

    let mut resp = Response::new(Body::from_stream(byte_stream));
    *resp.status_mut() = StatusCode::OK;
    let resp_headers = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(&mime_type) {
        resp_headers.insert(header::CONTENT_TYPE, ct);
    } else {
        resp_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    if let Ok(cl) = HeaderValue::from_str(&file_len.to_string()) {
        resp_headers.insert(header::CONTENT_LENGTH, cl);
    }
    set_artifact_cache_headers(resp_headers, &etag_value);
    Ok(resp)
}

/// `GET /v1/artifacts` — cursor-paginated listing of user-visible library artifacts.
pub async fn list_artifacts(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListArtifactsQuery>,
) -> ApiResult<Json<Value>> {
    let page = state
        .runtime
        .list_library_artifacts(ArtifactLibraryQuery {
            q: query.q,
            category: query.category,
            include_archived: query.include_archived,
            only_archived: query.only_archived,
            limit: query.limit.unwrap_or(50),
            before_ts_ms: query.before_ts_ms,
            before_id: query.before_id,
        })
        .await?;
    Ok(Json(serde_json::to_value(page).map_err(|e| {
        ApiError::internal(format!("failed serializing artifact library page: {e}"))
    })?))
}

/// `PATCH /v1/artifacts/{id}` — rename or archive/restore a library artifact.
pub async fn patch_artifact(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<UpdateArtifactRequest>,
) -> ApiResult<Json<Value>> {
    validate_artifact_id(&id)?;
    let artifact = state.runtime.update_artifact_meta(&id, req).await?;
    Ok(Json(json!({ "artifact": artifact })))
}

/// `GET /v1/artifacts/{id}/meta`
pub async fn get_artifact_meta(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    validate_artifact_id(&id)?;
    let artifact = state.runtime.get_artifact_meta(&id).await?;
    Ok(Json(json!({ "artifact": artifact })))
}

// ---------------------------------------------------------------------------
// Schema v12: Library Entries, External File Refs, Recovery Drafts & GC
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ListLibraryEntriesQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub category: Option<ArtifactCategory>,
    #[serde(default)]
    pub storage_mode: Option<LibraryStorageMode>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub only_archived: bool,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub before_ts_ms: Option<u64>,
    #[serde(default)]
    pub before_id: Option<String>,
}

pub async fn list_library_entries(
    State(state): State<DaemonState>,
    ApiQuery(query): ApiQuery<ListLibraryEntriesQuery>,
) -> ApiResult<Json<Value>> {
    let page = state
        .runtime
        .list_library_entries(LibraryEntryQuery {
            q: query.q,
            category: query.category,
            storage_mode: query.storage_mode,
            include_archived: query.include_archived,
            only_archived: query.only_archived,
            limit: query.limit.unwrap_or(50),
            before_ts_ms: query.before_ts_ms,
            before_id: query.before_id,
        })
        .await?;
    Ok(Json(serde_json::to_value(page).map_err(|e| {
        ApiError::internal(format!("failed serializing library entries: {e}"))
    })?))
}

pub async fn patch_library_entry(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<UpdateLibraryEntryRequest>,
) -> ApiResult<Json<Value>> {
    let entry = state.runtime.update_library_entry(&id, req).await?;
    Ok(Json(json!({ "entry": entry })))
}

pub async fn delete_library_entry(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let report = state.runtime.delete_library_entry_permanent(&id).await?;
    Ok(Json(json!({ "deleted": true, "gc": report })))
}

pub async fn pin_library_entry(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let entry = state.runtime.pin_library_entry_fallback(&id).await?;
    Ok(Json(json!({ "entry": entry })))
}

pub async fn register_external_ref(
    State(state): State<DaemonState>,
    ApiJson(input): ApiJson<RegisterExternalRefInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (external_ref, entry, deduplicated) = state.runtime.register_external_ref(input).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "external_ref": external_ref,
            "entry": entry,
            "deduplicated": deduplicated,
        })),
    ))
}

#[derive(Debug, Default, Deserialize)]
pub struct VerifyExternalRefRequest {
    #[serde(default)]
    pub project_root: Option<String>,
}

pub async fn verify_external_ref(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    body: Option<Json<VerifyExternalRefRequest>>,
) -> ApiResult<Json<Value>> {
    let project_root = body
        .and_then(|Json(b)| b.project_root)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let result = state.runtime.verify_external_ref(&id, project_root).await?;
    Ok(Json(serde_json::to_value(result).map_err(|e| {
        ApiError::internal(format!("failed serializing locate result: {e}"))
    })?))
}

#[derive(Debug, Deserialize)]
pub struct RelocateExternalRefRequest {
    pub path: String,
}

pub async fn relocate_external_ref(
    State(state): State<DaemonState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<RelocateExternalRefRequest>,
) -> ApiResult<Json<Value>> {
    let external_ref = state
        .runtime
        .relocate_external_ref_manual(&id, &req.path)
        .await?;
    Ok(Json(json!({ "external_ref": external_ref })))
}

pub async fn get_storage_usage(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let usage = state.runtime.library_storage_usage().await?;
    Ok(Json(serde_json::to_value(usage).map_err(|e| {
        ApiError::internal(format!("failed serializing storage usage: {e}"))
    })?))
}

pub async fn run_artifact_gc(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let report = state.runtime.run_artifact_gc().await?;
    Ok(Json(serde_json::to_value(report).map_err(|e| {
        ApiError::internal(format!("failed serializing gc report: {e}"))
    })?))
}

#[derive(Debug, Deserialize)]
pub struct StoragePolicyBody {
    pub policy: StoragePolicy,
}

pub async fn get_storage_policy(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let policy = state.runtime.get_library_storage_policy().await?;
    Ok(Json(json!({ "policy": policy })))
}

pub async fn put_storage_policy(
    State(state): State<DaemonState>,
    ApiJson(req): ApiJson<StoragePolicyBody>,
) -> ApiResult<Json<Value>> {
    let policy = state.runtime.set_library_storage_policy(req.policy).await?;
    Ok(Json(json!({ "policy": policy })))
}

pub async fn list_composer_drafts(State(state): State<DaemonState>) -> ApiResult<Json<Value>> {
    let drafts = state.runtime.list_composer_drafts().await?;
    Ok(Json(json!({ "drafts": drafts })))
}

pub async fn put_composer_draft(
    State(state): State<DaemonState>,
    ApiPath(key): ApiPath<String>,
    ApiJson(mut draft): ApiJson<ComposerDraft>,
) -> ApiResult<Json<Value>> {
    draft.draft_key = key;
    let saved = state.runtime.upsert_composer_draft(draft).await?;
    Ok(Json(json!({ "draft": saved })))
}

pub async fn delete_composer_draft(
    State(state): State<DaemonState>,
    ApiPath(key): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let deleted = state.runtime.delete_composer_draft(&key).await?;
    Ok(Json(json!({ "deleted": deleted })))
}

#[derive(Debug, Default, Deserialize)]
pub struct InterruptedTurnQuery {
    #[serde(default)]
    pub branch_id: Option<String>,
}

pub async fn get_interrupted_turn(
    State(state): State<DaemonState>,
    ApiPath(chat_id): ApiPath<String>,
    ApiQuery(query): ApiQuery<InterruptedTurnQuery>,
) -> ApiResult<Json<Value>> {
    let turn = state
        .runtime
        .latest_interrupted_turn(&chat_id, query.branch_id.as_deref())
        .await?;
    Ok(Json(json!({ "turn": turn })))
}

pub async fn continue_interrupted_turn(
    State(state): State<DaemonState>,
    ApiPath((chat_id, turn_id)): ApiPath<(String, String)>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let resp = state
        .runtime
        .continue_interrupted_turn(&chat_id, &turn_id)
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::to_value(resp).map_err(|e| {
            ApiError::internal(format!("failed serializing turn continuation: {e}"))
        })?),
    ))
}

pub async fn list_work_attachments(
    State(state): State<DaemonState>,
    ApiPath(work_id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let attachments = state.runtime.list_work_attachments(&work_id).await?;
    Ok(Json(json!({ "attachments": attachments })))
}

pub async fn list_work_injections(
    State(state): State<DaemonState>,
    ApiPath(work_id): ApiPath<String>,
) -> ApiResult<Json<Value>> {
    let injections = state.runtime.list_work_injections(&work_id).await?;
    Ok(Json(json!({ "injections": injections })))
}

fn set_artifact_cache_headers(headers: &mut HeaderMap, etag: &str) {
    if let Ok(v) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, v);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

fn if_none_match_matches(header_val: &str, canonical_etag: &str) -> bool {
    let trimmed = header_val.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').any(|candidate| {
        let c = candidate.trim();
        let stripped = c.strip_prefix("W/").unwrap_or(c);
        stripped == canonical_etag
    })
}

fn default_kind_for_mime(mime: &str) -> &'static str {
    if mime.starts_with("image/") && !mime.eq_ignore_ascii_case("image/svg+xml") {
        "image"
    } else if mime.starts_with("text/") {
        "text"
    } else {
        "upload"
    }
}

/// Strict pure-Rust RFC 4648 base64 decoder (ignores ASCII whitespace; supports standard padding).
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }

    let mut out = Vec::with_capacity((bytes.len() / 4 + 1) * 3);
    let mut i = 0;
    while i < bytes.len() {
        let remaining = bytes.len() - i;
        let b0 = bytes[i];
        let b1 = *bytes.get(i + 1).ok_or("truncated base64 quantum")?;
        let b2 = bytes.get(i + 2).copied();
        let b3 = bytes.get(i + 3).copied();

        let v0 = b64_val(b0)?;
        let v1 = b64_val(b1)?;

        match (b2, b3) {
            (Some(b'='), Some(b'=')) | (None, None) => {
                if remaining > 4 {
                    return Err("unexpected base64 padding before end of input".to_string());
                }
                out.push((v0 << 2) | (v1 >> 4));
            }
            (Some(c2), Some(b'=')) | (Some(c2), None) => {
                if remaining > 4 {
                    return Err("unexpected base64 padding before end of input".to_string());
                }
                let v2 = b64_val(c2)?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            }
            (Some(c2), Some(c3)) => {
                let v2 = b64_val(c2)?;
                let v3 = b64_val(c3)?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
            (None, Some(_)) => return Err("malformed base64 input".to_string()),
        }
        i += 4;
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' | b'-' => Ok(62),
        b'/' | b'_' => Ok(63),
        _ => Err(format!("invalid base64 byte 0x{b:02x}")),
    }
}
