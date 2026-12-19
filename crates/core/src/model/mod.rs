pub mod chat_completions;
pub mod mock;
pub mod responses;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use openo1_protocol::ImageDetail;
pub use openo1_protocol::ProviderDialect;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
use openo1_tools::ApplyPatchMode;
use openo1_tools::ToolSpec;
use reqwest::Certificate;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub use chat_completions::ChatCompletionsClient;
pub use mock::ScriptedMockModelClient;
pub use responses::ResponsesApiClient;

/// Number of most recent conversation/step turns for which `ContentItem::ImageArtifact`
/// items are base64-encoded into vision model inputs. Older turns automatically downgrade
/// to compact text handles to prevent vision token explosion (PRD §2.4).
pub const RECENT_IMAGE_TURNS: usize = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WireApi {
    #[default]
    Responses,
    ChatCompletions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedArtifact {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

/// Pluggable lazy loader used by model wire adapters to read raw bytes for
/// `ContentItem::ImageArtifact` handles from `openo1-storage`'s `ArtifactStore`.
pub trait ArtifactLoader: Send + Sync {
    fn load_artifact(&self, artifact_id: &str) -> Option<LoadedArtifact>;
}

#[derive(Clone)]
pub struct ProviderConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub wire_api: WireApi,
    pub dialect: ProviderDialect,
    pub supports_vision: bool,
    /// Whether the upstream endpoint natively accepts multimodal image arrays directly inside
    /// `role: "tool"` messages. Defaults to `false` (paired `role: "user"` observation frame).
    pub supports_tool_role_images: bool,
    pub artifact_loader: Option<Arc<dyn ArtifactLoader>>,
    pub extra_headers: BTreeMap<String, String>,
    pub request_timeout: Duration,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &if self.api_key.is_empty() { "" } else { "***" })
            .field("model", &self.model)
            .field("wire_api", &self.wire_api)
            .field("dialect", &self.dialect)
            .field("supports_vision", &self.supports_vision)
            .field("supports_tool_role_images", &self.supports_tool_role_images)
            .field("artifact_loader", &self.artifact_loader.is_some())
            .field("extra_headers_count", &self.extra_headers.len())
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl ProviderConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        wire_api: WireApi,
    ) -> Self {
        let base_url = base_url.into();
        let model = model.into();
        let dialect = infer_provider_dialect(wire_api, &base_url, &model);
        Self {
            base_url,
            api_key: api_key.into(),
            model,
            wire_api,
            dialect,
            supports_vision: false,
            supports_tool_role_images: false,
            artifact_loader: None,
            extra_headers: BTreeMap::new(),
            request_timeout: Duration::from_secs(120),
        }
    }

    pub fn with_dialect(mut self, dialect: ProviderDialect) -> Self {
        self.dialect = dialect;
        self.wire_api = match dialect {
            ProviderDialect::OpenAiResponses => WireApi::Responses,
            ProviderDialect::DeepSeek | ProviderDialect::OpenAiCompatible => {
                WireApi::ChatCompletions
            }
        };
        self
    }

    pub fn with_vision(mut self, supports_vision: bool) -> Self {
        self.supports_vision = supports_vision;
        self
    }

    pub fn with_tool_role_images(mut self, supports_tool_role_images: bool) -> Self {
        self.supports_tool_role_images = supports_tool_role_images;
        self
    }

    pub fn with_artifact_loader(mut self, loader: Arc<dyn ArtifactLoader>) -> Self {
        self.artifact_loader = Some(loader);
        self
    }
}

pub fn infer_provider_dialect(wire_api: WireApi, base_url: &str, model: &str) -> ProviderDialect {
    if wire_api == WireApi::Responses {
        return ProviderDialect::OpenAiResponses;
    }
    let url_lower = base_url.to_ascii_lowercase();
    let model_lower = model.to_ascii_lowercase();
    if url_lower.contains("deepseek") || model_lower.starts_with("deepseek") {
        ProviderDialect::DeepSeek
    } else {
        ProviderDialect::OpenAiCompatible
    }
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub model: String,
    pub instructions: String,
    pub input: Vec<ResponseItem>,
    pub tools: Vec<ToolSpec>,
    pub parallel_tool_calls: bool,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
}

impl ModelRequest {
    pub fn new(
        model: impl Into<String>,
        instructions: impl Into<String>,
        input: Vec<ResponseItem>,
        tools: Vec<ToolSpec>,
    ) -> Self {
        Self {
            model: model.into(),
            instructions: instructions.into(),
            input,
            tools,
            parallel_tool_calls: true,
            max_output_tokens: None,
            reasoning_effort: None,
            temperature: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModelResponse {
    pub items: Vec<ResponseItem>,
    pub usage: TokenUsage,
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("api error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("stream parse error: {0}")]
    Parse(String),
    #[error("request cancelled")]
    Cancelled,
}

pub type DeltaCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Receiving headers does not guarantee that a provider will finish the body.
/// Keep the same cancellation priority for JSON, error text and SSE chunks.
async fn model_io<T>(
    cancel: &CancellationToken,
    operation: impl Future<Output = T>,
) -> Result<T, ModelError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ModelError::Cancelled),
        result = operation => Ok(result),
    }
}

#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn generate(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError>;

    async fn generate_with_reasoning(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        _on_reasoning_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.generate(req, on_delta, cancel).await
    }

    fn preferred_apply_patch_mode(&self) -> ApplyPatchMode {
        ApplyPatchMode::Freeform
    }
}

/// Byte-level SSE line framer that splits raw bytes on `b'\n'` BEFORE decoding UTF-8,
/// preventing multi-byte UTF-8 (CJK / emoji) corruption across arbitrary HTTP chunk boundaries.
/// Uses a sliding read cursor with amortized O(1) compaction.
#[derive(Debug, Default)]
pub(crate) struct SseByteLineDecoder {
    buf: Vec<u8>,
    read_pos: usize,
}

impl SseByteLineDecoder {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
            read_pos: 0,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }
    }

    pub(crate) fn next_line(&mut self) -> Option<String> {
        let slice = &self.buf[self.read_pos..];
        let rel_nl = slice.iter().position(|&b| b == b'\n')?;
        let line_end = self.read_pos + rel_nl;
        let raw_line = &self.buf[self.read_pos..line_end];
        let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let decoded = decode_utf8_line(trimmed);

        self.read_pos = line_end + 1;
        if self.read_pos == self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 8192 && self.read_pos * 2 >= self.buf.len() {
            self.buf.drain(..self.read_pos);
            self.read_pos = 0;
        }

        Some(decoded)
    }

    pub(crate) fn finish(&mut self) -> Option<String> {
        if self.read_pos >= self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
            return None;
        }
        let raw_line = &self.buf[self.read_pos..];
        let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let decoded = decode_utf8_line(trimmed);
        self.buf.clear();
        self.read_pos = 0;
        Some(decoded)
    }
}

fn decode_utf8_line(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Assigns a monotonic exchange-turn index to every item in `items` in O(N) time.
/// A new turn starts on each `Role::User` message (after index 0) and on each new
/// model step that begins after a tool-output batch. This ensures both multi-turn Chat
/// and multi-step Browser/Computer-Use loops keep only the most recent `RECENT_IMAGE_TURNS`
/// screenshots encoded as vision payloads.
pub(crate) fn compute_item_turns(items: &[ResponseItem]) -> (Vec<usize>, usize) {
    let mut turns = Vec::with_capacity(items.len());
    let mut current_turn = 0usize;
    let mut saw_tool_output_in_turn = false;

    for (idx, item) in items.iter().enumerate() {
        match item {
            ResponseItem::Message {
                role: Role::User, ..
            } => {
                if idx > 0 {
                    current_turn += 1;
                }
                saw_tool_output_in_turn = false;
            }
            ResponseItem::Reasoning { .. }
            | ResponseItem::Message {
                role: Role::Assistant,
                ..
            }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. } => {
                if saw_tool_output_in_turn {
                    current_turn += 1;
                    saw_tool_output_in_turn = false;
                }
            }
            ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. } => {
                saw_tool_output_in_turn = true;
            }
            ResponseItem::Message {
                role: Role::System | Role::Developer,
                ..
            } => {}
        }
        turns.push(current_turn);
    }

    (turns, current_turn)
}

pub(crate) fn is_recent_image_turn(turn: usize, max_turn: usize) -> bool {
    let min_keep_turn = max_turn.saturating_sub(RECENT_IMAGE_TURNS.saturating_sub(1));
    turn >= min_keep_turn
}

pub(crate) fn encode_image_data_url(
    loader: Option<&dyn ArtifactLoader>,
    artifact_id: &str,
    fallback_mime: &str,
) -> Option<String> {
    let loaded = loader?.load_artifact(artifact_id)?;
    if loaded.bytes.is_empty() {
        return None;
    }
    let mime = if loaded.mime_type.trim().is_empty() {
        if fallback_mime.trim().is_empty() {
            "image/png"
        } else {
            fallback_mime
        }
    } else {
        loaded.mime_type.as_str()
    };
    let encoded = BASE64_STANDARD.encode(&loaded.bytes);
    let mut data_url = String::with_capacity(5 + mime.len() + 8 + encoded.len());
    data_url.push_str("data:");
    data_url.push_str(mime);
    data_url.push_str(";base64,");
    data_url.push_str(&encoded);
    Some(data_url)
}

pub(crate) fn image_detail_str(detail: Option<ImageDetail>) -> &'static str {
    match detail.unwrap_or_default() {
        ImageDetail::Auto => "auto",
        ImageDetail::Low => "low",
        ImageDetail::High => "high",
    }
}

pub(crate) fn format_image_placeholder(
    artifact_id: &str,
    mime_type: &str,
    width: Option<u32>,
    height: Option<u32>,
    omitted_as_old_turn: bool,
) -> String {
    let dims = match (width, height) {
        (Some(w), Some(h)) => format!(" {w}x{h}"),
        _ => String::new(),
    };
    if omitted_as_old_turn {
        format!("[ImageArtifact omitted (older turn): id={artifact_id} mime={mime_type}{dims}]")
    } else {
        format!("[ImageArtifact: id={artifact_id} mime={mime_type}{dims}]")
    }
}

pub fn build_http_client(base_url: &str, timeout: Duration) -> Result<reqwest::Client, ModelError> {
    let mut builder = reqwest::Client::builder().timeout(timeout);
    if is_loopback_url(base_url) {
        builder = builder.no_proxy();
    }
    if let Ok(cert_path) = std::env::var("SSL_CERT_FILE")
        && !cert_path.trim().is_empty()
        && let Ok(pem_text) = fs::read_to_string(&cert_path)
    {
        for cert_pem in split_pem_certs(&pem_text) {
            if let Ok(cert) = Certificate::from_pem(cert_pem.as_bytes()) {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    Ok(builder.build()?)
}

fn is_loopback_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(&lower);
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|h| h.trim_start_matches('['))
            .unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn split_pem_certs(pem_bundle: &str) -> Vec<String> {
    let mut certs = Vec::new();
    let mut current = String::new();
    let mut in_cert = false;
    for line in pem_bundle.lines() {
        if line.contains("-----BEGIN CERTIFICATE-----") {
            in_cert = true;
            current.clear();
        }
        if in_cert {
            current.push_str(line);
            current.push('\n');
        }
        if line.contains("-----END CERTIFICATE-----") && in_cert {
            in_cert = false;
            certs.push(std::mem::take(&mut current));
        }
    }
    certs
}

pub fn create_client(config: ProviderConfig) -> Result<Arc<dyn ModelClient>, ModelError> {
    match (config.dialect, config.wire_api) {
        (ProviderDialect::OpenAiResponses, _)
        | (ProviderDialect::OpenAiCompatible, WireApi::Responses) => {
            Ok(Arc::new(ResponsesApiClient::new(config)?))
        }
        (ProviderDialect::DeepSeek, _)
        | (ProviderDialect::OpenAiCompatible, WireApi::ChatCompletions) => {
            Ok(Arc::new(ChatCompletionsClient::new(config)?))
        }
    }
}

#[cfg(test)]
mod io_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_in_flight_interrupts_body_reads() {
        let stop = CancellationToken::new();
        let (started, reading) = tokio::sync::oneshot::channel();
        let body = async move {
            started.send(()).unwrap();
            std::future::pending::<String>().await
        };
        let cancel = async {
            reading.await.unwrap();
            stop.cancel();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(model_io(&stop, body), cancel)
        })
        .await
        .expect("stalled provider blocked cancellation");
        assert!(matches!(result, Err(ModelError::Cancelled)));
    }

    #[tokio::test]
    async fn already_cancelled_beats_ready_body_and_normal_io_is_unchanged() {
        let stop = CancellationToken::new();
        assert_eq!(
            model_io(&stop, async { "response" }).await.unwrap(),
            "response"
        );
        stop.cancel();
        let result = model_io(&stop, async { "stale response" }).await;
        assert!(matches!(result, Err(ModelError::Cancelled)));
    }
}
