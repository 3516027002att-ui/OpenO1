use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use axum::body::Body;
use axum::body::Bytes;
use axum::body::HttpBody;
use axum::extract::MatchedPath;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::Uri;
use axum::http::header;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use openo1_storage::Sha256;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::ApiError;

mod chat_receipts;
pub(crate) use chat_receipts::ChatReceipt;

pub const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
pub const MAX_IDEMPOTENCY_RESPONSE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB
pub const IDEMPOTENCY_TTL: Duration = Duration::from_secs(10 * 60);
pub const IDEMPOTENCY_MAX_ENTRIES: usize = 1024;

pub static HEADER_IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
pub static HEADER_IDEMPOTENCY_REPLAYED: HeaderName =
    HeaderName::from_static("x-idempotency-replayed");

const BUILTIN_DESKTOP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "https://tauri.localhost",
    "app://localhost",
    "openo1://localhost",
];

/// Security configuration shared across Axum middleware layers.
#[derive(Clone)]
pub struct SecurityConfig {
    /// Pre-hashed SHA-256 hex digest (64 ASCII bytes) of the active 256-bit Bearer token.
    /// Comparing SHA-256 digests in constant time prevents both content and length timing leaks.
    token_sha256_hex: [u8; 64],
    bound_port: Arc<AtomicU16>,
    extra_allowed_origins: Arc<HashSet<String>>,
    idempotency: Arc<IdempotencyStore>,
    upload_shutdown: Option<CancellationToken>,
}

impl fmt::Debug for SecurityConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecurityConfig")
            .field("token_sha256_hex", &"<redacted>")
            .field("bound_port", &self.bound_port.load(Ordering::Acquire))
            .field("extra_allowed_origins", &self.extra_allowed_origins)
            .finish()
    }
}

impl SecurityConfig {
    pub fn new(token: &str, bound_port: u16, extra_allowed_origins: Vec<String>) -> Self {
        let digest = sha256_hex_bytes(token.as_bytes());
        let normalized_origins: HashSet<String> = extra_allowed_origins
            .into_iter()
            .filter_map(|raw| normalize_origin(&raw))
            .collect();
        Self {
            token_sha256_hex: digest,
            bound_port: Arc::new(AtomicU16::new(bound_port)),
            extra_allowed_origins: Arc::new(normalized_origins),
            idempotency: Arc::new(IdempotencyStore::new(
                IDEMPOTENCY_MAX_ENTRIES,
                IDEMPOTENCY_TTL,
            )),
            upload_shutdown: None,
        }
    }

    pub(crate) fn with_upload_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.upload_shutdown = Some(shutdown);
        self
    }

    pub fn set_bound_port(&self, port: u16) {
        self.bound_port.store(port, Ordering::Release);
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire)
    }

    pub fn verify_bearer_token(&self, provided: &str) -> bool {
        if provided.is_empty() {
            return false;
        }
        let provided_digest = sha256_hex_bytes(provided.as_bytes());
        constant_time_eq_64(&self.token_sha256_hex, &provided_digest)
    }

    pub fn validate_host(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let mut all = headers.get_all(header::HOST).iter();
        let Some(first) = all.next() else {
            return Err(ApiError::forbidden(
                "forbidden_host",
                "missing required Host header",
            ));
        };
        if all.next().is_some() {
            return Err(ApiError::forbidden(
                "forbidden_host",
                "multiple Host headers are not permitted",
            ));
        }
        let Ok(raw) = first.to_str() else {
            return Err(ApiError::forbidden(
                "forbidden_host",
                "Host header contains non-ASCII bytes",
            ));
        };
        if raw.is_empty()
            || raw
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ApiError::forbidden(
                "forbidden_host",
                "Host header contains invalid characters",
            ));
        }

        let (host, port_opt) = split_host_port(raw).ok_or_else(|| {
            ApiError::forbidden("forbidden_host", format!("malformed Host header '{raw}'"))
        })?;

        let host_lower = host.to_ascii_lowercase();
        let is_loopback = matches!(host_lower.as_str(), "127.0.0.1" | "localhost" | "[::1]");
        if !is_loopback {
            return Err(ApiError::forbidden(
                "forbidden_host",
                format!("Host '{raw}' is not an allowed loopback host"),
            ));
        }

        let expected_port = self.bound_port();
        if let Some(port) = port_opt
            && expected_port != 0
            && port != expected_port
        {
            return Err(ApiError::forbidden(
                "forbidden_host",
                format!("Host port {port} does not match daemon port {expected_port}"),
            ));
        }

        Ok(())
    }

    /// Validates `Origin` when present. Returns `Ok(Some(header_value))` for allowlisted origins
    /// and `Ok(None)` when no `Origin` header was sent (e.g. CLI / native clients).
    pub fn validate_origin(&self, headers: &HeaderMap) -> Result<Option<HeaderValue>, ApiError> {
        let mut all = headers.get_all(header::ORIGIN).iter();
        let Some(first) = all.next() else {
            return Ok(None);
        };
        if all.next().is_some() {
            return Err(ApiError::forbidden(
                "forbidden_origin",
                "multiple Origin headers are not permitted",
            ));
        }
        let Ok(raw) = first.to_str() else {
            return Err(ApiError::forbidden(
                "forbidden_origin",
                "Origin header contains non-ASCII bytes",
            ));
        };
        let Some(normalized) = normalize_origin(raw) else {
            return Err(ApiError::forbidden(
                "forbidden_origin",
                format!("Origin '{raw}' is not allowed"),
            ));
        };

        if self.is_origin_allowed(&normalized) {
            let val = HeaderValue::from_str(&normalized)
                .map_err(|_| ApiError::forbidden("forbidden_origin", "invalid Origin header"))?;
            Ok(Some(val))
        } else {
            Err(ApiError::forbidden(
                "forbidden_origin",
                format!("Origin '{raw}' is not in the loopback/desktop allowlist"),
            ))
        }
    }

    fn is_origin_allowed(&self, normalized: &str) -> bool {
        if BUILTIN_DESKTOP_ORIGINS.contains(&normalized)
            || self.extra_allowed_origins.contains(normalized)
        {
            return true;
        }
        // Allow any loopback HTTP/HTTPS origin (e.g. local Vite/Electron/WebView dev servers).
        let rest = normalized
            .strip_prefix("http://")
            .or_else(|| normalized.strip_prefix("https://"));
        if let Some(rest) = rest
            && let Some((host, _port)) = split_host_port(rest)
        {
            return matches!(host, "127.0.0.1" | "localhost" | "[::1]");
        }
        false
    }
}

fn sha256_hex_bytes(input: &[u8]) -> [u8; 64] {
    let hex = openo1_storage::sha256_hex(input);
    let mut out = [0u8; 64];
    out.copy_from_slice(hex.as_bytes());
    out
}

#[inline(never)]
fn constant_time_eq_64(a: &[u8; 64], b: &[u8; 64]) -> bool {
    let mut diff = 0u8;
    for i in 0..64 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

fn split_host_port(raw: &str) -> Option<(&str, Option<u16>)> {
    if raw.is_empty() || raw.contains('@') || raw.contains('/') || raw.contains('?') {
        return None;
    }
    if raw.starts_with('[') {
        let close = raw.find(']')?;
        let host = &raw[..=close];
        let rest = &raw[close + 1..];
        if rest.is_empty() {
            Some((host, None))
        } else {
            let port_str = rest.strip_prefix(':')?;
            let port = parse_strict_port(port_str)?;
            Some((host, Some(port)))
        }
    } else if let Some((host, port_str)) = raw.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return None;
        }
        let port = parse_strict_port(port_str)?;
        Some((host, Some(port)))
    } else {
        Some((raw, None))
    }
}

fn parse_strict_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = s.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(port)
}

/// Strictly parses and normalizes an RFC 6454 origin (`scheme://host[:port]`).
/// Rejects `null`, userinfo (`@`), paths, queries, fragments, and control whitespace.
pub fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed != raw
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let uri: Uri = raw.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        "http" | "https" | "tauri" | "app" | "openo1"
    ) {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    if let Some(pq) = uri.path_and_query()
        && pq.as_str() != "/"
    {
        return None;
    }
    // Reject trailing slash in raw origin (RFC 6454 origins have no path).
    if raw.ends_with('/') {
        return None;
    }

    let host_raw = authority.host().to_ascii_lowercase();
    let host_fmt = if host_raw.contains(':') && !host_raw.starts_with('[') {
        format!("[{host_raw}]")
    } else {
        host_raw
    };
    if let Some(port) = authority.port_u16() {
        Some(format!("{scheme}://{host_fmt}:{port}"))
    } else {
        Some(format!("{scheme}://{host_fmt}"))
    }
}

fn attach_cors_headers(headers: &mut HeaderMap, origin: &HeaderValue, is_preflight: bool) {
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(
            "ETag, X-Idempotency-Replayed, Content-Type, Content-Length, X-OpenO1-Event-Epoch",
        ),
    );
    if is_preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "Authorization, Content-Type, Idempotency-Key, If-None-Match, Last-Event-ID, X-OpenO1-Event-Epoch, X-Artifact-Kind, X-Artifact-Name",
            ),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
}

fn attach_security_headers(headers: &mut HeaderMap) {
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
}

fn extract_bearer_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = all.next() else {
        return Err(ApiError::unauthorized(
            "missing `Authorization: Bearer <token>` header",
        ));
    };
    if all.next().is_some() {
        return Err(ApiError::unauthorized(
            "multiple Authorization headers are not permitted",
        ));
    }
    let Ok(val) = first.to_str() else {
        return Err(ApiError::unauthorized(
            "Authorization header contains invalid characters",
        ));
    };
    let Some(token) = val.strip_prefix("Bearer ") else {
        return Err(ApiError::unauthorized(
            "Authorization header must use `Bearer <token>` scheme",
        ));
    };
    if token.is_empty() {
        return Err(ApiError::unauthorized("empty Bearer token"));
    }
    Ok(token)
}

/// Axum middleware enforcing `Host`, `Origin`/CORS, constant-time `Authorization: Bearer`,
/// and singleflight `Idempotency-Key` semantics on mutating `POST` requests.
pub async fn security_and_idempotency_middleware(
    State(security): State<SecurityConfig>,
    req: Request,
    next: Next,
) -> Response {
    // 1. Strict Host validation (anti-DNS-rebinding)
    if let Err(err) = security.validate_host(req.headers()) {
        return err.into_response();
    }

    // 2. Strict Origin allowlist (anti-localhost-CSRF)
    let matched_origin = match security.validate_origin(req.headers()) {
        Ok(origin) => origin,
        Err(err) => return err.into_response(),
    };

    // Handle CORS preflight OPTIONS for allowlisted origins without requiring Bearer token.
    if req.method() == Method::OPTIONS {
        let Some(origin) = matched_origin else {
            return ApiError::forbidden(
                "forbidden_origin",
                "CORS preflight requires an allowlisted Origin header",
            )
            .into_response();
        };
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(resp.headers_mut(), &origin, true);
        attach_security_headers(resp.headers_mut());
        return resp;
    }

    // 3. Constant-time Bearer token authentication on every `/v1/*` route (including SSE).
    let auth_result = extract_bearer_token(req.headers()).and_then(|token| {
        if security.verify_bearer_token(token) {
            Ok(())
        } else {
            Err(ApiError::unauthorized("invalid Bearer token"))
        }
    });
    if let Err(err) = auth_result {
        let mut resp = err.into_response();
        if let Some(ref origin) = matched_origin {
            attach_cors_headers(resp.headers_mut(), origin, false);
        }
        return resp;
    }

    // Guard reads before idempotency buffering as well as streaming uploads.
    let (req, interrupted) = crate::http_drain::guard_upload(req, security.upload_shutdown);

    // 4. Optional `Idempotency-Key` singleflight + replay on mutating POST requests.
    let mut resp =
        if req.method() == Method::POST && req.headers().contains_key(&HEADER_IDEMPOTENCY_KEY) {
            handle_idempotent_post(Arc::clone(&security.idempotency), req, next).await
        } else {
            next.run(req).await
        };

    if interrupted.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        resp = ApiError::from(openo1_runtime::RuntimeError::shutting_down()).into_response();
    }
    attach_security_headers(resp.headers_mut());
    if let Some(ref origin) = matched_origin {
        attach_cors_headers(resp.headers_mut(), origin, false);
    }
    resp
}

// ---------------------------------------------------------------------------
// Bounded, Generation-Stamped, Cancel-Safe Singleflight Idempotency Store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IdempotencyLookupKey {
    path: String,
    key: String,
}

#[derive(Debug, Clone)]
struct CachedIdempotentResponse {
    chat: Option<ChatReceipt>,
    status: StatusCode,
    content_type: Option<HeaderValue>,
    etag: Option<HeaderValue>,
    body: Bytes,
}

impl CachedIdempotentResponse {
    // The HTTP future can disappear while the runtime still owns the disk write.
    // Never hand that operation to a waiter merely because its receipt is unavailable.
    fn unknown_rollback() -> Self {
        Self {
            chat: None,
            status: StatusCode::INTERNAL_SERVER_ERROR,
            content_type: Some(HeaderValue::from_static("application/json")),
            etag: None,
            body: Bytes::from_static(
                br#"{"error":{"code":"work_rollback_outcome_unknown","message":"Rollback outcome unavailable. Inspect the workspace and work records before taking further action."}}"#,
            ),
        }
    }

    fn to_replayed_response(&self) -> Response {
        if let Some(error) = self.chat.as_ref().and_then(ChatReceipt::deletion_error) {
            return error.into_response();
        }
        let mut resp = (self.status, self.body.clone()).into_response();
        if let Some(ref ct) = self.content_type {
            resp.headers_mut().insert(header::CONTENT_TYPE, ct.clone());
        }
        if let Some(ref etag) = self.etag {
            resp.headers_mut().insert(header::ETAG, etag.clone());
        }
        resp.headers_mut().insert(
            HEADER_IDEMPOTENCY_REPLAYED.clone(),
            HeaderValue::from_static("true"),
        );
        resp
    }
}

enum IdempotencySlot {
    InFlight {
        body_hash: String,
        generation: u64,
        chat: Option<ChatReceipt>,
        tx: watch::Sender<Option<CachedIdempotentResponse>>,
    },
    Completed {
        body_hash: String,
        generation: u64,
        expires_at: Instant,
        response: CachedIdempotentResponse,
    },
}

struct IdempotencyInner {
    entries: HashMap<IdempotencyLookupKey, IdempotencySlot>,
    /// Monotonic generation-stamped eviction queue: avoids stale-key leaks and premature eviction.
    order: VecDeque<(u64, Instant, IdempotencyLookupKey)>,
    next_generation: u64,
}

pub struct IdempotencyStore {
    max_entries: usize,
    ttl: Duration,
    inner: StdMutex<IdempotencyInner>,
}

enum ClaimOutcome {
    Leader {
        generation: u64,
    },
    Replay(CachedIdempotentResponse),
    Wait(
        watch::Receiver<Option<CachedIdempotentResponse>>,
        Option<ChatReceipt>,
    ),
    PayloadConflict,
    Full,
}

struct InFlightCleanupGuard {
    store: Arc<IdempotencyStore>,
    key: Option<IdempotencyLookupKey>,
    generation: u64,
    rollback: bool,
}

impl InFlightCleanupGuard {
    fn finish(&mut self, response: Option<CachedIdempotentResponse>) {
        if let Some(key) = self.key.take() {
            self.store.finish(key, self.generation, response);
        }
    }
}

impl Drop for InFlightCleanupGuard {
    fn drop(&mut self) {
        if self.key.is_some() {
            self.finish(
                self.rollback
                    .then(CachedIdempotentResponse::unknown_rollback),
            );
        }
    }
}

impl IdempotencyStore {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            max_entries: max_entries.max(16),
            ttl,
            inner: StdMutex::new(IdempotencyInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                next_generation: 1,
            }),
        }
    }

    fn sweep_expired_locked(inner: &mut IdempotencyInner, now: Instant) {
        while let Some((_, expires_at, _)) = inner.order.front() {
            if *expires_at > now {
                break;
            }
            let Some((queued_gen, _, key)) = inner.order.pop_front() else {
                break;
            };
            let should_remove = matches!(
                inner.entries.get(&key),
                Some(IdempotencySlot::Completed { generation, .. }) if *generation == queued_gen
            );
            if should_remove {
                inner.entries.remove(&key);
            }
        }
    }

    fn make_room_locked(&self, inner: &mut IdempotencyInner) {
        // Never evict a running operation, including one about to publish its receipt.
        while inner.entries.len() >= self.max_entries {
            let Some((queued_gen, _, key)) = inner.order.pop_front() else {
                break;
            };
            let should_remove = matches!(
                inner.entries.get(&key),
                Some(IdempotencySlot::Completed { generation, .. }) if *generation == queued_gen
            );
            if should_remove {
                inner.entries.remove(&key);
            }
        }
        // Compact queue if stale tombstones ever accumulate beyond 4x max_entries.
        if inner.order.len() > self.max_entries.saturating_mul(4) {
            Self::compact_order_locked(inner);
        }
    }

    fn compact_order_locked(inner: &mut IdempotencyInner) {
        let entries = &inner.entries;
        inner.order.retain(|(queued_gen, _, key)| {
            matches!(
                entries.get(key),
                Some(IdempotencySlot::Completed { generation, .. }) if *generation == *queued_gen
            )
        });
    }

    fn claim(
        &self,
        key: &IdempotencyLookupKey,
        body_hash: &str,
        chat: Option<&ChatReceipt>,
    ) -> ClaimOutcome {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        Self::sweep_expired_locked(&mut inner, now);

        if let Some(slot) = inner.entries.get(key) {
            match slot {
                IdempotencySlot::Completed {
                    body_hash: existing_hash,
                    expires_at,
                    response,
                    ..
                } if *expires_at > now => {
                    if existing_hash != body_hash {
                        return ClaimOutcome::PayloadConflict;
                    }
                    return ClaimOutcome::Replay(response.clone());
                }
                IdempotencySlot::InFlight {
                    body_hash: existing_hash,
                    chat,
                    tx,
                    ..
                } => {
                    if existing_hash != body_hash {
                        return ClaimOutcome::PayloadConflict;
                    }
                    return ClaimOutcome::Wait(tx.subscribe(), chat.clone());
                }
                IdempotencySlot::Completed { .. } => {
                    // Expired entry; fall through and replace cleanly with a fresh generation.
                }
            }
        }

        self.make_room_locked(&mut inner);
        if inner.entries.len() >= self.max_entries {
            return ClaimOutcome::Full;
        }
        let generation = inner.next_generation;
        inner.next_generation = inner.next_generation.wrapping_add(1).max(1);
        let (tx, _rx) = watch::channel(None);
        inner.entries.insert(
            key.clone(),
            IdempotencySlot::InFlight {
                body_hash: body_hash.to_string(),
                generation,
                chat: chat.cloned(),
                tx,
            },
        );
        ClaimOutcome::Leader { generation }
    }

    fn finish(
        &self,
        key: IdempotencyLookupKey,
        generation: u64,
        response: Option<CachedIdempotentResponse>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(
            inner.entries.get(&key),
            Some(IdempotencySlot::InFlight { generation: g, .. }) if *g == generation
        ) {
            return;
        }
        let Some(IdempotencySlot::InFlight { tx, body_hash, .. }) = inner.entries.remove(&key)
        else {
            return;
        };
        if let Some(cached) = response.as_ref().filter(|r| !r.status.is_client_error()) {
            let expires_at = Instant::now() + self.ttl;
            inner.entries.insert(
                key.clone(),
                IdempotencySlot::Completed {
                    body_hash,
                    generation,
                    expires_at,
                    response: cached.clone(),
                },
            );
            inner.order.push_back((generation, expires_at, key));
        }
        // Publish to already subscribed followers even if a newer request
        // evicts this cache entry immediately. Wake them outside the mutex.
        drop(inner);
        if let Some(result) = response {
            let _ = tx.send(Some(result));
        }
    }
}

fn extract_idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let mut all = headers.get_all(&HEADER_IDEMPOTENCY_KEY).iter();
    let Some(first) = all.next() else {
        return Err(ApiError::bad_request(
            "invalid_header",
            "missing Idempotency-Key header",
        ));
    };
    if all.next().is_some() {
        return Err(ApiError::bad_request(
            "invalid_header",
            "multiple Idempotency-Key headers are not allowed",
        ));
    }
    let Ok(raw) = first.to_str() else {
        return Err(ApiError::bad_request(
            "invalid_header",
            "Idempotency-Key must be valid ASCII",
        ));
    };
    if raw.is_empty() || raw.len() > 128 || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(ApiError::bad_request(
            "invalid_header",
            "Idempotency-Key must be 1..=128 visible ASCII characters without whitespace",
        ));
    }
    Ok(raw.to_string())
}

fn should_bypass_idempotency_buffering(req: &Request) -> bool {
    // ArtifactStore is content-addressed SHA-256 idempotent across both raw binary
    // (streaming up to 64 MiB) and JSON base64 (up to 44 MiB, including chunked uploads).
    req.uri().path() == "/v1/artifacts"
}

async fn handle_idempotent_post(
    store: Arc<IdempotencyStore>,
    req: Request,
    next: Next,
) -> Response {
    let key = match extract_idempotency_key(req.headers()) {
        Ok(k) => k,
        Err(err) => return err.into_response(),
    };

    // Preserve constant-memory streaming for raw binary or large `POST /v1/artifacts` uploads
    // (the underlying ArtifactStore is already content-addressed SHA-256 idempotent).
    if should_bypass_idempotency_buffering(&req) {
        return next.run(req).await;
    }

    let rollback = req
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| path.as_str() == crate::routes::ROLLBACK_PATH);
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| req.uri().path())
        .to_string();
    let (mut parts, body) = req.into_parts();
    let body_bytes = match axum::body::to_bytes(body, MAX_JSON_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return ApiError::payload_too_large(format!(
                "request body exceeds maximum allowed size ({MAX_JSON_BODY_BYTES} bytes)"
            ))
            .into_response();
        }
    };

    let mut hasher = Sha256::new();
    hasher.update(&body_bytes);
    let body_hash = hasher.finalize_hex();
    let lookup_key = IdempotencyLookupKey { path, key };
    let chat = match ChatReceipt::for_request(&mut parts).await {
        Ok(chat) => chat,
        Err(error) => return error.into_response(),
    };

    loop {
        match store.claim(&lookup_key, &body_hash, chat.as_ref()) {
            ClaimOutcome::Replay(cached) => {
                return cached.to_replayed_response();
            }
            ClaimOutcome::PayloadConflict => {
                return ApiError::conflict(
                    "idempotency_conflict",
                    "Idempotency-Key was already used with a different request payload",
                )
                .into_response();
            }
            ClaimOutcome::Wait(mut rx, _) if rollback => {
                // This request will never dispatch. Do not pin a second copy of
                // the request or the downstream service while another client writes.
                drop((body_bytes, parts, next));
                let _ = rx.changed().await;
                return rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(CachedIdempotentResponse::unknown_rollback)
                    .to_replayed_response();
            }
            ClaimOutcome::Wait(mut rx, owner) => {
                loop {
                    if let Some(cached) = rx.borrow().clone() {
                        return cached.to_replayed_response();
                    }
                    if rx.changed().await.is_err() {
                        // Re-check final value in case leader sent and dropped tx simultaneously.
                        if let Some(cached) = rx.borrow().clone() {
                            return cached.to_replayed_response();
                        }
                        // A deleted chat must never transfer its old submission
                        // to a waiter, even if the same ID was recreated.
                        if let Some(error) = owner.as_ref().and_then(ChatReceipt::deletion_error) {
                            return error.into_response();
                        }
                        // Leader aborted/failed without caching; retry claiming leadership.
                        break;
                    }
                }
            }
            ClaimOutcome::Full => {
                return ApiError::too_many_requests(
                    "idempotency_busy",
                    "all idempotency slots are in use",
                )
                .into_response();
            }
            ClaimOutcome::Leader { generation } => {
                let mut guard = InFlightCleanupGuard {
                    store,
                    key: Some(lookup_key),
                    generation,
                    rollback,
                };
                let rebuilt_req = Request::from_parts(parts, Body::from(body_bytes));
                let response = next.run(rebuilt_req).await;

                if !response.status().is_success() && !rollback {
                    // Ordinary POST failures retain the existing retry behavior.
                    return response;
                }
                if response.status().is_client_error() {
                    // A rejected rollback never reached disk. Concurrent callers
                    // share the refusal, but a later request can be evaluated anew.
                    guard.rollback = false;
                }
                let (resp_parts, resp_body) = response.into_parts();
                let too_large_to_cache = resp_parts
                    .headers
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<usize>().ok())
                    .is_some_and(|len| len > MAX_IDEMPOTENCY_RESPONSE_BYTES);
                // Axum JSON has an exact size. Do not consume an unbounded
                // response just to discover that it cannot be replayed.
                if too_large_to_cache
                    || (rollback
                        && resp_body
                            .size_hint()
                            .upper()
                            .is_none_or(|size| size > MAX_IDEMPOTENCY_RESPONSE_BYTES as u64))
                {
                    return Response::from_parts(resp_parts, resp_body);
                }

                let Ok(resp_bytes) =
                    axum::body::to_bytes(resp_body, MAX_IDEMPOTENCY_RESPONSE_BYTES).await
                else {
                    return ApiError::internal("failed to buffer response body").into_response();
                };

                let cached = CachedIdempotentResponse {
                    chat: chat.clone(),
                    status: resp_parts.status,
                    content_type: resp_parts.headers.get(header::CONTENT_TYPE).cloned(),
                    etag: resp_parts.headers.get(header::ETAG).cloned(),
                    body: resp_bytes.clone(),
                };
                guard.finish(Some(cached));
                if let Some(error) = chat.as_ref().and_then(ChatReceipt::deletion_error) {
                    return error.into_response();
                }

                return Response::from_parts(resp_parts, Body::from(resp_bytes));
            }
        }
    }
}

#[cfg(test)]
mod idempotency_tests;
