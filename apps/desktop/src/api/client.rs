//! Blocking HTTP/1.1 client for the local daemon.
//!
//! Rune ships no HTTP stack and no async runtime; `rune::task` runs blocking
//! closures on std threads, so the transport is deliberately synchronous and
//! self-contained. Redirects are disabled: the daemon is loopback-only and a
//! redirect must never carry the bearer token to another host.

use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq_proto::http::{HeaderMap, HeaderValue, Request};

use crate::api::dto::{ErrorEnvelope, UpdateChat, UpdateMemoryPatch, UpdateProject};
use crate::api::error::ApiError;
use crate::api::event_io::{self, StreamStop};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
// Keep the ureq 2 into_string() ceiling but distinguish oversize GETs
// from a broken transport. Writes still have their own receipt semantics.
pub(crate) const JSON_GET_LIMIT: u64 = 10 * 1024 * 1024;
const EVENT_EPOCH_HEADER: &str = "X-OpenO1-Event-Epoch";

fn valid_event_epoch(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn response_epoch(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all(EVENT_EPOCH_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let epoch = value.to_str().ok().filter(|value| valid_event_epoch(value));
    match (epoch, values.next()) {
        (Some(epoch), None) => Ok(Some(epoch.to_owned())),
        _ => Err(ApiError::Decode("事件流启动标识无效".into())),
    }
}

/// A live `GET /v1/events` body.
pub struct EventStream {
    pub reader: Box<dyn Read + Send + Sync + 'static>,
    pub epoch: Option<String>,
}

impl EventStream {
    /// Keep HTTP error envelopes available to the client, but do not echo
    /// untrusted response bodies or reflected credentials into a UI notice.
    pub(crate) fn connection_error(error: &ApiError) -> String {
        match error.status() {
            Some(status) => format!("事件流连接失败（HTTP {status}）"),
            None => error.user_message(),
        }
    }
}

/// Keep the merge-patch opt-in limited to DTOs with omission-aware serializers.
/// A generic JSON object or a legacy struct may include destructive nulls.
pub(crate) trait MergePatchBody: Serialize {}

impl MergePatchBody for UpdateProject {}
impl MergePatchBody for UpdateChat {}
impl MergePatchBody for UpdateMemoryPatch {}

#[derive(Clone)]
pub struct Client {
    agent: ureq::Agent,
    base: String,
    auth: String,
}

/// Never renders the bearer token.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("auth", &"<redacted>")
            .finish()
    }
}

impl Client {
    pub fn new(base_url: String, token: String) -> Self {
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .try_proxy_from_env(false)
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(READ_TIMEOUT)
            .build();
        Self {
            agent,
            base: base_url.trim_end_matches('/').to_string(),
            auth: format!("Bearer {token}"),
        }
    }

    /// Daemon startup generates a fresh token even when a port is reused.
    /// Do not transfer a pending recovery target to a different process.
    pub fn same_daemon(&self, other: &Client) -> bool {
        self.base == other.base && self.auth == other.auth
    }

    pub fn matches_endpoint(&self, endpoint: &crate::api::Endpoint) -> bool {
        self.base == endpoint.base_url
            && self.auth.strip_prefix("Bearer ") == Some(endpoint.token.as_str())
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> String {
        let mut s = String::with_capacity(self.base.len() + path.len() + 48);
        s.push_str(&self.base);
        s.push_str(path);
        for (i, (k, v)) in query.iter().enumerate() {
            s.push(if i == 0 { '?' } else { '&' });
            push_encoded(&mut s, k);
            s.push('=');
            push_encoded(&mut s, v);
        }
        s
    }

    fn req(&self, method: &str, path: &str, query: &[(&str, String)]) -> ureq::Request {
        let url = self.url(path, query);
        self.agent
            .request(method, &url)
            .set("Authorization", &self.auth)
            .set("Accept", "application/json")
    }

    pub fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let resp = self.req("GET", path, query).call().map_err(map_error)?;
        let status = resp.status();
        let bytes = read_limited(resp, JSON_GET_LIMIT)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::Decode(format!("{e}（HTTP {status}，{} 字节）", bytes.len())))
    }

    /// Raw bytes (artifact download).
    pub fn get_bytes(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<u8>, ApiError> {
        match self.req("GET", path, query).call() {
            Ok(resp) => {
                let mut buf = Vec::new();
                resp.into_reader()
                    .read_to_end(&mut buf)
                    .map_err(|e| ApiError::Transport(format!("读取响应失败：{e}")))?;
                Ok(buf)
            }
            Err(e) => Err(map_error(e)),
        }
    }

    /// Read a binary response only up to `max_bytes`, rejecting an oversized
    /// declared length before allocation and enforcing the same cap while
    /// streaming responses with no trustworthy Content-Length.
    pub fn get_bytes_limited(
        &self,
        path: &str,
        query: &[(&str, String)],
        max_bytes: u64,
    ) -> Result<Vec<u8>, ApiError> {
        let resp = self.req("GET", path, query).call().map_err(map_error)?;
        read_limited(resp, max_bytes)
    }

    pub fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &B,
        idem: Option<&str>,
    ) -> Result<T, ApiError> {
        let text = encode_body(body)?;
        let mut req = self
            .req("POST", path, query)
            .set("Content-Type", "application/json");
        if let Some(k) = idem {
            req = req.set("Idempotency-Key", k);
        }
        finish_json(req.send_string(&text))
    }

    /// POST without a body (endpoints whose payload is optional).
    pub fn post_empty<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        idem: Option<&str>,
    ) -> Result<T, ApiError> {
        let mut req = self.req("POST", path, query);
        if let Some(k) = idem {
            req = req.set("Idempotency-Key", k);
        }
        finish_json(req.call())
    }

    /// POST that may answer `204 No Content`.
    pub fn post_no_content(
        &self,
        path: &str,
        query: &[(&str, String)],
        idem: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut req = self.req("POST", path, query);
        if let Some(k) = idem {
            req = req.set("Idempotency-Key", k);
        }
        match req.call() {
            Ok(_) => Ok(()),
            Err(e) => Err(map_error(e)),
        }
    }

    pub fn put_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &B,
    ) -> Result<T, ApiError> {
        let text = encode_body(body)?;
        let req = self
            .req("PUT", path, query)
            .set("Content-Type", "application/json");
        finish_json(req.send_string(&text))
    }

    pub fn patch_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &B,
    ) -> Result<T, ApiError> {
        self.send_patch(path, query, body, "application/json")
    }

    /// Use only with PATCH DTOs that omit untouched fields. Explicit nulls clear values.
    pub(crate) fn merge_patch_json<B: MergePatchBody, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &B,
    ) -> Result<T, ApiError> {
        self.send_patch(path, query, body, "application/merge-patch+json")
    }

    fn send_patch<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &B,
        content_type: &str,
    ) -> Result<T, ApiError> {
        let text = encode_body(body)?;
        let req = self
            .req("PATCH", path, query)
            .set("Content-Type", content_type);
        finish_json(req.send_string(&text))
    }

    pub fn delete<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        finish_json(self.req("DELETE", path, query).call())
    }

    /// Raw binary artifact upload streamed from disk (API §5.1, ≤64 MiB).
    ///
    /// An explicit `Content-Length` keeps ureq from switching to chunked
    /// encoding, so the file is streamed without being buffered in memory.
    pub fn upload_file<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        mime: &str,
        file: &Path,
        max_len: u64,
    ) -> Result<T, ApiError> {
        let handle = File::open(file)
            .map_err(|e| ApiError::Invalid(format!("无法打开 {}：{e}", file.display())))?;
        let meta = handle.metadata().map_err(|e| ApiError::Invalid(format!("无法检查上传文件：{e}")))?;
        let len = meta.len();
        if !meta.is_file() || len > max_len {
            return Err(ApiError::Invalid("请上传不超过 64 MiB 的普通文件".into()));
        }
        let req = self
            .req("POST", path, query)
            .set("Content-Type", mime)
            .set("X-Artifact-Encoding", "raw")
            .set("Content-Length", &len.to_string());
        finish_json(req.send(handle.take(len)))
    }

    pub fn upload_bytes<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        mime: &str,
        bytes: &[u8],
    ) -> Result<T, ApiError> {
        let req = self
            .req("POST", path, query)
            .set("Content-Type", mime)
            .set("X-Artifact-Encoding", "raw")
            .set("Content-Length", &bytes.len().to_string());
        finish_json(req.send_bytes(bytes))
    }

    /// Stream an artifact directly to disk without buffering the full payload in memory.
    pub fn download_to_file(
        &self,
        path: &str,
        query: &[(&str, String)],
        dest: &Path,
        max_len: u64,
    ) -> Result<u64, ApiError> {
        let resp = match self.req("GET", path, query).call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                return Err(map_status_error(status, body));
            }
            Err(ureq::Error::Transport(t)) => return Err(ApiError::Transport(t.to_string())),
        };
        if let Some(declared) = resp.header("Content-Length").and_then(|s| s.parse::<u64>().ok())
            && declared > max_len
        {
            return Err(ApiError::Invalid("文件超过允许的下载上限".into()));
        }
        let mut name = dest
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_default();
        static DOWNLOAD_SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = DOWNLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        name.push(format!(".o1dl-{}-{seq}.tmp", std::process::id()));
        let temp = dest.with_file_name(name);
        let mut out = File::create(&temp)
            .map_err(|e| ApiError::Invalid(format!("无法创建目标文件：{e}")))?;
        let mut reader = resp.into_reader().take(max_len.saturating_add(1));
        let copied = std::io::copy(&mut reader, &mut out);
        drop(out);
        match copied {
            Ok(n) if n <= max_len => {
                std::fs::rename(&temp, dest).map_err(|e| {
                    let _ = std::fs::remove_file(&temp);
                    ApiError::Invalid(format!("无法保存文件：{e}"))
                })?;
                Ok(n)
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&temp);
                Err(ApiError::Invalid("文件超过允许的下载上限".into()))
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                Err(ApiError::Transport(format!("下载中断：{e}")))
            }
        }
    }

    /// Use the same applied cursor for both resume forms (API §10.1). A first
    /// connection must omit both: an explicit zero requests a history replay.
    pub(crate) fn open_events(
        &self,
        last_event_id: Option<u64>,
        cursor_epoch: Option<&str>,
        stop: &Arc<StreamStop>,
    ) -> Result<EventStream, ApiError> {
        let mut query = vec![
            ("work_state_events", "true".to_owned()),
            ("work_progress_events", "true".to_owned()),
            ("work_swarm_events", "true".to_owned()),
        ];
        if let Some(seq) = last_event_id {
            query.push(("since_seq", seq.to_string()));
        }
        let url = self.url("/v1/events", &query);
        let mut auth = HeaderValue::from_str(&self.auth)
            .map_err(|_| ApiError::Invalid("事件流授权头无效".into()))?;
        auth.set_sensitive(true);
        let mut req = Request::get(url)
            .header("Authorization", auth)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache");
        if let Some(seq) = last_event_id {
            req = req.header("Last-Event-ID", seq);
            if let Some(epoch) = cursor_epoch {
                if !valid_event_epoch(epoch) {
                    return Err(ApiError::Invalid("事件游标启动标识无效".into()));
                }
                req = req.header(EVENT_EPOCH_HEADER, epoch);
            }
        }
        let req = req.body(()).map_err(|_| ApiError::Invalid("事件流请求无效".into()))?;
        let resp = event_io::open(req, stop).map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidInput => ApiError::Invalid("事件流地址或请求无效".into()),
            std::io::ErrorKind::InvalidData => ApiError::Decode("事件流 HTTP 响应无效".into()),
            _ => ApiError::Transport("事件流连接失败".into()),
        })?;
        let status = resp.status().as_u16();
        if status != 200 {
            let body = event_io::read_error_body(resp.into_body());
            return Err(if status >= 400 {
                map_status_error(status, body)
            } else {
                ApiError::Http { status, body }
            });
        }
        Ok(EventStream {
            epoch: response_epoch(resp.headers())?,
            reader: resp.into_body(),
        })
    }
}

/// Visible-ASCII idempotency key for one user operation (API §2.4).
///
/// The caller keeps the key and reuses it — with an identical body — for any
/// safe retry of the same operation.
pub fn idempotency_key() -> String {
    // Two windows may have equal local operation counters and two desktop
    // processes may start in the same millisecond. Neither is a key namespace.
    static INSTANCE: LazyLock<u64> =
        LazyLock::new(|| RandomState::new().hash_one(std::process::id()));
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("o1desk-{:016x}-{serial:x}", *INSTANCE)
}

fn encode_body<B: Serialize>(body: &B) -> Result<String, ApiError> {
    serde_json::to_string(body).map_err(|e| ApiError::Invalid(format!("请求体序列化失败：{e}")))
}

fn read_limited(resp: ureq::Response, limit: u64) -> Result<Vec<u8>, ApiError> {
    let declared = resp.header("Content-Length")
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| ApiError::Decode("响应的 Content-Length 无效".into()))?;
    if declared.is_some_and(|n| n > limit) {
        return Err(ApiError::ResponseTooLarge { limit });
    }
    let mut reader = resp.into_reader();
    // Never allocate a large buffer on a declaration alone. Probe the extra
    // byte separately so an exact-size result cannot double the allocation.
    let mut bytes = Vec::with_capacity(declared.unwrap_or(0).min(64 * 1024) as usize);
    let read_error = |e| ApiError::Transport(format!("读取响应失败：{e}"));
    reader.by_ref().take(limit).read_to_end(&mut bytes).map_err(read_error)?;
    if bytes.len() as u64 == limit && reader.read(&mut [0]).map_err(read_error)? != 0 {
        return Err(ApiError::ResponseTooLarge { limit });
    }
    Ok(bytes)
}

fn finish_json<T: DeserializeOwned>(
    res: Result<ureq::Response, ureq::Error>,
) -> Result<T, ApiError> {
    match res {
        Ok(resp) => {
            let status = resp.status();
            let text = resp
                .into_string()
                .map_err(|e| ApiError::Transport(format!("读取响应失败：{e}")))?;
            serde_json::from_str(&text)
                .map_err(|e| ApiError::Decode(format!("{e}（HTTP {status}，{} 字节）", text.len())))
        }
        Err(e) => Err(map_error(e)),
    }
}

fn map_error(err: ureq::Error) -> ApiError {
    match err {
        ureq::Error::Status(status, resp) => {
            map_status_error(status, resp.into_string().unwrap_or_default())
        }
        ureq::Error::Transport(t) => ApiError::Transport(t.to_string()),
    }
}

fn map_status_error(status: u16, body: String) -> ApiError {
    match serde_json::from_str::<ErrorEnvelope>(&body) {
        Ok(env) => ApiError::Api {
            status,
            code: env.error.code,
            message: env.error.message,
            details: env.error.details,
        },
        Err(_) => ApiError::Http { status, body },
    }
}

/// Percent-encode a query component (unreserved set kept verbatim).
fn push_encoded(out: &mut String, value: &str) {
    for b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_limits_reject_declared_and_unframed_excess_but_accept_the_exact_limit() {
        for (headers, body, excess) in [
            ("Content-Length: 5\r\n", "", true),
            ("Content-Length: 4\r\n", "four", false),
            ("", "four!", true),
            ("", "four", false),
            ("Transfer-Encoding: chunked\r\n", "4\r\nfour\r\n1\r\n!\r\n0\r\n\r\n", true),
        ] {
            let raw = format!("HTTP/1.1 200 OK\r\n{headers}\r\n{body}");
            let result = read_limited(raw.parse().unwrap(), 4);
            if excess {
                assert!(matches!(result, Err(ApiError::ResponseTooLarge { limit: 4 })));
                assert!(!result.unwrap_err().is_retryable());
            } else {
                assert_eq!(result.unwrap(), b"four");
            }
        }
    }

    #[test]
    fn independent_windows_do_not_reuse_operation_keys() {
        let first = idempotency_key();
        let second = std::thread::spawn(idempotency_key).join().unwrap();
        assert_ne!(first, second);
        for key in [first, second] {
            assert!((1..=128).contains(&key.len()));
            assert!(key.bytes().all(|b| b.is_ascii_graphic()));
        }
    }

    #[test]
    fn event_epoch_is_optional_but_invalid_or_repeated_values_fail_closed() {
        let parse = |headers: &str| {
            let raw = format!("HTTP/1.1 200 OK\r\n{headers}\r\n");
            let (_, response) = ureq_proto::parser::try_parse_response::<16>(raw.as_bytes())
                .unwrap().unwrap();
            response_epoch(response.headers())
        };
        assert_eq!(parse("").unwrap(), None);
        let valid = "X-OpenO1-Event-Epoch: run_42-B\r\n";
        assert_eq!(parse(valid).unwrap().as_deref(), Some("run_42-B"));
        assert!(parse(&valid.repeat(2)).is_err());
        assert!(parse("x-openo1-event-epoch: x, y\r\n").is_err());
        assert!(parse("X-OpenO1-Event-Epoch: 非ASCII\r\n").is_err());
        assert!(!valid_event_epoch(&"x".repeat(65)));
        assert!(!valid_event_epoch("含有非 ASCII"));
    }
}
