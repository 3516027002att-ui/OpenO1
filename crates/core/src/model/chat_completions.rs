use std::collections::BTreeMap;

use async_trait::async_trait;
use openo1_protocol::ContentItem;
use openo1_protocol::ProviderDialect;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
use openo1_protocol::ToolOutputPayload;
use openo1_tools::ApplyPatchMode;
use openo1_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::model::ArtifactLoader;
use crate::model::DeltaCallback;
use crate::model::ModelClient;
use crate::model::ModelError;
use crate::model::ModelRequest;
use crate::model::ModelResponse;
use crate::model::ProviderConfig;
use crate::model::SseByteLineDecoder;
use crate::model::build_http_client;
use crate::model::compute_item_turns;
use crate::model::encode_image_data_url;
use crate::model::format_image_placeholder;
use crate::model::image_detail_str;
use crate::model::is_recent_image_turn;
use crate::model::model_io;

pub struct ChatCompletionsClient {
    client: reqwest::Client,
    config: ProviderConfig,
}

impl ChatCompletionsClient {
    pub fn new(config: ProviderConfig) -> Result<Self, ModelError> {
        let client = build_http_client(&config.base_url, config.request_timeout)?;
        Ok(Self { client, config })
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        )
    }

    fn map_tools(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|spec| match spec {
                ToolSpec::Function(f) => json!({
                    "type": "function",
                    "function": {
                        "name": f.name,
                        "description": f.description,
                        "parameters": f.parameters,
                    }
                }),
                ToolSpec::Freeform(c) => json!({
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "description": c.description,
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "patch": {
                                    "type": "string",
                                    "description": "The full patch text."
                                }
                            },
                            "required": ["patch"],
                            "additionalProperties": false
                        }
                    }
                }),
            })
            .collect()
    }

    pub fn map_messages(instructions: &str, items: &[ResponseItem]) -> Vec<Value> {
        Self::map_messages_with_options(
            instructions,
            items,
            ProviderDialect::OpenAiCompatible,
            false,
            false,
            None,
        )
    }

    pub fn map_messages_with_options(
        instructions: &str,
        items: &[ResponseItem],
        dialect: ProviderDialect,
        supports_vision: bool,
        supports_tool_role_images: bool,
        artifact_loader: Option<&dyn ArtifactLoader>,
    ) -> Vec<Value> {
        let mut messages = Vec::new();
        let mut leading_system = String::new();
        if !instructions.trim().is_empty() {
            leading_system.push_str(instructions);
        }
        let mut system_flushed = false;
        let mut saw_non_system = false;

        let flush_leading_system =
            |leading: &mut String, flushed: &mut bool, out: &mut Vec<Value>| {
                if !*flushed {
                    *flushed = true;
                    if !leading.trim().is_empty() {
                        out.push(json!({
                            "role": "system",
                            "content": std::mem::take(leading),
                        }));
                    }
                }
            };

        let (item_turns, max_turn) = compute_item_turns(items);
        let last_user_idx = items.iter().rposition(|item| {
            matches!(
                item,
                ResponseItem::Message {
                    role: Role::User,
                    ..
                }
            )
        });

        let mut pending_assistant_text: Option<String> = None;
        let mut pending_assistant_reasoning: Option<String> = None;
        let mut pending_assistant_calls: Vec<Value> = Vec::new();
        let mut pending_tool_observations: Vec<Value> = Vec::new();

        let flush_tool_observations = |obs: &mut Vec<Value>, out: &mut Vec<Value>| {
            if !obs.is_empty() {
                out.push(json!({
                    "role": "user",
                    "content": std::mem::take(obs),
                }));
            }
        };

        let flush_assistant = |text: &mut Option<String>,
                               reasoning: &mut Option<String>,
                               calls: &mut Vec<Value>,
                               leading: &mut String,
                               sys_flushed: &mut bool,
                               out: &mut Vec<Value>,
                               saw_non_sys: &mut bool| {
            if text.is_some() || !calls.is_empty() {
                flush_leading_system(leading, sys_flushed, out);
                *saw_non_sys = true;
                let content_val = match text.take() {
                    Some(t) => Value::String(t),
                    None => Value::Null,
                };
                let mut msg = serde_json::Map::new();
                msg.insert("role".to_string(), Value::String("assistant".to_string()));
                msg.insert("content".to_string(), content_val);
                if dialect == ProviderDialect::DeepSeek
                    && let Some(rc) = reasoning.take()
                    && !rc.is_empty()
                {
                    msg.insert("reasoning_content".to_string(), Value::String(rc));
                } else {
                    reasoning.take();
                }
                if !calls.is_empty() {
                    msg.insert(
                        "tool_calls".to_string(),
                        Value::Array(std::mem::take(calls)),
                    );
                }
                out.push(Value::Object(msg));
            } else {
                reasoning.take();
            }
        };

        for (idx, item) in items.iter().enumerate() {
            let item_turn = item_turns[idx];
            let keep_images = supports_vision && is_recent_image_turn(item_turn, max_turn);
            let in_active_turn = last_user_idx.is_none_or(|u_idx| idx > u_idx);

            let is_tool_output = matches!(
                item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
            );
            if !is_tool_output {
                flush_tool_observations(&mut pending_tool_observations, &mut messages);
            }

            match item {
                ResponseItem::Reasoning { content } => {
                    if !pending_assistant_calls.is_empty() || pending_assistant_text.is_some() {
                        flush_assistant(
                            &mut pending_assistant_text,
                            &mut pending_assistant_reasoning,
                            &mut pending_assistant_calls,
                            &mut leading_system,
                            &mut system_flushed,
                            &mut messages,
                            &mut saw_non_system,
                        );
                    }
                    if dialect == ProviderDialect::DeepSeek && in_active_turn && !content.is_empty()
                    {
                        match &mut pending_assistant_reasoning {
                            Some(existing) => {
                                if !existing.is_empty() {
                                    existing.push('\n');
                                }
                                existing.push_str(content);
                            }
                            None => pending_assistant_reasoning = Some(content.clone()),
                        }
                    }
                }
                ResponseItem::Message { role, content } => match role {
                    Role::Assistant => {
                        let text = flatten_content_to_text(content, false);
                        if !pending_assistant_calls.is_empty() {
                            flush_assistant(
                                &mut pending_assistant_text,
                                &mut pending_assistant_reasoning,
                                &mut pending_assistant_calls,
                                &mut leading_system,
                                &mut system_flushed,
                                &mut messages,
                                &mut saw_non_system,
                            );
                        }
                        match &mut pending_assistant_text {
                            Some(existing) => {
                                if !existing.is_empty() && !text.is_empty() {
                                    existing.push('\n');
                                }
                                existing.push_str(&text);
                            }
                            None => pending_assistant_text = Some(text),
                        }
                    }
                    Role::User => {
                        flush_assistant(
                            &mut pending_assistant_text,
                            &mut pending_assistant_reasoning,
                            &mut pending_assistant_calls,
                            &mut leading_system,
                            &mut system_flushed,
                            &mut messages,
                            &mut saw_non_system,
                        );
                        flush_leading_system(
                            &mut leading_system,
                            &mut system_flushed,
                            &mut messages,
                        );
                        saw_non_system = true;
                        let content_val = build_user_content_value(
                            content,
                            keep_images,
                            !is_recent_image_turn(item_turn, max_turn),
                            artifact_loader,
                        );
                        messages.push(json!({
                            "role": "user",
                            "content": content_val,
                        }));
                    }
                    Role::System | Role::Developer => {
                        let text = flatten_content_to_text(content, false);
                        flush_assistant(
                            &mut pending_assistant_text,
                            &mut pending_assistant_reasoning,
                            &mut pending_assistant_calls,
                            &mut leading_system,
                            &mut system_flushed,
                            &mut messages,
                            &mut saw_non_system,
                        );
                        if !saw_non_system && !system_flushed {
                            if !text.trim().is_empty() {
                                if !leading_system.is_empty() {
                                    leading_system.push_str("\n\n");
                                }
                                leading_system.push_str(&text);
                            }
                        } else {
                            flush_leading_system(
                                &mut leading_system,
                                &mut system_flushed,
                                &mut messages,
                            );
                            saw_non_system = true;
                            messages.push(json!({
                                "role": "user",
                                "content": format!("[Developer Notice]\n{text}"),
                            }));
                        }
                    }
                },
                ResponseItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    pending_assistant_calls.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments,
                        }
                    }));
                }
                ResponseItem::CustomToolCall {
                    call_id,
                    name,
                    input,
                } => {
                    let args = json!({ "patch": input }).to_string();
                    pending_assistant_calls.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args,
                        }
                    }));
                }
                ResponseItem::FunctionCallOutput { call_id, output }
                | ResponseItem::CustomToolCallOutput { call_id, output } => {
                    flush_assistant(
                        &mut pending_assistant_text,
                        &mut pending_assistant_reasoning,
                        &mut pending_assistant_calls,
                        &mut leading_system,
                        &mut system_flushed,
                        &mut messages,
                        &mut saw_non_system,
                    );
                    flush_leading_system(&mut leading_system, &mut system_flushed, &mut messages);
                    saw_non_system = true;
                    let is_old_turn = !is_recent_image_turn(item_turn, max_turn);
                    let (tool_content_val, paired_obs) = build_tool_output_content(
                        call_id,
                        output,
                        keep_images,
                        is_old_turn,
                        supports_tool_role_images,
                        artifact_loader,
                    );
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": tool_content_val,
                    }));
                    pending_tool_observations.extend(paired_obs);
                }
            }
        }

        flush_assistant(
            &mut pending_assistant_text,
            &mut pending_assistant_reasoning,
            &mut pending_assistant_calls,
            &mut leading_system,
            &mut system_flushed,
            &mut messages,
            &mut saw_non_system,
        );
        flush_tool_observations(&mut pending_tool_observations, &mut messages);
        flush_leading_system(&mut leading_system, &mut system_flushed, &mut messages);
        messages
    }

    pub(crate) fn build_request_body(&self, req: &ModelRequest) -> Value {
        let mut body = json!({
            "model": req.model,
            "messages": Self::map_messages_with_options(
                &req.instructions,
                &req.input,
                self.config.dialect,
                self.config.supports_vision,
                self.config.supports_tool_role_images,
                self.config.artifact_loader.as_deref(),
            ),
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(Self::map_tools(&req.tools));
            body["parallel_tool_calls"] = Value::Bool(req.parallel_tool_calls);
        }

        let send_openai_reasoning_params = self.config.dialect != ProviderDialect::DeepSeek
            && req.reasoning_effort.is_some()
            && supports_openai_reasoning_params(&req.model);

        if send_openai_reasoning_params && let Some(effort) = req.reasoning_effort {
            body["reasoning_effort"] = json!(effort.as_str());
        }
        if let Some(max_tokens) = req.max_output_tokens {
            if send_openai_reasoning_params {
                body["max_completion_tokens"] = json!(max_tokens);
            } else {
                body["max_tokens"] = json!(max_tokens);
            }
        }
        if let Some(temp) = req.temperature {
            body["temperature"] = json!(temp);
        }
        body
    }

    pub(crate) fn parse_usage(val: &Value) -> TokenUsage {
        let cached_input_tokens = val
            .get("prompt_cache_hit_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                val.pointer("/prompt_tokens_details/cached_tokens")
                    .and_then(Value::as_u64)
            })
            .unwrap_or(0);
        TokenUsage {
            input_tokens: val
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: val
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens,
            total_tokens: val.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
        }
    }

    fn process_sse_line(
        line: &str,
        assistant_reasoning: &mut String,
        assistant_text: &mut String,
        tool_calls: &mut BTreeMap<usize, StreamedToolCall>,
        usage: &mut TokenUsage,
        on_delta: Option<&DeltaCallback>,
        on_reasoning_delta: Option<&DeltaCallback>,
    ) -> Result<(), ModelError> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(());
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|err| ModelError::Parse(format!("invalid SSE JSON: {err}")))?;

        if let Some(u) = val.get("usage")
            && !u.is_null()
        {
            *usage = Self::parse_usage(u);
        }

        if let Some(delta) = val.pointer("/choices/0/delta") {
            if let Some(rc) = delta.get("reasoning_content").and_then(Value::as_str)
                && !rc.is_empty()
            {
                assistant_reasoning.push_str(rc);
                if let Some(cb) = on_reasoning_delta {
                    cb(rc.to_string());
                }
            }
            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                assistant_text.push_str(content);
                if let Some(cb) = on_delta {
                    cb(content.to_string());
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let entry = tool_calls.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                        entry.id.push_str(id);
                    }
                    if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }
        Ok(())
    }
}

fn supports_openai_reasoning_params(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("gpt-5")
}

fn flatten_content_to_text(content: &[ContentItem], omitted_as_old_turn: bool) -> String {
    let mut out = String::new();
    for item in content {
        let piece: std::borrow::Cow<'_, str> = match item {
            ContentItem::Text { text } => std::borrow::Cow::Borrowed(text.as_str()),
            ContentItem::ImageArtifact {
                artifact_id,
                mime_type,
                width,
                height,
                ..
            } => std::borrow::Cow::Owned(format_image_placeholder(
                artifact_id,
                mime_type,
                *width,
                *height,
                omitted_as_old_turn,
            )),
            other => std::borrow::Cow::Owned(other.describe_attachment_text().unwrap_or_default()),
        };
        if !out.is_empty() && !piece.is_empty() {
            out.push('\n');
        }
        out.push_str(&piece);
    }
    out
}

fn build_user_content_value(
    content: &[ContentItem],
    keep_images: bool,
    omitted_as_old_turn: bool,
    artifact_loader: Option<&dyn ArtifactLoader>,
) -> Value {
    let has_any_image = content.iter().any(ContentItem::is_image);
    if !has_any_image || !keep_images {
        return Value::String(flatten_content_to_text(content, omitted_as_old_turn));
    }

    let mut parts = Vec::with_capacity(content.len());
    let mut emitted_image = false;
    for item in content {
        match item {
            ContentItem::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentItem::ImageArtifact {
                artifact_id,
                mime_type,
                width,
                height,
                detail,
            } => {
                if let Some(data_url) =
                    encode_image_data_url(artifact_loader, artifact_id, mime_type)
                {
                    emitted_image = true;
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": data_url,
                            "detail": image_detail_str(*detail),
                        }
                    }));
                } else {
                    parts.push(json!({
                        "type": "text",
                        "text": format_image_placeholder(artifact_id, mime_type, *width, *height, false),
                    }));
                }
            }
            other => {
                if let Some(desc) = other.describe_attachment_text() {
                    parts.push(json!({ "type": "text", "text": desc }));
                }
            }
        }
    }

    if emitted_image {
        Value::Array(parts)
    } else {
        Value::String(flatten_content_to_text(content, omitted_as_old_turn))
    }
}

fn build_tool_output_content(
    call_id: &str,
    output: &ToolOutputPayload,
    keep_images: bool,
    is_old_turn: bool,
    supports_tool_role_images: bool,
    artifact_loader: Option<&dyn ArtifactLoader>,
) -> (Value, Vec<Value>) {
    if output.attachments.is_empty() {
        return (Value::String(output.content.clone()), Vec::new());
    }

    let mut text_buf = output.content.clone();
    let mut image_parts: Vec<Value> = Vec::new();

    for att in &output.attachments {
        match att {
            ContentItem::Text { text } => {
                if !text.is_empty() {
                    if !text_buf.is_empty() && !text_buf.ends_with('\n') {
                        text_buf.push('\n');
                    }
                    text_buf.push_str(text);
                }
            }
            ContentItem::ImageArtifact {
                artifact_id,
                mime_type,
                width,
                height,
                detail,
            } => {
                if keep_images
                    && let Some(data_url) =
                        encode_image_data_url(artifact_loader, artifact_id, mime_type)
                {
                    image_parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": data_url,
                            "detail": image_detail_str(*detail),
                        }
                    }));
                    let note =
                        format_image_placeholder(artifact_id, mime_type, *width, *height, false);
                    if !text_buf.is_empty() && !text_buf.ends_with('\n') {
                        text_buf.push('\n');
                    }
                    text_buf.push_str(&note);
                } else {
                    let placeholder = format_image_placeholder(
                        artifact_id,
                        mime_type,
                        *width,
                        *height,
                        is_old_turn,
                    );
                    if !text_buf.is_empty() && !text_buf.ends_with('\n') {
                        text_buf.push('\n');
                    }
                    text_buf.push_str(&placeholder);
                }
            }
            other => {
                if let Some(desc) = other.describe_attachment_text() {
                    if !text_buf.is_empty() && !text_buf.ends_with('\n') {
                        text_buf.push('\n');
                    }
                    text_buf.push_str(&desc);
                }
            }
        }
    }

    if image_parts.is_empty() {
        return (Value::String(text_buf), Vec::new());
    }

    if supports_tool_role_images {
        let mut tool_parts = Vec::with_capacity(1 + image_parts.len());
        if !text_buf.is_empty() {
            tool_parts.push(json!({ "type": "text", "text": text_buf }));
        }
        tool_parts.extend(image_parts);
        (Value::Array(tool_parts), Vec::new())
    } else {
        let mut paired = Vec::with_capacity(1 + image_parts.len());
        paired.push(json!({
            "type": "text",
            "text": format!("[Tool visual observation for call_id={call_id}]"),
        }));
        paired.extend(image_parts);
        (Value::String(text_buf), paired)
    }
}

#[derive(Default)]
struct StreamedToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[async_trait]
impl ModelClient for ChatCompletionsClient {
    fn preferred_apply_patch_mode(&self) -> ApplyPatchMode {
        ApplyPatchMode::Function
    }

    async fn generate(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.generate_with_reasoning(req, on_delta, None, cancel)
            .await
    }

    async fn generate_with_reasoning(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        on_reasoning_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let body = self.build_request_body(&req);

        let mut builder = self
            .client
            .post(self.endpoint())
            .bearer_auth(&self.config.api_key)
            .json(&body);
        for (k, v) in &self.config.extra_headers {
            builder = builder.header(k, v);
        }

        let mut resp = model_io(&cancel, builder.send()).await??;

        let status = resp.status();
        if !status.is_success() {
            let text = model_io(&cancel, resp.text()).await?.unwrap_or_default();
            return Err(ModelError::Api {
                status: status.as_u16(),
                message: text,
            });
        }

        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json"));

        if is_json {
            let val: Value = model_io(&cancel, resp.json()).await??;
            let mut items = Vec::new();
            if let Some(msg) = val.pointer("/choices/0/message") {
                if let Some(rc) = msg.get("reasoning_content").and_then(Value::as_str)
                    && !rc.is_empty()
                {
                    if let Some(cb) = &on_reasoning_delta {
                        cb(rc.to_string());
                    }
                    items.push(ResponseItem::reasoning(rc));
                }
                if let Some(text) = msg.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    if let Some(cb) = &on_delta {
                        cb(text.to_string());
                    }
                    items.push(ResponseItem::message(Role::Assistant, text));
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        if let (Some(id), Some(name)) = (
                            tc.get("id").and_then(Value::as_str),
                            tc.pointer("/function/name").and_then(Value::as_str),
                        ) {
                            let arguments = tc
                                .pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}")
                                .to_string();
                            items.push(ResponseItem::FunctionCall {
                                call_id: id.to_string(),
                                name: name.to_string(),
                                arguments,
                            });
                        }
                    }
                }
            }
            let usage = val.get("usage").map(Self::parse_usage).unwrap_or_default();
            return Ok(ModelResponse { items, usage });
        }

        let mut decoder = SseByteLineDecoder::new();
        let mut assistant_reasoning = String::new();
        let mut assistant_text = String::new();
        let mut tool_calls: BTreeMap<usize, StreamedToolCall> = BTreeMap::new();
        let mut usage = TokenUsage::default();

        loop {
            let chunk = model_io(&cancel, resp.chunk()).await??;
            let Some(bytes) = chunk else {
                break;
            };
            decoder.push(&bytes);

            while let Some(line) = decoder.next_line() {
                Self::process_sse_line(
                    &line,
                    &mut assistant_reasoning,
                    &mut assistant_text,
                    &mut tool_calls,
                    &mut usage,
                    on_delta.as_ref(),
                    on_reasoning_delta.as_ref(),
                )?;
            }
        }

        if let Some(tail_line) = decoder.finish() {
            Self::process_sse_line(
                &tail_line,
                &mut assistant_reasoning,
                &mut assistant_text,
                &mut tool_calls,
                &mut usage,
                on_delta.as_ref(),
                on_reasoning_delta.as_ref(),
            )?;
        }

        let mut items = Vec::new();
        if !assistant_reasoning.is_empty() {
            items.push(ResponseItem::reasoning(assistant_reasoning));
        }
        if !assistant_text.is_empty() {
            items.push(ResponseItem::message(Role::Assistant, assistant_text));
        }
        for (_, tc) in tool_calls {
            items.push(ResponseItem::FunctionCall {
                call_id: tc.id,
                name: tc.name,
                arguments: tc.arguments,
            });
        }

        Ok(ModelResponse { items, usage })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use openo1_protocol::ImageDetail;
    use openo1_protocol::ReasoningEffort;
    use openo1_protocol::ToolOutputPayload;

    use super::*;
    use crate::model::LoadedArtifact;
    use crate::model::WireApi;

    struct MemoryArtifactLoader {
        blobs: HashMap<String, LoadedArtifact>,
    }

    impl ArtifactLoader for MemoryArtifactLoader {
        fn load_artifact(&self, artifact_id: &str) -> Option<LoadedArtifact> {
            self.blobs.get(artifact_id).cloned()
        }
    }

    #[test]
    fn map_messages_merges_same_turn_assistant_text_and_tool_calls() {
        let items = vec![
            ResponseItem::message(Role::User, "inspect Cargo.toml"),
            ResponseItem::message(Role::Assistant, "Let me read Cargo.toml now."),
            ResponseItem::FunctionCall {
                call_id: "c1".to_string(),
                name: "read_file".to_string(),
                arguments: r#"{"file_path":"Cargo.toml"}"#.to_string(),
            },
            ResponseItem::FunctionCall {
                call_id: "c2".to_string(),
                name: "list_dir".to_string(),
                arguments: r#"{"dir_path":"."}"#.to_string(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".to_string(),
                output: ToolOutputPayload::with_success("[workspace]", true),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c2".to_string(),
                output: ToolOutputPayload::with_success("Cargo.toml", true),
            },
        ];

        let mapped = ChatCompletionsClient::map_messages("sys instructions", &items);
        // Expected: system, user, single merged assistant(content + 2 tool_calls), tool(c1), tool(c2)
        assert_eq!(mapped.len(), 5);
        assert_eq!(mapped[0]["role"], "system");
        assert_eq!(mapped[1]["role"], "user");
        assert_eq!(mapped[2]["role"], "assistant");
        assert_eq!(mapped[2]["content"], "Let me read Cargo.toml now.");
        assert_eq!(mapped[2]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(mapped[3]["role"], "tool");
        assert_eq!(mapped[3]["tool_call_id"], "c1");
        assert_eq!(mapped[4]["role"], "tool");
        assert_eq!(mapped[4]["tool_call_id"], "c2");
    }

    #[test]
    fn map_messages_merges_leading_system_zone_and_demotes_mid_thread_developer() {
        let items = vec![
            ResponseItem::message(Role::Developer, "leading policy"),
            ResponseItem::message(Role::User, "hello"),
            ResponseItem::message(Role::Developer, "mid-thread compaction summary"),
            ResponseItem::message(Role::Assistant, "understood"),
        ];

        let mapped = ChatCompletionsClient::map_messages("root sys", &items);
        // Single merged leading system message (Zone 0 + Zone 1), never two consecutive system msgs
        assert_eq!(mapped.len(), 4);
        assert_eq!(mapped[0]["role"], "system");
        assert_eq!(mapped[0]["content"], "root sys\n\nleading policy");
        assert_eq!(mapped.iter().filter(|m| m["role"] == "system").count(), 1);
        assert_eq!(mapped[1]["role"], "user");
        assert_eq!(mapped[2]["role"], "user");
        assert!(
            mapped[2]["content"]
                .as_str()
                .unwrap()
                .starts_with("[Developer Notice]\nmid-thread compaction summary")
        );
        assert_eq!(mapped[3]["role"], "assistant");
    }

    #[test]
    fn deepseek_dialect_echoes_active_reasoning_omits_invalid_params_and_parses_cache_hits() {
        let cfg = ProviderConfig::new(
            "https://api.deepseek.com/v1",
            "sk-test",
            "deepseek-reasoner",
            WireApi::ChatCompletions,
        );
        assert_eq!(cfg.dialect, ProviderDialect::DeepSeek);
        let client = ChatCompletionsClient::new(cfg).unwrap();

        let req = ModelRequest {
            model: "deepseek-reasoner".into(),
            instructions: "Zone 0".into(),
            input: vec![
                ResponseItem::message(Role::User, "q1"),
                ResponseItem::reasoning("old thought"),
                ResponseItem::message(Role::Assistant, "a1"),
                ResponseItem::message(Role::User, "q2"),
                ResponseItem::reasoning("active thought"),
                ResponseItem::FunctionCall {
                    call_id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                ResponseItem::FunctionCallOutput {
                    call_id: "c1".into(),
                    output: ToolOutputPayload::with_success("ok", true),
                },
            ],
            tools: Vec::new(),
            parallel_tool_calls: true,
            max_output_tokens: Some(4096),
            reasoning_effort: Some(ReasoningEffort::High),
            temperature: None,
        };

        let body = client.build_request_body(&req);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["max_tokens"], 4096);

        let msgs = body["messages"].as_array().unwrap();
        // Old assistant message (before q2) omits reasoning_content; active turn echoes it
        assert!(msgs[2].get("reasoning_content").is_none());
        assert_eq!(msgs[4]["role"], "assistant");
        assert_eq!(msgs[4]["reasoning_content"], "active thought");

        let usage = ChatCompletionsClient::parse_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "prompt_cache_hit_tokens": 800,
            "total_tokens": 1200
        }));
        assert_eq!(usage.cached_input_tokens, 800);
    }

    #[test]
    fn multimodal_images_use_paired_observation_frame_and_omit_turns_older_than_two() {
        let mut blobs = HashMap::new();
        for id in ["art_0", "art_1", "art_2"] {
            blobs.insert(
                id.to_string(),
                LoadedArtifact {
                    bytes: vec![1, 2, 3, 4],
                    mime_type: "image/png".to_string(),
                },
            );
        }
        let loader = MemoryArtifactLoader { blobs };

        let items = vec![
            // Turn 0 (will be omitted when turn 2 arrives)
            ResponseItem::message(Role::User, "step 0"),
            ResponseItem::FunctionCall {
                call_id: "c0".into(),
                name: "desktop_screenshot".into(),
                arguments: "{}".into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c0".into(),
                output: ToolOutputPayload::with_attachments(
                    "shot 0",
                    Some(true),
                    vec![ContentItem::image_artifact(
                        "art_0",
                        "image/png",
                        Some(100),
                        Some(100),
                        Some(ImageDetail::Low),
                    )],
                ),
            },
            // Turn 1 (kept)
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: "desktop_screenshot".into(),
                arguments: "{}".into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: ToolOutputPayload::with_attachments(
                    "shot 1",
                    Some(true),
                    vec![ContentItem::image_artifact(
                        "art_1",
                        "image/png",
                        Some(100),
                        Some(100),
                        None,
                    )],
                ),
            },
            // Turn 2 (kept)
            ResponseItem::FunctionCall {
                call_id: "c2".into(),
                name: "desktop_screenshot".into(),
                arguments: "{}".into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c2".into(),
                output: ToolOutputPayload::with_attachments(
                    "shot 2",
                    Some(true),
                    vec![ContentItem::image_artifact(
                        "art_2",
                        "image/png",
                        Some(100),
                        Some(100),
                        None,
                    )],
                ),
            },
        ];

        let mapped = ChatCompletionsClient::map_messages_with_options(
            "sys",
            &items,
            ProviderDialect::DeepSeek,
            true,
            false,
            Some(&loader),
        );

        // Turn 0 tool output must NOT emit base64 image or paired user observation frame
        let c0_tool = mapped
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == "c0")
            .unwrap();
        assert!(
            c0_tool["content"]
                .as_str()
                .unwrap()
                .contains("omitted (older turn): id=art_0")
        );

        // Turns 1 & 2 each produce a paired user observation frame with data:image/png;base64,AQIDBA==
        let obs_frames: Vec<&Value> = mapped
            .iter()
            .filter(|m| m["role"] == "user" && m["content"].is_array())
            .collect();
        assert_eq!(obs_frames.len(), 2);
        assert_eq!(
            obs_frames[1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AQIDBA=="
        );
    }
}
