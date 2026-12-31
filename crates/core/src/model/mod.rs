pub mod chat_completions;
pub mod mock;
pub mod responses;

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use openo1_protocol::AuthMode;
use openo1_protocol::ImageDetail;
use openo1_protocol::OutputTokenField;
pub use openo1_protocol::ProviderDialect;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ReasoningReplayMode;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TemperaturePolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::normalize_provider_base_url;
use openo1_protocol::reasoning::SamplingDefaults;
use openo1_protocol::reasoning::SamplingParams;
use openo1_tools::ApplyPatchMode;
use openo1_tools::ToolSpec;
use reqwest::Certificate;
use serde_json::Value;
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
    pub auth_mode: AuthMode,
    pub reasoning_replay_mode: ReasoningReplayMode,
    pub temperature_policy: TemperaturePolicy,
    pub output_token_field: OutputTokenField,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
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
            .field("auth_mode", &self.auth_mode)
            .field("reasoning_replay_mode", &self.reasoning_replay_mode)
            .field("temperature_policy", &self.temperature_policy)
            .field("output_token_field", &self.output_token_field)
            .field("supports_vision", &self.supports_vision)
            .field("supports_reasoning", &self.supports_reasoning)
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
        let base_url = normalize_provider_base_url(&base_url.into());
        let model = model.into();
        let dialect = infer_provider_dialect(wire_api, &base_url, &model);
        Self {
            base_url,
            api_key: api_key.into(),
            model,
            wire_api,
            dialect,
            auth_mode: AuthMode::Bearer,
            reasoning_replay_mode: ReasoningReplayMode::Auto,
            temperature_policy: TemperaturePolicy::Auto,
            output_token_field: OutputTokenField::Auto,
            supports_vision: false,
            supports_reasoning: true,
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

    fn capabilities(&self, model: &str) -> openo1_protocol::ModelCapabilities {
        openo1_protocol::ModelCapabilities::for_model(
            self.dialect,
            &self.base_url,
            model,
            self.supports_reasoning,
        )
        .with_overrides(self.temperature_policy, self.output_token_field)
    }

    fn post_model(
        &self,
        client: &reqwest::Client,
        mut endpoint: String,
        session_scope: Option<&str>,
        body: &Value,
    ) -> reqwest::RequestBuilder {
        let custom = |name: &str| {
            self.extra_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case(name))
        };
        let key = self.api_key.trim();
        if self.auth_mode == AuthMode::QueryParam
            && !key.is_empty()
            && let Ok(mut parsed) = reqwest::Url::parse(&endpoint)
        {
            let param_name = if parsed.host_str() == Some("generativelanguage.googleapis.com") {
                "key"
            } else {
                "api_key"
            };
            let already_has = parsed
                .query_pairs()
                .any(|(k, _)| k.eq_ignore_ascii_case(param_name) || k.eq_ignore_ascii_case("key"));
            if !already_has {
                parsed.query_pairs_mut().append_pair(param_name, key);
                endpoint = parsed.into();
            }
        }
        let mut builder = client.post(endpoint).json(body);
        if !key.is_empty() {
            match self.auth_mode {
                AuthMode::Bearer if !custom("authorization") => {
                    builder = builder.bearer_auth(key);
                }
                AuthMode::XApiKey if !custom("x-api-key") => {
                    builder = builder.header("x-api-key", key);
                }
                AuthMode::ApiKeyHeader if !custom("api-key") => {
                    builder = builder.header("api-key", key);
                }
                AuthMode::Bearer
                | AuthMode::XApiKey
                | AuthMode::ApiKeyHeader
                | AuthMode::QueryParam
                | AuthMode::None => {}
            }
        }
        for (k, v) in &self.extra_headers {
            builder = builder.header(k, v);
        }
        if is_opencode_go(&self.base_url) {
            if !custom("user-agent") {
                builder = builder.header(
                    reqwest::header::USER_AGENT,
                    concat!("OpenO1/", env!("CARGO_PKG_VERSION")),
                );
            }
            if !custom("x-opencode-session") {
                // Only a digest of the opaque local scope leaves the process.
                // Standalone requests (e.g. a connection check) get fresh IDs.
                let id = match session_scope.filter(|scope| !scope.is_empty()) {
                    Some(scope) => openo1_tools::sha256_hex(scope.as_bytes()),
                    None => uuid::Uuid::new_v4().simple().to_string(),
                };
                builder = builder.header("x-opencode-session", format!("ses_{}", &id[..32]));
            }
        }
        builder
    }

    fn apply_generation_params(&self, req: &ModelRequest, body: &mut serde_json::Value) {
        let caps = self.capabilities(&req.model);
        if let Some(effort) = caps.normalize(req.reasoning_effort) {
            if self.dialect == ProviderDialect::OpenAiResponses {
                body["reasoning"] = serde_json::json!({ "effort": effort.as_str() });
            } else {
                body["reasoning_effort"] = effort.as_str().into();
            }
        }
        if let Some(limit) = req.max_output_tokens {
            body[caps.output_field] = limit.into();
        }
        match caps.sampling_params(req.reasoning_effort, req.temperature, req.sampling_defaults) {
            Some(SamplingParams::Temperature { value, top_k }) => {
                body["temperature"] = value.into();
                if let Some(k) = top_k {
                    body["top_k"] = k.into();
                }
            }
            Some(SamplingParams::TopP(p)) => body["top_p"] = p.into(),
            None => {}
        }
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

pub fn infer_provider_dialect(wire_api: WireApi, base_url: &str, _model: &str) -> ProviderDialect {
    if wire_api == WireApi::Responses {
        return ProviderDialect::OpenAiResponses;
    }
    ProviderDialect::OpenAiCompatible.for_endpoint(base_url)
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// Opaque local conversation scope, never added to the JSON payload.
    pub session_scope: Option<Arc<str>>,
    pub model: String,
    pub instructions: String,
    pub input: Vec<ResponseItem>,
    pub tools: Vec<ToolSpec>,
    pub parallel_tool_calls: bool,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
    pub sampling_defaults: Option<SamplingDefaults>,
}

impl ModelRequest {
    pub fn new(
        model: impl Into<String>,
        instructions: impl Into<String>,
        input: Vec<ResponseItem>,
        tools: Vec<ToolSpec>,
    ) -> Self {
        Self {
            session_scope: None,
            model: model.into(),
            instructions: instructions.into(),
            input,
            tools,
            parallel_tool_calls: true,
            max_output_tokens: None,
            reasoning_effort: None,
            temperature: None,
            sampling_defaults: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModelResponse {
    pub items: Vec<ResponseItem>,
    pub usage: TokenUsage,
}

impl ModelResponse {
    /// Reject the whole batch before any item reaches the tool router. A
    /// truncated second call must invalidate even a well-formed first call.
    pub(crate) fn validate_output(&self) -> Result<(), ModelError> {
        let mut has_text = false;
        let mut calls = HashSet::new();
        for item in &self.items {
            let (call_id, name) = match item {
                ResponseItem::Message {
                    role: Role::Assistant,
                    content,
                } => {
                    has_text |= content
                        .iter()
                        .any(|part| part.as_text().is_some_and(|text| !text.trim().is_empty()));
                    continue;
                }
                ResponseItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    if !matches!(
                        serde_json::from_str::<Value>(arguments),
                        Ok(Value::Object(_))
                    ) {
                        return Err(ModelError::invalid_tool());
                    }
                    (call_id, name)
                }
                ResponseItem::CustomToolCall {
                    call_id,
                    name,
                    input,
                } => {
                    if input.trim().is_empty() {
                        return Err(ModelError::invalid_tool());
                    }
                    (call_id, name)
                }
                ResponseItem::Reasoning { .. } => continue,
                _ => return Err(ModelError::Parse("模型返回了意外的消息类型".into())),
            };
            if call_id.trim().is_empty() || name.trim().is_empty() || !calls.insert(call_id) {
                return Err(ModelError::invalid_tool());
            }
        }
        if !has_text && calls.is_empty() {
            return Err(ModelError::Parse(ModelError::EMPTY.into()));
        }
        Ok(())
    }

    fn emit_json_deltas(&self, on_delta: Option<&DeltaCallback>) {
        for item in &self.items {
            if let Some(cb) = on_delta
                && let Some(text) = item.message_text()
            {
                cb(text);
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("{0}")]
    Configuration(&'static str),
    #[error("http error: {0}")]
    Http(#[source] reqwest::Error),
    #[error("api error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("stream parse error: {}", Self::TRUNCATED)]
    Truncated { usage: Option<TokenUsage> },
    #[error("stream parse error: {0}")]
    Parse(String),
    #[error("request cancelled")]
    Cancelled,
}

impl From<reqwest::Error> for ModelError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

impl ModelError {
    const EMPTY: &str = "模型没有返回有效正文或工具调用";
    const BAD_TOOL: &str = "模型返回的工具调用不完整、格式错误或标识重复，整批未执行";
    const INCOMPLETE: &str = "模型响应未正常结束，已停止处理本次输出";
    const TRUNCATED: &str = "模型输出达到服务端长度限制，响应已截断";
    const FILTERED: &str = "模型输出被服务端过滤";

    /// The event log and Work summaries are durable. Never copy arbitrary
    /// provider text, URLs, or custom client errors into those surfaces.
    pub fn user_message(&self) -> &'static str {
        match self {
            Self::Cancelled => "模型请求已取消",
            Self::Configuration(_) => "模型配置与当前请求不兼容，请检查模型及工具设置",
            Self::Http(error) if error.is_timeout() => "模型请求超时，请稍后重试",
            Self::Http(error) if error.is_connect() => "无法连接模型服务，请检查服务地址和网络",
            Self::Http(_) => "与模型服务的通信中断，请稍后重试",
            Self::Api { message, .. } if Self::context_full(message) => {
                "输入超出模型上下文容量，请缩短输入或换用更长上下文的模型"
            }
            Self::Api {
                status: 401 | 403, ..
            } => "模型服务拒绝访问，请检查密钥及模型权限",
            Self::Api {
                status: 402 | 429, ..
            } => "模型服务限流或额度不足，请稍后重试或检查额度",
            Self::Api {
                status: 400 | 404 | 413 | 422,
                ..
            } => "模型服务未接受请求，请检查接口、模型名称和请求参数",
            Self::Api { .. } => "模型服务返回错误，请稍后重试",
            Self::Truncated { .. } => Self::TRUNCATED,
            Self::Parse(message) => match message.as_str() {
                Self::EMPTY => Self::EMPTY,
                Self::BAD_TOOL => Self::BAD_TOOL,
                Self::INCOMPLETE => Self::INCOMPLETE,
                Self::TRUNCATED => Self::TRUNCATED,
                Self::FILTERED => Self::FILTERED,
                _ => "模型响应格式异常，请检查接口格式或重试",
            },
        }
    }

    pub fn truncated_usage(&self) -> Option<TokenUsage> {
        match self {
            Self::Truncated { usage } => *usage,
            _ => None,
        }
    }

    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::Truncated { .. })
            || matches!(self, Self::Parse(msg) if msg == Self::TRUNCATED)
    }

    pub fn truncated(usage: Option<TokenUsage>) -> Self {
        Self::Truncated { usage }
    }

    fn invalid_tool() -> Self {
        Self::Parse(Self::BAD_TOOL.into())
    }

    fn incomplete() -> Self {
        Self::Parse(Self::INCOMPLETE.into())
    }

    fn incomplete_response(response: &Value) -> Self {
        match response
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
        {
            Some("max_output_tokens") => Self::Parse(Self::TRUNCATED.into()),
            Some("content_filter") => Self::Parse(Self::FILTERED.into()),
            _ => Self::incomplete(),
        }
    }

    /// Keep the error class used by the worker's context recovery policy.
    /// Provider messages may echo the prompt, private reasoning or credentials.
    fn context_full(detail: &str) -> bool {
        let lower = detail.to_ascii_lowercase();
        [
            "context_length_exceeded",
            "maximum context length",
            "context window exceeded",
            "input is too long",
            "上下文长度超限",
            "超过最大上下文长度",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    }

    fn provider(status: Option<u16>, detail: &str) -> Self {
        if Self::context_full(detail) {
            return Self::Api {
                status: status.unwrap_or(400),
                message: "上下文长度超限".into(),
            };
        }
        Self::Api {
            status: status.unwrap_or(500),
            message: "模型服务返回错误".into(),
        }
    }
}

fn check_provider_error(val: &Value) -> Result<(), ModelError> {
    if let Some(error) = val.get("error").filter(|error| !error.is_null()) {
        return Err(ModelError::provider(None, &error.to_string()));
    }
    if val.get("type").and_then(Value::as_str) == Some("error") {
        return Err(ModelError::provider(None, &val.to_string()));
    }
    Ok(())
}

async fn check_http_response(
    resp: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ModelError> {
    let status = resp.status();
    if !status.is_success() {
        let text = model_io(cancel, resp.text()).await?.unwrap_or_default();
        return Err(ModelError::provider(Some(status.as_u16()), &text));
    }
    Ok(resp)
}

pub type DeltaCallback = Arc<dyn Fn(String) + Send + Sync>;

/// A compatible gateway may add a visibility constraint to an otherwise
/// displayable field. Only apply this guard after selecting a known wire field.
fn allows_display(value: &Value) -> bool {
    !["hidden", "private", "internal", "encrypted", "redacted"]
        .iter()
        .any(|key| value.get(key).is_some_and(|v| !v.is_null() && v != false))
        && !["public", "visible", "display"]
            .iter()
            .any(|key| value.get(key).is_some_and(|v| v == false))
        && value.get("visibility").is_none_or(|v| {
            v.is_null() || matches!(v.as_str(), Some("public" | "visible" | "user"))
        })
}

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
    /// Custom clients need not expose their transport or configuration.
    fn model_capabilities(&self, _model: &str) -> Option<openo1_protocol::ModelCapabilities> {
        None
    }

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

    fn next_line(&mut self) -> Option<Result<String, ModelError>> {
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

    fn finish(&mut self) -> Option<Result<String, ModelError>> {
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

fn decode_utf8_line(bytes: &[u8]) -> Result<String, ModelError> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| ModelError::Parse("模型响应含无效 UTF-8 数据".into()))
}

#[derive(PartialEq, Eq)]
enum SseEnd {
    Done,
    Completed,
    Eof,
}

/// The two wires share transport framing, but only Chat accepts [DONE] alone.
/// Stop reading at an explicit terminal event even if the connection stays open.
async fn read_model_stream(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
    mut on_json: impl FnMut(Value) -> Result<bool, ModelError>,
) -> Result<SseEnd, ModelError> {
    let mut decoder = SseByteLineDecoder::new();
    let mut error_event = false;
    let mut process_line = |line: String| -> Result<Option<SseEnd>, ModelError> {
        if let Some(event) = line.strip_prefix("event:")
            && matches!(
                event.trim(),
                "error"
                    | "response.error"
                    | "response.failed"
                    | "response.incomplete"
                    | "response.cancelled"
                    | "response.canceled"
            )
        {
            // The next data line may carry a safe classification such as
            // context_length_exceeded. Never replay the provider's text.
            error_event = true;
            return Ok(None);
        }
        if error_event && line.is_empty() {
            return Err(ModelError::incomplete());
        }
        let Some(data) = line
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        if error_event {
            return Err(ModelError::provider(None, data));
        }
        if data == "[DONE]" {
            return Ok(Some(SseEnd::Done));
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|_| ModelError::Parse("模型返回了无效的流式数据".into()))?;
        check_provider_error(&val)?;
        Ok(on_json(val)?.then_some(SseEnd::Completed))
    };
    while let Some(chunk) = model_io(cancel, response.chunk()).await?? {
        decoder.push(&chunk);
        while let Some(line) = decoder.next_line() {
            if let Some(end) = process_line(line?)? {
                return Ok(end);
            }
        }
    }
    if let Some(line) = decoder.finish()
        && let Some(end) = process_line(line?)?
    {
        return Ok(end);
    }
    if error_event {
        return Err(ModelError::incomplete());
    }
    Ok(SseEnd::Eof)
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

fn is_opencode_go(base_url: &str) -> bool {
    let normalized = normalize_provider_base_url(base_url);
    reqwest::Url::parse(&normalized).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("opencode.ai")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(
                url.path().trim_end_matches('/'),
                "/inference/go/openai/v1" | "/zen/go/v1"
            )
    })
}

pub fn build_http_client(base_url: &str, timeout: Duration) -> Result<reqwest::Client, ModelError> {
    let normalized = normalize_provider_base_url(base_url);
    let mut builder = reqwest::Client::builder().timeout(timeout);
    // reqwest does not strip arbitrary custom headers on cross-origin redirects.
    if is_opencode_go(&normalized) {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if is_loopback_url(&normalized) {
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

    #[test]
    fn tools_survive_every_allowed_effort_on_both_wires() {
        use ReasoningEffort::{High, Low, Max, Medium, Minimal, Off, XHigh};
        let mut req = ModelRequest::new(
            "deepseek-flash",
            "",
            vec![],
            vec![ToolSpec::Function(openo1_tools::FunctionToolSpec {
                name: "lookup".into(),
                description: "lookup".into(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
            })],
        );
        let mut cfg = ProviderConfig::new(
            "https://example.org/v1",
            "",
            "alias",
            WireApi::ChatCompletions,
        );
        let chat = ChatCompletionsClient::new(cfg.clone()).unwrap();
        let responses =
            ResponsesApiClient::new(cfg.clone().with_dialect(ProviderDialect::OpenAiResponses))
                .unwrap();
        for level in [
            None,
            Some(Off),
            Some(Minimal),
            Some(Low),
            Some(Medium),
            Some(High),
            Some(XHigh),
            Some(Max),
        ] {
            req.reasoning_effort = level;
            let chat_body = chat.build_request_body(&req);
            let responses_body = responses.build_request_body(&req);
            assert_eq!(
                chat_body["reasoning_effort"].as_str(),
                level.map(ReasoningEffort::as_str)
            );
            assert_eq!(
                responses_body["reasoning"]["effort"].as_str(),
                level.map(ReasoningEffort::as_str)
            );
            assert!(responses_body.get("instructions").is_none());
            assert!(chat_body["messages"].as_array().unwrap().is_empty());
            assert_eq!(chat_body["tools"][0]["function"]["name"], "lookup");
            assert_eq!(responses_body["tools"][0]["name"], "lookup");
        }
        cfg.supports_reasoning = false;
        let limited = ChatCompletionsClient::new(cfg.clone()).unwrap();
        assert_eq!(
            limited.build_request_body(&req)["tools"][0]["function"]["name"],
            "lookup"
        );
        req.model = "gpt-6.3-astra".into();
        assert_eq!(
            limited.build_request_body(&req)["tools"][0]["function"]["name"],
            "lookup"
        );
    }

    #[test]
    fn reasoning_wire_fields_preserve_provider_values_and_temperature_rules() {
        use ReasoningEffort::{High, Max, Medium, Off, XHigh};
        let config = |wire| ProviderConfig::new("https://example.org/v1", "", "alias", wire);
        let client = ChatCompletionsClient::new(config(WireApi::ChatCompletions)).unwrap();
        let mut req = ModelRequest::new("gpt-5.4", "", vec![], vec![]);
        req.temperature = Some(0.5);
        req.max_output_tokens = Some(512);
        let body = client.build_request_body(&req);
        assert_eq!(body["max_completion_tokens"], 512);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["temperature"], 0.5);
        req.reasoning_effort = Some(XHigh);
        let body = client.build_request_body(&req);
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert!(body.get("temperature").is_none());

        let responses = ResponsesApiClient::new(config(WireApi::Responses)).unwrap();
        req.model = "gpt-6.3-astra".into();
        req.reasoning_effort = Some(Max);
        let body = responses.build_request_body(&req);
        assert_eq!(body["max_output_tokens"], 512);
        assert_eq!(body["reasoning"]["effort"], "max");
        assert!(body.get("temperature").is_none() && body.get("tools").is_none());
        req.model = "gpt-4.1".into();
        assert_eq!(
            responses.build_request_body(&req)["reasoning"]["effort"],
            "max"
        );

        let mut cfg = config(WireApi::ChatCompletions).with_dialect(ProviderDialect::DeepSeek);
        let deepseek = ChatCompletionsClient::new(cfg.clone()).unwrap();
        req.model = "deepseek-flash".into();
        for (effort, expected) in [
            (Off, "none"),
            (High, "high"),
            (Medium, "medium"),
            (XHigh, "xhigh"),
            (Max, "max"),
        ] {
            req.reasoning_effort = Some(effort);
            let body = deepseek.build_request_body(&req);
            assert_eq!(body["max_tokens"], 512);
            assert_eq!(body["reasoning_effort"], expected);
            assert_eq!(body.get("temperature").is_some(), effort == Off);
        }
        cfg.supports_reasoning = false;
        let limited = ChatCompletionsClient::new(cfg).unwrap();
        assert!(
            limited
                .build_request_body(&req)
                .get("reasoning_effort")
                .is_none()
        );
    }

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

    #[test]
    fn post_model_respects_auth_modes_and_never_sends_empty_bearer() {
        let client = reqwest::Client::new();
        let body = serde_json::json!({});

        // Empty key must not send `Authorization: Bearer `.
        let empty = ProviderConfig::new(
            "https://example.org/v1",
            "   ",
            "m",
            WireApi::ChatCompletions,
        );
        let built = empty
            .post_model(&client, "https://example.org/v1/chat/completions".into(), None, &body)
            .build()
            .unwrap();
        assert!(built.headers().get("authorization").is_none());

        // Case-insensitive custom Authorization header prevents duplicate Bearer.
        let mut custom = ProviderConfig::new(
            "https://example.org/v1",
            "sk-should-not-win",
            "m",
            WireApi::ChatCompletions,
        );
        custom
            .extra_headers
            .insert("aUtHoRiZaTiOn".into(), "Token custom-123".into());
        let built = custom
            .post_model(&client, "https://example.org/v1/chat/completions".into(), None, &body)
            .build()
            .unwrap();
        assert_eq!(built.headers()["authorization"], "Token custom-123");

        // XApiKey / ApiKeyHeader / QueryParam / None
        for (mode, url, header_name, expected_header, expected_query) in [
            (AuthMode::XApiKey, "https://example.org/v1/chat/completions", Some("x-api-key"), Some("k1"), None),
            (AuthMode::ApiKeyHeader, "https://example.org/v1/chat/completions", Some("api-key"), Some("k1"), None),
            (AuthMode::QueryParam, "https://generativelanguage.googleapis.com/v1beta/chat/completions", None, None, Some("key=k1")),
            (AuthMode::QueryParam, "https://proxy.example.org/v1/chat/completions", None, None, Some("api_key=k1")),
            (AuthMode::None, "http://127.0.0.1:11434/v1/chat/completions", Some("authorization"), None, None),
        ] {
            let mut cfg = ProviderConfig::new("https://example.org/v1", "k1", "m", WireApi::ChatCompletions);
            cfg.auth_mode = mode;
            let built = cfg.post_model(&client, url.into(), None, &body).build().unwrap();
            if let Some(h) = header_name {
                assert_eq!(
                    built.headers().get(h).and_then(|v| v.to_str().ok()),
                    expected_header
                );
            }
            if let Some(q) = expected_query {
                assert_eq!(built.url().query(), Some(q));
            }
            if mode == AuthMode::QueryParam {
                assert!(built.headers().get("authorization").is_none());
            }
        }
    }
}
