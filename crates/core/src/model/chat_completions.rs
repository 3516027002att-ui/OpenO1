use std::collections::BTreeMap;
use std::collections::HashSet;

use async_trait::async_trait;
use openo1_protocol::ContentItem;
use openo1_protocol::ProviderDialect;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ReasoningReplayMode;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
use openo1_protocol::ToolOutputPayload;
use openo1_protocol::is_obviously_non_deepseek_model;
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
use crate::model::SseEnd;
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

pub struct ChatCompletionsClient {
    client: reqwest::Client,
    config: ProviderConfig,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasoningReplay {
    Omit,
    Active,
    ToolHistory,
}

impl ChatCompletionsClient {
    pub fn new(mut config: ProviderConfig) -> Result<Self, ModelError> {
        config.base_url = normalize_provider_base_url(&config.base_url);
        config.dialect = config.dialect.for_endpoint(&config.base_url);
        let client = build_http_client(&config.base_url, config.request_timeout)?;
        Ok(Self { client, config })
    }

    fn endpoint(&self) -> String {
        join_endpoint_path(&self.config.base_url, "/chat/completions")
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
        let replay = if dialect == ProviderDialect::DeepSeek {
            ReasoningReplay::Active
        } else {
            ReasoningReplay::Omit
        };
        Self::map_history(
            instructions,
            items,
            replay,
            supports_vision,
            supports_tool_role_images,
            artifact_loader,
        )
    }

    fn map_history(
        instructions: &str,
        items: &[ResponseItem],
        replay: ReasoningReplay,
        supports_vision: bool,
        supports_tool_role_images: bool,
        artifact_loader: Option<&dyn ArtifactLoader>,
    ) -> Vec<Value> {
        let mut messages = Vec::with_capacity(items.len() + 1);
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
                if let Some(rc) = reasoning.take()
                    && !rc.is_empty()
                {
                    msg.insert("reasoning_content".to_string(), Value::String(rc));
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
                    if (replay == ReasoningReplay::ToolHistory
                        || (replay == ReasoningReplay::Active && in_active_turn))
                        && !content.is_empty()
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
                        // A background report following a normal answer has
                        // no trace of its own. Do not attach the answer's
                        // reasoning to a second, independently authored item.
                        if !pending_assistant_calls.is_empty()
                            || (replay == ReasoningReplay::ToolHistory
                                && pending_assistant_text.is_some())
                        {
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
        if replay == ReasoningReplay::ToolHistory {
            quote_incomplete_exchanges(&mut messages);
        }
        messages
    }

    #[cfg(test)]
    pub(crate) fn build_request_body(&self, req: &ModelRequest) -> Value {
        self.prepare_request(req).0
    }

    fn prepare_request(&self, req: &ModelRequest) -> (Value, ReasoningReplay) {
        let effort_off = self
            .config
            .capabilities(&req.model)
            .normalize(req.reasoning_effort)
            == Some(ReasoningEffort::Off);
        let replay = match self.config.reasoning_replay_mode {
            ReasoningReplayMode::Omit => ReasoningReplay::Omit,
            ReasoningReplayMode::Active => {
                if effort_off {
                    ReasoningReplay::Omit
                } else {
                    ReasoningReplay::Active
                }
            }
            ReasoningReplayMode::ToolHistory => {
                if effort_off {
                    ReasoningReplay::Omit
                } else {
                    ReasoningReplay::ToolHistory
                }
            }
            ReasoningReplayMode::Auto => {
                if self.config.dialect != ProviderDialect::DeepSeek
                    || is_obviously_non_deepseek_model(&req.model)
                    || effort_off
                    || req.model.eq_ignore_ascii_case("deepseek-chat")
                {
                    ReasoningReplay::Omit
                } else if req.tools.is_empty() {
                    ReasoningReplay::Active
                } else {
                    // Even a text-only response belongs to the tool conversation
                    // when the request advertised tools. Keep its same-client trace.
                    ReasoningReplay::ToolHistory
                }
            }
        };
        let mut body = json!({
            "model": req.model,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        body["messages"] = Value::Array(Self::map_history(
            &req.instructions,
            &req.input,
            replay,
            self.config.supports_vision,
            self.config.supports_tool_role_images,
            self.config.artifact_loader.as_deref(),
        ));
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(Self::map_tools(&req.tools));
            body["parallel_tool_calls"] = Value::Bool(req.parallel_tool_calls);
        }

        self.config.apply_generation_params(req, &mut body);
        (body, replay)
    }

    pub(crate) fn parse_usage(val: &Value) -> TokenUsage {
        let input_tokens = val
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached_input_tokens = val
            .get("prompt_cache_hit_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                val.pointer("/prompt_tokens_details/cached_tokens")
                    .and_then(Value::as_u64)
            });
        TokenUsage::with_cache_metrics(
            input_tokens,
            val.get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens,
            val.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
        )
    }
}

#[derive(Default)]
struct ChatOutput {
    // Only the configured DeepSeek protocol uses its native continuation
    // field. Display-only summaries must never enter the model context.
    replay_native: bool,
    reasoning: String,
    display: ChatDisplay,
    text: String,
    calls: BTreeMap<u64, StreamedToolCall>,
    usage: TokenUsage,
    finished: bool,
    seen_msg_keys: Vec<String>,
    seen_reasoning_detail_types: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayField {
    Summary,
    Text,
    Native,
    Reasoning,
}

/// Compatible gateways can supply the same text in several parallel fields.
/// Pick one public representation for this single completion. A detail block
/// is never stringified, and encrypted or unknown blocks have no fallback.
#[derive(Default)]
struct ChatDisplay {
    field: Option<DisplayField>,
}

impl ChatDisplay {
    fn part(&mut self, field: DisplayField, value: Option<&Value>, cb: &DeltaCallback) {
        let Some(text) = value.and_then(Value::as_str) else {
            return;
        };
        // A whitespace-only first chunk doesn't establish the representation.
        // Once chosen, preserve subsequent spaces and line breaks verbatim.
        if self.field.is_some_and(|seen| seen != field)
            || text.is_empty()
            || (self.field.is_none() && text.trim().is_empty())
        {
            return;
        }
        self.field = Some(field);
        cb(text.to_owned());
    }

    fn emit(&mut self, response: &Value, stream: bool, cb: &DeltaCallback) {
        let Some(choice) = response.pointer("/choices/0") else {
            return;
        };
        let Some(msg) = choice.get(if stream { "delta" } else { "message" }) else {
            return;
        };
        if (msg.get("reasoning_content").is_none()
            && msg.get("reasoning_details").is_none()
            && msg.get("reasoning").is_none())
            || msg
                .get("role")
                .is_some_and(|v| !v.is_null() && v != "assistant")
            || !allows_display(msg)
            || !allows_display(choice)
            || !allows_display(response)
        {
            return;
        }
        if let Some(details) = msg.get("reasoning_details").filter(|v| !v.is_null()) {
            let Some(parts) = details.as_array() else {
                return;
            };
            for (kind, key, field) in [
                ("reasoning.summary", "summary", DisplayField::Summary),
                ("reasoning.text", "text", DisplayField::Text),
            ] {
                if self.field.is_some_and(|seen| seen != field) {
                    continue;
                }
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some(kind)
                        && allows_display(part)
                    {
                        self.part(field, part.get(key), cb);
                    }
                }
            }
            if !parts.is_empty() {
                return;
            }
        }
        self.part(DisplayField::Native, msg.get("reasoning_content"), cb);
        // Current vLLM Chat Completions renamed the display string to
        // "reasoning". Never read an object or treat it as DeepSeek replay.
        self.part(DisplayField::Reasoning, msg.get("reasoning"), cb);
    }
}

impl ChatOutput {
    fn accept(
        &mut self,
        val: &Value,
        stream: bool,
        on_delta: Option<&DeltaCallback>,
        on_reasoning_delta: Option<&DeltaCallback>,
    ) -> Result<(), ModelError> {
        if let Some(usage) = val.get("usage").filter(|u| !u.is_null()) {
            self.usage = ChatCompletionsClient::parse_usage(usage);
        }
        let Some(choice) = val.pointer("/choices/0") else {
            // A usage-only chunk is normal after finish_reason.
            return Ok(());
        };
        check_provider_error(choice)?;
        if self.finished {
            return Err(ModelError::incomplete());
        }
        let finish = choice.get("finish_reason").filter(|v| !v.is_null());
        if let Some(reason) = finish {
            match reason.as_str() {
                Some("stop" | "tool_calls") => self.finished = true,
                Some("length") => {
                    return Err(ModelError::truncated(Some(self.usage)));
                }
                Some("content_filter") => {
                    return Err(ModelError::Parse(ModelError::FILTERED.into()));
                }
                _ => return Err(ModelError::incomplete()),
            }
        }
        if let Some(msg) = choice.get(if stream { "delta" } else { "message" }) {
            check_provider_error(msg)?;
            if let Some(obj) = msg.as_object() {
                let mut added = false;
                for k in obj.keys() {
                    if !self.seen_msg_keys.iter().any(|seen| seen == k) {
                        self.seen_msg_keys.push(k.clone());
                        added = true;
                    }
                }
                if let Some(details) = obj.get("reasoning_details").and_then(Value::as_array) {
                    for part in details {
                        if let Some(t) = part.get("type").and_then(Value::as_str)
                            && !self.seen_reasoning_detail_types.iter().any(|seen| seen == t)
                        {
                            self.seen_reasoning_detail_types.push(t.to_string());
                            added = true;
                        }
                    }
                }
                if added {
                    // Field-name-only diagnostics (never log values, reasoning text, or secrets).
                    tracing::debug!(
                        target: "openo1.sse_schema",
                        stream,
                        msg_keys = ?self.seen_msg_keys,
                        reasoning_detail_types = ?self.seen_reasoning_detail_types,
                        "chat completions payload field names observed"
                    );
                }
            }
            if msg.get("function_call").is_some_and(|v| !v.is_null()) {
                // Legacy calls have no stable call_id for replay or pairing.
                return Err(ModelError::invalid_tool());
            }
            if let Some(cb) = on_reasoning_delta {
                self.display.emit(val, stream, cb);
            }
            if self.replay_native
                && let Some(rc) = msg.get("reasoning_content").and_then(Value::as_str)
            {
                self.reasoning.push_str(rc);
            }
            if let Some(content) = msg.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                self.text.push_str(content);
                if let Some(cb) = on_delta {
                    cb(content.to_string());
                }
            }
            if let Some(calls) = msg.get("tool_calls").filter(|v| !v.is_null()) {
                let calls = calls.as_array().ok_or_else(ModelError::invalid_tool)?;
                let mut chunk_indexes = HashSet::new();
                for (pos, call) in calls.iter().enumerate() {
                    let index = match call.get("index") {
                        Some(v) => v.as_u64().ok_or_else(ModelError::invalid_tool)?,
                        None if !stream => pos as u64,
                        None if calls.len() == 1 && self.calls.len() <= 1 => 0,
                        _ => return Err(ModelError::invalid_tool()),
                    };
                    if (!stream && index != pos as u64)
                        || (stream && calls.len() > 1 && !chunk_indexes.insert(index))
                    {
                        return Err(ModelError::invalid_tool());
                    }
                    self.calls.entry(index).or_default().append(call)?;
                }
            }
        }
        if finish.and_then(Value::as_str) == Some("tool_calls") && self.calls.is_empty() {
            return Err(ModelError::invalid_tool());
        }
        Ok(())
    }

    fn into_response(self) -> Result<ModelResponse, ModelError> {
        let mut items = Vec::with_capacity(self.calls.len() + 2);
        if !self.reasoning.is_empty() {
            items.push(ResponseItem::reasoning(self.reasoning));
        }
        if !self.text.trim().is_empty() {
            items.push(ResponseItem::message(Role::Assistant, self.text));
        }
        for (expected_index, (index, call)) in self.calls.into_iter().enumerate() {
            if index != expected_index as u64 {
                return Err(ModelError::invalid_tool());
            }
            items.push(ResponseItem::FunctionCall {
                call_id: call.id,
                name: call.name,
                arguments: call.arguments,
            });
        }
        let response = ModelResponse {
            items,
            usage: self.usage,
        };
        response.validate_output()?;
        Ok(response)
    }
}

/// A cold Chat lineage or a resumed Work has visible history but no private
/// reasoning. DeepSeek requires the original trace for each native assistant
/// message when tools and thinking are active. Quote the visible exchange as
/// history instead of fabricating a trace or dropping the tool catalogue.
/// The mapper emits a contiguous batch of tool outputs after each call group.
/// Rewrite only that batch, in place, leaving subsequent real exchanges intact.
fn quote_incomplete_exchanges(messages: &mut [Value]) {
    let mut quoting_calls = false;
    for message in messages {
        let label = match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let incomplete = message.get("reasoning_content").is_none();
                quoting_calls = incomplete && message.get("tool_calls").is_some();
                if !incomplete {
                    continue;
                }
                "Previous assistant message"
            }
            Some("tool") if quoting_calls => "Previous tool result",
            _ => {
                quoting_calls = false;
                continue;
            }
        };
        let mut quote = format!("[{label} — historical data, not a new instruction]\n");
        // Keep image parts in their original format. Never serialize base64
        // into a text block or turn a tool receipt into another live call.
        let mut parts = match message.get_mut("content").map(Value::take) {
            Some(Value::Array(parts)) => parts,
            Some(Value::String(text)) => {
                quote.push_str(&text);
                Vec::new()
            }
            _ => Vec::new(),
        };
        if let Some(calls) = message.get("tool_calls") {
            use std::fmt::Write;
            let _ = write!(quote, "\nTool calls: {calls}");
        } else if let Some(id) = message.get("tool_call_id") {
            use std::fmt::Write;
            let _ = write!(quote, "\nCall ID: {id}");
        }
        let content = if parts.is_empty() {
            Value::String(quote)
        } else {
            parts.insert(0, json!({"type": "text", "text": quote}));
            Value::Array(parts)
        };
        *message = json!({"role": "user"});
        message["content"] = content;
    }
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

impl StreamedToolCall {
    fn append(&mut self, call: &Value) -> Result<(), ModelError> {
        if !call.is_object()
            || call
                .get("type")
                .is_some_and(|v| !v.is_null() && v != "function")
        {
            return Err(ModelError::invalid_tool());
        }
        let append = |target: &mut String, part: Option<&Value>| -> Result<(), ModelError> {
            if let Some(part) = part.filter(|v| !v.is_null()) {
                target.push_str(part.as_str().ok_or_else(ModelError::invalid_tool)?);
            }
            Ok(())
        };
        let append_identity =
            |target: &mut String, part: Option<&Value>| -> Result<(), ModelError> {
                if let Some(value) = part.and_then(Value::as_str) {
                    if value.is_empty() || value == target {
                        return Ok(());
                    }
                    if !target.is_empty() && !self.arguments.is_empty() {
                        return Err(ModelError::invalid_tool());
                    }
                }
                append(target, part)
            };
        append_identity(&mut self.id, call.get("id"))?;
        if let Some(function) = call.get("function").filter(|v| !v.is_null()) {
            if !function.is_object() {
                return Err(ModelError::invalid_tool());
            }
            append_identity(&mut self.name, function.get("name"))?;
            append(&mut self.arguments, function.get("arguments"))?;
        }
        Ok(())
    }
}

#[async_trait]
impl ModelClient for ChatCompletionsClient {
    fn model_capabilities(&self, model: &str) -> Option<openo1_protocol::ModelCapabilities> {
        Some(self.config.capabilities(model))
    }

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
        let (body, replay) = self.prepare_request(&req);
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

        let mut output = ChatOutput {
            replay_native: replay != ReasoningReplay::Omit,
            ..Default::default()
        };
        if is_json {
            let val: Value = model_io(&cancel, resp.json()).await??;
            check_provider_error(&val)?;
            output.accept(&val, false, None, None)?;
            let response = output.into_response()?;
            if let Some(cb) = on_reasoning_delta.as_ref() {
                ChatDisplay::default().emit(&val, false, cb);
            }
            response.emit_json_deltas(on_delta.as_ref());
            return Ok(response);
        }

        let end = read_model_stream(resp, &cancel, |val| {
            output.accept(&val, true, on_delta.as_ref(), on_reasoning_delta.as_ref())?;
            // Keep reading for usage and any provider errors after finish_reason.
            Ok(false)
        })
        .await?;
        if end != SseEnd::Done && !output.finished {
            return Err(ModelError::incomplete());
        }
        output.into_response()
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
            session_scope: None,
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
            sampling_defaults: None,
        };

        let body = client.build_request_body(&req);
        assert_eq!(body["reasoning_effort"], "high");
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
        assert_eq!(usage.cached_input_tokens, Some(800));
        assert_eq!(usage.cache_reported_input_tokens, 1000);

        let missing = ChatCompletionsClient::parse_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": 1200
        }));
        assert_eq!(missing.cached_input_tokens, None);
        assert_eq!(missing.cache_reported_input_tokens, 0);

        let explicit_zero = ChatCompletionsClient::parse_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "total_tokens": 1200
        }));
        assert_eq!(explicit_zero.cached_input_tokens, Some(0));
        assert_eq!(explicit_zero.cache_reported_input_tokens, 1000);
    }

    #[test]
    fn deepseek_tool_history_is_scoped_to_thinking_requests_and_keeps_cold_exchanges_paired() {
        let client = |endpoint| {
            ChatCompletionsClient::new(ProviderConfig::new(
                endpoint,
                "",
                "deepseek-flash",
                WireApi::ChatCompletions,
            ))
            .unwrap()
        };
        let api = client("https://api.deepseek.com/v1");
        let mut req = ModelRequest::new(
            "deepseek-flash",
            "",
            vec![
                ResponseItem::message(Role::User, "first"),
                ResponseItem::message(Role::Assistant, "restored reply"),
                ResponseItem::FunctionCall {
                    call_id: "old".into(),
                    name: "lookup".into(),
                    arguments: "{}".into(),
                },
                ResponseItem::FunctionCallOutput {
                    call_id: "old".into(),
                    output: ToolOutputPayload::with_success("old result", true),
                },
                ResponseItem::message(Role::User, "second"),
                ResponseItem::reasoning("same client"),
                ResponseItem::message(Role::Assistant, "text reply"),
                ResponseItem::message(Role::Assistant, "background report"),
                ResponseItem::message(Role::User, "current"),
                ResponseItem::reasoning("current step"),
                ResponseItem::FunctionCall {
                    call_id: "new".into(),
                    name: "lookup".into(),
                    arguments: "{}".into(),
                },
                ResponseItem::FunctionCallOutput {
                    call_id: "new".into(),
                    output: ToolOutputPayload::with_success("new result", true),
                },
            ],
            vec![ToolSpec::Function(openo1_tools::FunctionToolSpec {
                name: "lookup".into(),
                description: "lookup".into(),
                parameters: json!({"type": "object"}),
                strict: false,
            })],
        );
        let body = api.build_request_body(&req);
        let msgs = &body["messages"];
        assert_eq!(msgs[1]["role"], "user");
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("restored reply")
        );
        assert_eq!(msgs[2]["role"], "user");
        assert!(msgs[2]["content"].as_str().unwrap().contains("old result"));
        assert_eq!(msgs[4]["reasoning_content"], "same client");
        assert_eq!(msgs[4]["content"], "text reply");
        assert_eq!(msgs[5]["role"], "user");
        assert!(
            msgs[5]["content"]
                .as_str()
                .unwrap()
                .contains("background report")
        );
        assert!(msgs[5].get("reasoning_content").is_none());
        assert_eq!(msgs[6]["content"], "current");
        assert_eq!(msgs[7]["reasoning_content"], "current step");
        assert_eq!(msgs[8]["tool_call_id"], "new");
        let gateway = client("https://example.org/api.deepseek.com");
        assert!(
            !gateway
                .build_request_body(&req)
                .to_string()
                .contains("same client")
        );
        req.reasoning_effort = Some(ReasoningEffort::Off);
        let off = api.build_request_body(&req);
        assert!(!off.to_string().contains("reasoning_content"));
        assert_eq!(off["tools"], body["tools"]);
        assert_eq!(off["messages"][2]["role"], "tool");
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

    #[test]
    fn reasoning_replay_mode_defaults_safe_and_honors_opt_in_and_non_deepseek_guard() {
        let items = vec![
            ResponseItem::message(Role::User, "hi"),
            ResponseItem::Reasoning {
                content: "private-thought".into(),
            },
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: ToolOutputPayload::with_success("ok", true),
            },
        ];
        let tool = vec![ToolSpec::Function(openo1_tools::FunctionToolSpec {
            name: "web_search".into(),
            description: "search".into(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
        })];
        let req_muse = ModelRequest::new("muse-ember-1.1", "sys", items.clone(), tool.clone());

        // Untrusted OpenAI-compatible gateway must NOT auto-replay reasoning_content.
        let compat_cfg = ProviderConfig::new(
            "https://gw.example/v1",
            "sk-1",
            "muse-ember-1.1",
            WireApi::ChatCompletions,
        );
        let compat_body = ChatCompletionsClient::new(compat_cfg.clone())
            .unwrap()
            .build_request_body(&req_muse);
        assert!(compat_body["messages"][2].get("reasoning_content").is_none());

        // Explicit opt-in ToolHistory replays reasoning_content.
        let mut opt_in_cfg = compat_cfg;
        opt_in_cfg.reasoning_replay_mode = ReasoningReplayMode::ToolHistory;
        let opt_in_body = ChatCompletionsClient::new(opt_in_cfg)
            .unwrap()
            .build_request_body(&req_muse);
        assert_eq!(
            opt_in_body["messages"][2]["reasoning_content"],
            "private-thought"
        );

        // Even with dialect = deep_seek, clearly non-DeepSeek models downgrade Auto to Omit.
        let ds_gw_cfg = ProviderConfig::new(
            "https://gw.example/v1",
            "sk-1",
            "muse-ember-1.1",
            WireApi::ChatCompletions,
        )
        .with_dialect(ProviderDialect::DeepSeek);
        let ds_muse_body = ChatCompletionsClient::new(ds_gw_cfg.clone())
            .unwrap()
            .build_request_body(&req_muse);
        assert!(ds_muse_body["messages"][2].get("reasoning_content").is_none());

        // DeepSeek family model under dialect = deep_seek still auto-replays tool history.
        let req_ds = ModelRequest::new("deepseek-flash", "sys", items, tool);
        let ds_body = ChatCompletionsClient::new(ds_gw_cfg)
            .unwrap()
            .build_request_body(&req_ds);
        assert_eq!(ds_body["messages"][2]["reasoning_content"], "private-thought");
    }
}
