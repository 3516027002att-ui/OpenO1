use async_trait::async_trait;
use openo1_protocol::ContentItem;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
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

pub struct ResponsesApiClient {
    client: reqwest::Client,
    config: ProviderConfig,
}

impl ResponsesApiClient {
    pub fn new(config: ProviderConfig) -> Result<Self, ModelError> {
        let client = build_http_client(&config.base_url, config.request_timeout)?;
        Ok(Self { client, config })
    }

    fn endpoint(&self) -> String {
        format!("{}/responses", self.config.base_url.trim_end_matches('/'))
    }

    fn map_tools(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|spec| match spec {
                ToolSpec::Function(f) => json!({
                    "type": "function",
                    "name": f.name,
                    "description": f.description,
                    "parameters": f.parameters,
                    "strict": f.strict,
                }),
                ToolSpec::Freeform(c) => json!({
                    "type": "custom",
                    "name": c.name,
                    "description": c.description,
                    "format": {
                        "type": c.format.r#type,
                        "syntax": c.format.syntax,
                        "definition": c.format.definition,
                    }
                }),
            })
            .collect()
    }

    fn map_input(
        items: &[ResponseItem],
        supports_vision: bool,
        artifact_loader: Option<&dyn ArtifactLoader>,
    ) -> Vec<Value> {
        let (item_turns, max_turn) = compute_item_turns(items);
        let mut out = Vec::with_capacity(items.len());
        let mut pending_obs_parts: Vec<Value> = Vec::new();

        let flush_obs = |obs: &mut Vec<Value>, target: &mut Vec<Value>| {
            if !obs.is_empty() {
                target.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": std::mem::take(obs),
                }));
            }
        };

        for (idx, item) in items.iter().enumerate() {
            let item_turn = item_turns[idx];
            let is_recent = is_recent_image_turn(item_turn, max_turn);
            let keep_images = supports_vision && is_recent;

            let is_tool_output = matches!(
                item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
            );
            if !is_tool_output {
                flush_obs(&mut pending_obs_parts, &mut out);
            }

            match item {
                ResponseItem::Reasoning { .. } => {
                    // Responses API manages reasoning items server-side; omit synthetic local reasoning text.
                }
                ResponseItem::Message { role, content } => {
                    let role_str = match role {
                        Role::System => "system",
                        Role::Developer => "developer",
                        Role::User => "user",
                        Role::Assistant => "assistant",
                    };
                    let part_type = if *role == Role::Assistant {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    let mut parts: Vec<Value> = Vec::with_capacity(content.len());
                    for c in content {
                        match c {
                            ContentItem::Text { text } => {
                                parts.push(json!({ "type": part_type, "text": text }));
                            }
                            ContentItem::ImageArtifact {
                                artifact_id,
                                mime_type,
                                width,
                                height,
                                detail,
                            } => {
                                if *role != Role::Assistant
                                    && keep_images
                                    && let Some(data_url) = encode_image_data_url(
                                        artifact_loader,
                                        artifact_id,
                                        mime_type,
                                    )
                                {
                                    parts.push(json!({
                                        "type": "input_image",
                                        "image_url": data_url,
                                        "detail": image_detail_str(*detail),
                                    }));
                                } else {
                                    parts.push(json!({
                                        "type": part_type,
                                        "text": format_image_placeholder(
                                            artifact_id,
                                            mime_type,
                                            *width,
                                            *height,
                                            !is_recent,
                                        ),
                                    }));
                                }
                            }
                            other => {
                                if let Some(desc) = other.describe_attachment_text() {
                                    parts.push(json!({ "type": part_type, "text": desc }));
                                }
                            }
                        }
                    }
                    out.push(json!({
                        "type": "message",
                        "role": role_str,
                        "content": parts,
                    }));
                }
                ResponseItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => out.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                })),
                ResponseItem::FunctionCallOutput { call_id, output } => {
                    let mut output_text = output.content.clone();
                    append_tool_attachments_for_responses(
                        call_id,
                        &output.attachments,
                        &mut output_text,
                        &mut pending_obs_parts,
                        keep_images,
                        !is_recent,
                        artifact_loader,
                    );
                    out.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output_text,
                    }));
                }
                ResponseItem::CustomToolCall {
                    call_id,
                    name,
                    input,
                } => out.push(json!({
                    "type": "custom_tool_call",
                    "call_id": call_id,
                    "name": name,
                    "input": input,
                })),
                ResponseItem::CustomToolCallOutput { call_id, output } => {
                    let mut output_text = output.content.clone();
                    append_tool_attachments_for_responses(
                        call_id,
                        &output.attachments,
                        &mut output_text,
                        &mut pending_obs_parts,
                        keep_images,
                        !is_recent,
                        artifact_loader,
                    );
                    out.push(json!({
                        "type": "custom_tool_call_output",
                        "call_id": call_id,
                        "output": output_text,
                    }));
                }
            }
        }

        flush_obs(&mut pending_obs_parts, &mut out);
        out
    }

    fn parse_output_item(val: &Value) -> Option<ResponseItem> {
        let item_type = val.get("type")?.as_str()?;
        match item_type {
            "message" => {
                let mut texts = Vec::new();
                if let Some(parts) = val.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            texts.push(ContentItem::text(text));
                        }
                    }
                }
                if texts.is_empty() {
                    None
                } else {
                    Some(ResponseItem::Message {
                        role: Role::Assistant,
                        content: texts,
                    })
                }
            }
            "reasoning" => {
                let mut summary_text = String::new();
                if let Some(parts) = val.get("summary").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !summary_text.is_empty() && !text.is_empty() {
                                summary_text.push('\n');
                            }
                            summary_text.push_str(text);
                        }
                    }
                }
                if summary_text.is_empty() {
                    None
                } else {
                    Some(ResponseItem::reasoning(summary_text))
                }
            }
            "function_call" => Some(ResponseItem::FunctionCall {
                call_id: val.get("call_id")?.as_str()?.to_string(),
                name: val.get("name")?.as_str()?.to_string(),
                arguments: val
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_string(),
            }),
            "custom_tool_call" => Some(ResponseItem::CustomToolCall {
                call_id: val.get("call_id")?.as_str()?.to_string(),
                name: val.get("name")?.as_str()?.to_string(),
                input: val
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }),
            _ => None,
        }
    }

    fn parse_usage(val: &Value) -> TokenUsage {
        TokenUsage {
            input_tokens: val.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            output_tokens: val
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens: val
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            total_tokens: val.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
        }
    }

    fn process_sse_line(
        line: &str,
        items: &mut Vec<ResponseItem>,
        fallback_items: &mut Vec<ResponseItem>,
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
        let evt_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        match evt_type {
            "response.output_text.delta" => {
                if let (Some(cb), Some(delta)) =
                    (on_delta, val.get("delta").and_then(Value::as_str))
                {
                    cb(delta.to_string());
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                if let (Some(cb), Some(delta)) =
                    (on_reasoning_delta, val.get("delta").and_then(Value::as_str))
                {
                    cb(delta.to_string());
                }
            }
            "response.output_item.done" => {
                if let Some(item_val) = val.get("item")
                    && let Some(item) = Self::parse_output_item(item_val)
                {
                    items.push(item);
                }
            }
            "response.completed" => {
                if let Some(u) = val.pointer("/response/usage") {
                    *usage = Self::parse_usage(u);
                }
                if let Some(arr) = val.pointer("/response/output").and_then(Value::as_array) {
                    *fallback_items = arr.iter().filter_map(Self::parse_output_item).collect();
                }
            }
            "response.failed" | "error" => {
                let msg = val
                    .pointer("/response/error/message")
                    .or_else(|| val.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("upstream error event")
                    .to_string();
                return Err(ModelError::Api {
                    status: 500,
                    message: msg,
                });
            }
            _ => {}
        }
        Ok(())
    }
}

fn append_tool_attachments_for_responses(
    call_id: &str,
    attachments: &[ContentItem],
    output_text: &mut String,
    pending_obs_parts: &mut Vec<Value>,
    keep_images: bool,
    is_old_turn: bool,
    artifact_loader: Option<&dyn ArtifactLoader>,
) {
    let mut img_parts = Vec::new();
    for att in attachments {
        match att {
            ContentItem::Text { text } => {
                if !text.is_empty() {
                    if !output_text.is_empty() && !output_text.ends_with('\n') {
                        output_text.push('\n');
                    }
                    output_text.push_str(text);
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
                    img_parts.push(json!({
                        "type": "input_image",
                        "image_url": data_url,
                        "detail": image_detail_str(*detail),
                    }));
                    let note =
                        format_image_placeholder(artifact_id, mime_type, *width, *height, false);
                    if !output_text.is_empty() && !output_text.ends_with('\n') {
                        output_text.push('\n');
                    }
                    output_text.push_str(&note);
                } else {
                    let placeholder = format_image_placeholder(
                        artifact_id,
                        mime_type,
                        *width,
                        *height,
                        is_old_turn,
                    );
                    if !output_text.is_empty() && !output_text.ends_with('\n') {
                        output_text.push('\n');
                    }
                    output_text.push_str(&placeholder);
                }
            }
            other => {
                if let Some(desc) = other.describe_attachment_text() {
                    if !output_text.is_empty() && !output_text.ends_with('\n') {
                        output_text.push('\n');
                    }
                    output_text.push_str(&desc);
                }
            }
        }
    }

    if !img_parts.is_empty() {
        pending_obs_parts.push(json!({
            "type": "input_text",
            "text": format!("[Tool visual observation for call_id={call_id}]"),
        }));
        pending_obs_parts.extend(img_parts);
    }
}

#[async_trait]
impl ModelClient for ResponsesApiClient {
    fn preferred_apply_patch_mode(&self) -> ApplyPatchMode {
        ApplyPatchMode::Freeform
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
        let mut body = json!({
            "model": req.model,
            "instructions": req.instructions,
            "input": Self::map_input(
                &req.input,
                self.config.supports_vision,
                self.config.artifact_loader.as_deref(),
            ),
            "tools": Self::map_tools(&req.tools),
            "parallel_tool_calls": req.parallel_tool_calls,
            "stream": true,
        });
        if let Some(max_tokens) = req.max_output_tokens {
            body["max_output_tokens"] = json!(max_tokens);
        }
        if let Some(effort) = req.reasoning_effort {
            body["reasoning"] = json!({ "effort": effort.as_str() });
        }
        if let Some(temp) = req.temperature {
            body["temperature"] = json!(temp);
        }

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
            let items = val
                .get("output")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Self::parse_output_item)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let usage = val.get("usage").map(Self::parse_usage).unwrap_or_default();
            for item in &items {
                if let Some(cb) = &on_reasoning_delta
                    && let Some(rc) = item.reasoning_text()
                {
                    cb(rc.to_string());
                }
                if let Some(cb) = &on_delta
                    && let Some(txt) = item.message_text()
                {
                    cb(txt);
                }
            }
            return Ok(ModelResponse { items, usage });
        }

        let mut decoder = SseByteLineDecoder::new();
        let mut items = Vec::new();
        let mut fallback_items = Vec::new();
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
                    &mut items,
                    &mut fallback_items,
                    &mut usage,
                    on_delta.as_ref(),
                    on_reasoning_delta.as_ref(),
                )?;
            }
        }

        if let Some(tail_line) = decoder.finish() {
            Self::process_sse_line(
                &tail_line,
                &mut items,
                &mut fallback_items,
                &mut usage,
                on_delta.as_ref(),
                on_reasoning_delta.as_ref(),
            )?;
        }

        if items.is_empty() && !fallback_items.is_empty() {
            items = fallback_items;
        }
        Ok(ModelResponse { items, usage })
    }
}
