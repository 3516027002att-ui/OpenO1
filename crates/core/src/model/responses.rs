use std::collections::BTreeMap;
use std::collections::HashSet;

use async_trait::async_trait;
use openo1_protocol::ContentItem;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
use openo1_protocol::join_endpoint_path;
use openo1_protocol::normalize_provider_base_url;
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
use crate::model::allows_display;
use crate::model::build_http_client;
use crate::model::check_http_response;
use crate::model::check_provider_error;
use crate::model::compute_item_turns;
use crate::model::encode_image_data_url;
use crate::model::format_image_placeholder;
use crate::model::image_detail_str;
use crate::model::is_recent_image_turn;
use crate::model::model_io;
use crate::model::read_model_stream;

pub struct ResponsesApiClient {
    client: reqwest::Client,
    config: ProviderConfig,
}

impl ResponsesApiClient {
    pub fn new(mut config: ProviderConfig) -> Result<Self, ModelError> {
        config.base_url = normalize_provider_base_url(&config.base_url);
        let client = build_http_client(&config.base_url, config.request_timeout)?;
        Ok(Self { client, config })
    }

    fn endpoint(&self) -> String {
        join_endpoint_path(&self.config.base_url, "/responses")
    }

    pub(crate) fn build_request_body(&self, req: &ModelRequest) -> Value {
        let mut body = json!({
            "model": req.model,
            "input": Self::map_input(
                &req.input,
                self.config.supports_vision,
                self.config.artifact_loader.as_deref(),
            ),
            "stream": true,
        });
        if !req.instructions.trim().is_empty() {
            body["instructions"] = req.instructions.as_str().into();
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(Self::map_tools(&req.tools));
            body["parallel_tool_calls"] = req.parallel_tool_calls.into();
        }
        self.config.apply_generation_params(req, &mut body);
        body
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

    fn parse_output_item(val: &Value) -> Result<Option<ResponseItem>, ModelError> {
        check_provider_error(val)?;
        if val
            .get("status")
            .is_some_and(|v| !v.is_null() && v != "completed")
        {
            return Err(ModelError::incomplete());
        }
        let item_type = val
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(ModelError::incomplete)?;
        let tool_field = |key: &str| {
            val.get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(ModelError::invalid_tool)
        };
        Ok(match item_type {
            "message" => {
                if val.get("role").is_some_and(|v| v != "assistant") {
                    return Err(ModelError::incomplete());
                }
                let mut texts = Vec::new();
                if let Some(parts) = val.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if !allows_display(part) {
                            continue;
                        }
                        let field = match part.get("type").and_then(Value::as_str) {
                            Some("output_text" | "text") => "text",
                            Some("refusal") => "refusal",
                            None if part.get("type").is_none() => "text",
                            _ => continue,
                        };
                        if let Some(text) = part.get(field).and_then(Value::as_str) {
                            texts.push(ContentItem::text(text));
                        }
                    }
                }
                if texts
                    .iter()
                    .all(|p| p.as_text().is_none_or(|s| s.trim().is_empty()))
                {
                    None
                } else {
                    Some(ResponseItem::Message {
                        role: Role::Assistant,
                        content: texts,
                    })
                }
            }
            // Public summaries go straight to the live callback, never
            // through ModelResponse, tool hooks, history or future input.
            "reasoning" => None,
            "function_call" => Some(ResponseItem::FunctionCall {
                call_id: tool_field("call_id")?,
                name: tool_field("name")?,
                arguments: tool_field("arguments")?,
            }),
            "custom_tool_call" => Some(ResponseItem::CustomToolCall {
                call_id: tool_field("call_id")?,
                name: tool_field("name")?,
                input: tool_field("input")?,
            }),
            other if other.ends_with("_call") => return Err(ModelError::invalid_tool()),
            _ => None,
        })
    }

    pub(crate) fn parse_usage(val: &Value) -> TokenUsage {
        let input_tokens = val.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cached_input_tokens = val
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64);
        TokenUsage::with_cache_metrics(
            input_tokens,
            val.get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens,
            val.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
        )
    }
}

/// The completed snapshot can contain items that had no individual done
/// event. Never append the two lists or execute a partial streamed list.
#[derive(Default)]
struct ResponsesOutput {
    done: BTreeMap<u64, Value>,
    added: usize,
    tool_indexes: BTreeMap<u64, &'static str>,
    tool_item_ids: HashSet<String>,
    call_ids: HashSet<String>,
    tool_announced: bool,
    summaries: PublicSummaries,
}

/// A summary may arrive as deltas, a final text, a completed part, an
/// output_item snapshot, and again in response.completed. The prefix is
/// retained only for this HTTP response. Never manufacture a suffix when
/// an incompatible snapshot disagrees with text already shown.
#[derive(Default)]
struct PublicSummaries {
    emitted: BTreeMap<(u64, u64), String>,
}

impl PublicSummaries {
    fn send(&mut self, key: (u64, u64), text: &str, snapshot: bool, cb: &DeltaCallback) {
        if text.is_empty() {
            return;
        }
        let separate = !self.emitted.is_empty() && !self.emitted.contains_key(&key);
        let prefix = self.emitted.entry(key).or_default();
        let suffix = if snapshot {
            let Some(extra) = text.strip_prefix(prefix.as_str()) else {
                return;
            };
            extra
        } else {
            text
        };
        if !suffix.is_empty() {
            prefix.push_str(suffix);
            cb(if separate {
                format!("\n{suffix}")
            } else {
                suffix.to_owned()
            });
        }
    }

    fn part(&mut self, key: (u64, u64), part: &Value, cb: &DeltaCallback) {
        if part.get("type").and_then(Value::as_str) == Some("summary_text")
            && allows_display(part)
            && let Some(text) = part.get("text").and_then(Value::as_str)
        {
            self.send(key, text, true, cb);
        }
    }

    fn item(&mut self, index: u64, item: &Value, cb: &DeltaCallback) {
        if item.get("type").and_then(Value::as_str) == Some("reasoning")
            && allows_display(item)
            && let Some(parts) = item.get("summary").and_then(Value::as_array)
        {
            for (i, part) in parts.iter().enumerate() {
                self.part((index, i as u64), part, cb);
            }
        }
    }
}

impl ResponsesOutput {
    fn observe_tool(
        &mut self,
        kind: &'static str,
        index: Option<u64>,
        item_id: Option<&str>,
        call_id: Option<&str>,
    ) -> Result<(), ModelError> {
        self.tool_announced = true;
        if let Some(index) = index
            && self
                .tool_indexes
                .insert(index, kind)
                .is_some_and(|prior| prior != kind)
        {
            return Err(ModelError::invalid_tool());
        }
        if let Some(id) = item_id
            && !self.tool_item_ids.contains(id)
        {
            self.tool_item_ids.insert(id.to_owned());
        }
        if let Some(id) = call_id {
            self.call_ids.insert(id.to_owned());
        }
        Ok(())
    }

    fn accept(
        &mut self,
        mut val: Value,
        on_delta: Option<&DeltaCallback>,
        on_reasoning_delta: Option<&DeltaCallback>,
    ) -> Result<Option<ModelResponse>, ModelError> {
        let event = val.get("type").and_then(Value::as_str).unwrap_or("");
        let index = val
            .get("output_index")
            .map(|v| v.as_u64().ok_or_else(ModelError::incomplete))
            .transpose()?;
        match event {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let (Some(cb), Some(delta)) =
                    (on_delta, val.get("delta").and_then(Value::as_str))
                    && allows_display(&val)
                {
                    cb(delta.to_string());
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.done" => {
                if let Some(cb) = on_reasoning_delta
                    && allows_display(&val)
                {
                    let key = (
                        index.unwrap_or(self.done.len() as u64),
                        val.get("summary_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    );
                    if event == "response.reasoning_summary_part.done" {
                        if let Some(part) = val.get("part") {
                            self.summaries.part(key, part, cb);
                        }
                    } else {
                        let snapshot = event.ends_with(".done");
                        if let Some(text) = val
                            .get(if snapshot { "text" } else { "delta" })
                            .and_then(Value::as_str)
                        {
                            self.summaries.send(key, text, snapshot, cb);
                        }
                    }
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = val.get("item").ok_or_else(ModelError::incomplete)?;
                let kind = match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => Some("function_call"),
                    Some("custom_tool_call") => Some("custom_tool_call"),
                    Some(_) => None,
                    None => return Err(ModelError::incomplete()),
                };
                if let Some(kind) = kind {
                    self.observe_tool(
                        kind,
                        index,
                        item.get("id").and_then(Value::as_str),
                        item.get("call_id").and_then(Value::as_str),
                    )?;
                }
                if event == "response.output_item.added" {
                    self.added += 1;
                } else {
                    if item
                        .get("status")
                        .is_some_and(|v| !v.is_null() && v != "completed")
                    {
                        return Err(ModelError::incomplete());
                    }
                    let slot = index.unwrap_or(self.done.len() as u64);
                    let completed = if item.get("type").and_then(Value::as_str) == Some("reasoning")
                    {
                        if let Some(cb) = on_reasoning_delta
                            && allows_display(&val)
                        {
                            self.summaries.item(slot, item, cb);
                        }
                        // Preserve the output slot for tool-index validation
                        // without retaining any other reasoning item fields.
                        json!({ "type": "reasoning" })
                    } else {
                        val["item"].take()
                    };
                    if self.done.insert(slot, completed).is_some() {
                        return Err(ModelError::incomplete());
                    }
                }
            }
            "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done" => {
                let kind = if event.starts_with("response.function_call") {
                    "function_call"
                } else {
                    "custom_tool_call"
                };
                self.observe_tool(
                    kind,
                    index,
                    val.get("item_id").and_then(Value::as_str),
                    None,
                )?;
            }
            "response.completed" => {
                let on_reasoning_delta = on_reasoning_delta.filter(|_| allows_display(&val));
                let response = val.get_mut("response").ok_or_else(ModelError::incomplete)?;
                return self.complete(response, true, on_reasoning_delta).map(Some);
            }
            "response.failed"
            | "response.error"
            | "response.incomplete"
            | "response.cancelled"
            | "response.canceled" => {
                if let Some(response) = val.get("response") {
                    check_provider_error(response)?;
                    return Err(ModelError::incomplete_response(response));
                }
                return Err(ModelError::incomplete());
            }
            _ => {}
        }
        Ok(None)
    }

    fn complete(
        &mut self,
        response: &mut Value,
        stream: bool,
        on_reasoning_delta: Option<&DeltaCallback>,
    ) -> Result<ModelResponse, ModelError> {
        check_provider_error(response)?;
        // A response.completed event itself is authoritative when a compatible
        // endpoint omits the nested status. JSON has no equivalent envelope.
        if !response.is_object()
            || response.get("status").map_or(!stream, |v| v != "completed")
            || response
                .get("incomplete_details")
                .is_some_and(|v| !v.is_null())
        {
            return Err(ModelError::incomplete_response(response));
        }
        let usage = response
            .get("usage")
            .map(ResponsesApiClient::parse_usage)
            .unwrap_or_default();
        let on_reasoning_delta = on_reasoning_delta.filter(|_| allows_display(response));
        let output = match response.get_mut("output").map(Value::take) {
            Some(Value::Array(items)) if items.len() >= self.done.len() => items,
            None if stream => {
                // Some providers send usage only in response.completed.
                let done = std::mem::take(&mut self.done);
                if done.keys().copied().ne(0..done.len() as u64) {
                    return Err(ModelError::incomplete());
                }
                done.into_values().collect()
            }
            _ => return Err(ModelError::incomplete()),
        };
        if output.len() < self.added {
            return Err(ModelError::incomplete());
        }
        let mut items = Vec::with_capacity(output.len());
        for (index, val) in output.iter().enumerate() {
            let kind = val.get("type").and_then(Value::as_str);
            if let Some(expected) = self.tool_indexes.remove(&(index as u64))
                && kind != Some(expected)
            {
                return Err(ModelError::invalid_tool());
            }
            if matches!(kind, Some("function_call" | "custom_tool_call")) {
                self.tool_announced = false;
                if let Some(id) = val.get("id").and_then(Value::as_str) {
                    self.tool_item_ids.remove(id);
                }
                if let Some(id) = val.get("call_id").and_then(Value::as_str) {
                    self.call_ids.remove(id);
                }
            }
            if let Some(item) = ResponsesApiClient::parse_output_item(val)? {
                items.push(item);
            }
        }
        if self.tool_announced
            || !self.tool_indexes.is_empty()
            || !self.tool_item_ids.is_empty()
            || !self.call_ids.is_empty()
        {
            return Err(ModelError::invalid_tool());
        }
        let response = ModelResponse { items, usage };
        response.validate_output()?;
        if let Some(cb) = on_reasoning_delta {
            for (index, item) in output.iter().enumerate() {
                self.summaries.item(index as u64, item, cb);
            }
        }
        Ok(response)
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
    fn model_capabilities(&self, model: &str) -> Option<openo1_protocol::ModelCapabilities> {
        Some(self.config.capabilities(model))
    }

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
        let body = self.build_request_body(&req);
        let builder = self.config.post_model(
            &self.client,
            self.endpoint(),
            req.session_scope.as_deref(),
            &body,
        );
        let resp = model_io(&cancel, builder.send()).await??;
        let resp = check_http_response(resp, &cancel).await?;

        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json"));

        let mut output = ResponsesOutput::default();
        if is_json {
            let mut val: Value = model_io(&cancel, resp.json()).await??;
            let response = output.complete(&mut val, false, on_reasoning_delta.as_ref())?;
            response.emit_json_deltas(on_delta.as_ref());
            return Ok(response);
        }

        let mut completed = None;
        read_model_stream(resp, &cancel, |val| {
            completed = output.accept(val, on_delta.as_ref(), on_reasoning_delta.as_ref())?;
            Ok(completed.is_some())
        })
        .await?;
        completed.ok_or_else(ModelError::incomplete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_usage_distinguishes_missing_zero_and_positive_cached_tokens() {
        let missing = ResponsesApiClient::parse_usage(&json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "total_tokens": 1200
        }));
        assert_eq!(missing.cached_input_tokens, None);
        assert_eq!(missing.cache_reported_input_tokens, 0);

        let zero = ResponsesApiClient::parse_usage(&json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "input_tokens_details": { "cached_tokens": 0 },
            "total_tokens": 1200
        }));
        assert_eq!(zero.cached_input_tokens, Some(0));
        assert_eq!(zero.cache_reported_input_tokens, 1000);

        let hit = ResponsesApiClient::parse_usage(&json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "input_tokens_details": { "cached_tokens": 600 },
            "total_tokens": 1200
        }));
        assert_eq!(hit.cached_input_tokens, Some(600));
        assert_eq!(hit.cache_reported_input_tokens, 1000);
    }
}
