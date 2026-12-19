use axum::Json;
use axum::extract::FromRequest;
use axum::extract::FromRequestParts;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::Request;
use axum::extract::rejection::JsonRejection;
use axum::extract::rejection::PathRejection;
use axum::extract::rejection::QueryRejection;
use axum::http::StatusCode;
use axum::http::header;
use axum::http::request::Parts;
use axum::response::IntoResponse;
use axum::response::Response;
use openo1_runtime::RuntimeError;
use openo1_storage::StorageError;
use openo1_storage::UpdateChat;
use openo1_storage::UpdateMemoryPatch;
use openo1_storage::UpdateProject;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;

/// Unified JSON error payload returned by all `/v1/*` endpoints (PRD §2.4, API_V1 §3).
#[derive(Debug, Clone, Serialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Typed HTTP error that always serializes as `{ "error": { "code", "message", "details" } }`.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn not_found(entity: &'static str, id: impl Into<String>) -> Self {
        let id = id.into();
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("{entity} '{id}' not found"),
        )
        .with_details(json!({ "entity": entity, "id": id }))
    }

    pub fn route_not_found(path: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "route_not_found",
            format!("no /v1 route matches '{path}'"),
        )
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn locked(entity: &'static str, id: impl Into<String>, reason: impl Into<String>) -> Self {
        let id = id.into();
        let reason = reason.into();
        Self::new(
            StatusCode::LOCKED,
            "locked",
            format!("{entity} '{id}' is locked: {reason}"),
        )
        .with_details(json!({ "entity": entity, "id": id, "reason": reason }))
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    pub fn unsupported_media_type(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            message,
        )
    }

    pub fn too_many_requests(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, code, message)
    }

    pub fn service_unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorEnvelope {
            error: ErrorBody {
                code: self.code,
                message: self.message,
                details: self.details,
            },
        };
        let mut resp = (self.status, Json(body)).into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        resp.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        );
        resp
    }
}

impl From<RuntimeError> for ApiError {
    fn from(err: RuntimeError) -> Self {
        let status =
            StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let code = err.error_code();
        let details = err.details();
        let message = err.to_string();
        Self {
            status,
            code,
            message,
            details: if details.is_null() {
                None
            } else {
                Some(details)
            },
        }
    }
}

impl From<StorageError> for ApiError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::NotFound { entity, id } => Self::not_found(entity, id),
            StorageError::Conflict { entity, id, reason } => {
                let code = match entity {
                    "memory" | "project_memory" | "thinking_thread" => "cas_conflict",
                    "approval" => "approval_already_resolved",
                    "dream_run" => "dream_already_running",
                    "model_provider" => "provider_in_use",
                    _ => "conflict",
                };
                Self::conflict(code, format!("{entity} '{id}': {reason}"))
                    .with_details(json!({ "entity": entity, "id": id, "reason": reason }))
            }
            StorageError::Locked { entity, id, reason } => Self::locked(entity, id, reason),
            StorageError::InvalidArgument(msg) => Self::bad_request("invalid_argument", msg),
            StorageError::IntegrityMismatch {
                id,
                expected,
                actual,
            } => Self::internal(format!(
                "artifact integrity mismatch for '{id}': expected {expected}, actual {actual}"
            )),
            StorageError::EngineClosed => {
                Self::service_unavailable("service_unavailable", "storage engine is shut down")
            }
            other => Self::internal(other.to_string()),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Custom JSON extractor returning the unified `ApiError` envelope instead of plain text.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(rejection) => Err(map_json_rejection(rejection)),
        }
    }
}

/// Older clients emitted null for every untouched Option. Only an explicit
/// merge-patch request may clear a nullable field. Decode the body once.
pub struct ApiPatch<T>(pub T);

trait NullablePatch {
    fn ignore_legacy_nulls(&mut self);
}

fn ignore_null<T>(field: &mut Option<Option<T>>) {
    if matches!(field, Some(None)) {
        *field = None;
    }
}

impl NullablePatch for UpdateProject {
    fn ignore_legacy_nulls(&mut self) {
        ignore_null(&mut self.workspace_path);
    }
}

impl NullablePatch for UpdateChat {
    fn ignore_legacy_nulls(&mut self) {
        ignore_null(&mut self.project_id);
        ignore_null(&mut self.reasoning_effort);
    }
}

impl NullablePatch for UpdateMemoryPatch {
    fn ignore_legacy_nulls(&mut self) {
        ignore_null(&mut self.source_chat_id);
        ignore_null(&mut self.source_node_range);
    }
}

impl<S, T> FromRequest<S> for ApiPatch<T>
where
    S: Send + Sync,
    T: DeserializeOwned + NullablePatch,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let mut content_types = req.headers().get_all(header::CONTENT_TYPE).iter();
        let content_type = content_types.next();
        if content_types.next().is_some() {
            return Err(ApiError::unsupported_media_type(
                "PATCH requires a single Content-Type header",
            ));
        }
        // ApiJson below checks that the full value (including parameters) is valid JSON MIME.
        let merge = content_type
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                let media_type = value.split_once(';').map_or(value, |(kind, _)| kind);
                media_type
                    .trim()
                    .eq_ignore_ascii_case("application/merge-patch+json")
            });
        let ApiJson(mut patch) = ApiJson::<T>::from_request(req, state).await?;
        if !merge {
            patch.ignore_legacy_nulls();
        }
        Ok(Self(patch))
    }
}

fn map_json_rejection(rejection: JsonRejection) -> ApiError {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => {
            ApiError::unsupported_media_type("expected header `Content-Type: application/json`")
        }
        JsonRejection::BytesRejection(err) => {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::payload_too_large(err.body_text())
            } else {
                ApiError::bad_request("invalid_json", err.body_text())
            }
        }
        other => ApiError::bad_request("invalid_json", other.body_text()),
    }
}

/// Custom Query extractor returning the unified `ApiError` envelope.
pub struct ApiQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(val)) => Ok(Self(val)),
            Err(rejection) => Err(map_query_rejection(rejection)),
        }
    }
}

fn map_query_rejection(rejection: QueryRejection) -> ApiError {
    ApiError::bad_request("invalid_query", rejection.body_text())
}

/// Custom Path extractor returning the unified `ApiError` envelope.
pub struct ApiPath<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(val)) => Ok(Self(val)),
            Err(rejection) => Err(map_path_rejection(rejection)),
        }
    }
}

fn map_path_rejection(rejection: PathRejection) -> ApiError {
    ApiError::bad_request("invalid_path", rejection.body_text())
}

#[cfg(test)]
mod patch_tests {
    use axum::body::Body;

    use super::*;

    const JSON: &str = "application/json";
    const MERGE: &str = "Application/Merge-Patch+Json; charset=utf-8";

    async fn extract<T: NullablePatch + DeserializeOwned + Serialize>(
        types: &[&str],
        body: Value,
    ) -> ApiResult<Value> {
        let mut request = Request::builder().method("PATCH");
        for &content_type in types {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let ApiPatch(patch) = ApiPatch::<T>::from_request(request, &()).await?;
        Ok(serde_json::to_value(patch).unwrap())
    }

    #[tokio::test]
    async fn nullable_patch_only_clears_explicit_merge_fields() {
        let project = json!({"workspace_path": null, "pinned": false});
        let chat = json!({"project_id": null, "reasoning_effort": null, "title": "New"});
        let memory = json!({
            "expected_version": 3, "title": null, "summary_text": null, "detail_text": null,
            "tags": null, "user_locked": false, "source_chat_id": null, "source_node_range": null,
            "confidence_bps": null, "salience_bps": null
        });
        for kind in [JSON, "application/vnd.legacy+json"] {
            assert_eq!(
                extract::<UpdateProject>(&[kind], project.clone())
                    .await
                    .unwrap(),
                json!({"pinned": false})
            );
            assert_eq!(
                extract::<UpdateChat>(&[kind], chat.clone()).await.unwrap(),
                json!({"title": "New"})
            );
            assert_eq!(
                extract::<UpdateMemoryPatch>(&[kind], memory.clone())
                    .await
                    .unwrap(),
                json!({"expected_version": 3, "user_locked": false})
            );
        }
        assert_eq!(
            extract::<UpdateProject>(&[MERGE], project.clone())
                .await
                .unwrap(),
            project
        );
        assert_eq!(
            extract::<UpdateChat>(&[MERGE], chat.clone()).await.unwrap(),
            chat
        );
        assert_eq!(
            extract::<UpdateMemoryPatch>(&[MERGE], memory)
                .await
                .unwrap(),
            json!({"expected_version": 3, "user_locked": false, "source_chat_id": null, "source_node_range": null})
        );
    }

    #[tokio::test]
    async fn nullable_patch_preserves_values_and_omissions_and_rejects_ambiguous_headers() {
        for kind in [JSON, MERGE] {
            for project in [json!({}), json!({"workspace_path": "C:/project"})] {
                assert_eq!(
                    extract::<UpdateProject>(&[kind], project.clone())
                        .await
                        .unwrap(),
                    project
                );
            }
            for chat in [
                json!({}),
                json!({"project_id": "proj_01", "reasoning_effort": "high"}),
            ] {
                assert_eq!(
                    extract::<UpdateChat>(&[kind], chat.clone()).await.unwrap(),
                    chat
                );
            }
            for memory in [
                json!({"expected_version": 1}),
                json!({"expected_version": 1, "source_chat_id": "chat_01", "source_node_range": "a..b", "confidence_bps": 0}),
            ] {
                assert_eq!(
                    extract::<UpdateMemoryPatch>(&[kind], memory.clone())
                        .await
                        .unwrap(),
                    memory
                );
            }
        }
        for types in [[MERGE, JSON], [JSON, MERGE], [MERGE, MERGE]] {
            let error = extract::<UpdateChat>(&types, json!({"project_id": null}))
                .await
                .unwrap_err();
            assert_eq!(error.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
    }
}
