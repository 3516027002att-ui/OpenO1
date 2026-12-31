//! The model names a receipt, never a blob. The provisional assistant ID
//! becomes a normal node ID on commit and disappears on cancellation.
use super::*;
use openo1_storage::Project;
use openo1_tools::ArchivedToolOutput;
use std::sync::Mutex;

/// A compact identity for the grants that produced a receipt. Never put a
/// local path or the full domain policy into every assistant tool call.
pub(crate) fn chat_tool_scope(project: Option<&Project>) -> String {
    let Some(project) = project else {
        return String::new();
    };
    let binding = serde_json::to_vec(&(
        "chat-tools-v1",
        &project.id,
        project.created_at_ms,
        project.workspace_mode,
        &project.workspace_path,
        &project.capability_policy,
    ))
    .expect("project tool configuration consists only of JSON values");
    openo1_storage::sha256::sha256_hex(&binding)
}

/// These tools already page their own live sources, or return a derived
/// window. Old builds sometimes archived them, losing the original grant.
pub(crate) fn live_result(tool: &str) -> bool {
    matches!(
        tool,
        "read_tool_output"
            | "request_tools"
            | "inspect_work"
            | "memory_recall"
            | "save_explicit_memory"
            | "ask_user"
            | "set_work_permission"
            | "emit_milestone"
            | "loop"
            | "list_skills"
            | "read_skill"
    )
}

pub(crate) enum TimelineEntry {
    Text(String),
    Answer(String),
    Milestone(String),
    Tools { start: usize, end: usize },
}

pub(crate) struct TurnReceipts {
    pub(crate) node_id: String,
    pub(crate) scope: String,
    calls: Mutex<Vec<Value>>,
    timeline: Mutex<Vec<TimelineEntry>>,
}

impl TurnReceipts {
    pub(crate) fn new(scope: String) -> Self {
        Self {
            node_id: openo1_storage::time::new_id("node"),
            scope,
            calls: Mutex::new(Vec::new()),
            timeline: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn push_text(&self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let mut timeline = self
            .timeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(TimelineEntry::Text(prev)) = timeline.last_mut() {
            if !prev.is_empty() {
                prev.push_str("\n\n");
            }
            prev.push_str(&text);
        } else {
            timeline.push(TimelineEntry::Text(text));
        }
    }

    pub(crate) fn push_answer(&self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let mut timeline = self
            .timeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        timeline.push(TimelineEntry::Answer(text));
    }

    pub(crate) fn has_explicit_answer(&self) -> bool {
        self.timeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|entry| matches!(entry, TimelineEntry::Answer(t) if !t.trim().is_empty()))
    }

    pub(crate) fn push_milestone(&self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let mut timeline = self
            .timeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        timeline.push(TimelineEntry::Milestone(text));
    }

    pub(crate) fn push(&self, receipt: Value) -> usize {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = calls.len();
        calls.push(receipt);
        drop(calls);

        let mut timeline = self
            .timeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(TimelineEntry::Tools { end, .. }) = timeline.last_mut()
            && *end == index
        {
            *end = index + 1;
        } else {
            timeline.push(TimelineEntry::Tools {
                start: index,
                end: index + 1,
            });
        }
        index
    }

    pub(crate) fn take_with_timeline(&self) -> (Vec<Value>, Vec<TimelineEntry>) {
        let calls = std::mem::take(
            &mut *self
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let timeline = std::mem::take(
            &mut *self
                .timeline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        (calls, timeline)
    }
}

pub(super) struct ReadToolOutput {
    storage: Storage,
    chat_id: String,
    project_id: Option<String>,
    branch_id: String,
    user_node_id: Option<String>,
    current: Option<Arc<TurnReceipts>>,
    // At most one partially read archive per running Chat turn. Reusing the
    // decoded string avoids quadratic I/O on successive UTF-8 windows.
    partial: tokio::sync::Mutex<Option<(String, ArchivedToolOutput)>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    node_id: String,
    index: usize,
    #[serde(default)]
    start_byte: usize,
}

fn unavailable() -> ToolError {
    ToolError::RespondToModel(
        "No matching stored tool output on the current visible Chat branch.".into(),
    )
}

impl ReadToolOutput {
    pub(super) fn new(bindings: &ChatToolBindings, current: Option<Arc<TurnReceipts>>) -> Self {
        Self {
            storage: bindings.storage.clone(),
            chat_id: bindings.chat_id.clone(),
            project_id: bindings.project_id.clone(),
            branch_id: bindings.branch_id.clone(),
            user_node_id: bindings.user_node_id.clone(),
            current,
            partial: tokio::sync::Mutex::new(None),
        }
    }

    async fn receipt(&self, args: &ReadArgs) -> Result<Value, ToolError> {
        if let Some(turn) = self.current.as_ref().filter(|t| t.node_id == args.node_id) {
            let chat = self
                .storage
                .chats()
                .get_chat(&self.chat_id)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?;
            if self.user_node_id.is_none()
                || chat.active_branch_id != self.branch_id
                || chat.active_leaf_node_id != self.user_node_id
                || chat.project_id != self.project_id
            {
                return Err(unavailable());
            }
            return turn
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(args.index)
                .cloned()
                .ok_or_else(unavailable);
        }
        self.storage
            .chats()
            .visible_tool_receipt(
                &self.chat_id,
                &self.branch_id,
                self.project_id.as_deref(),
                &args.node_id,
                args.index,
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)
    }

    async fn checked_receipt(&self, args: &ReadArgs) -> Result<Value, ToolError> {
        let receipt = self.receipt(args).await?;
        let tool = receipt
            .get("tool_name")
            .and_then(Value::as_str)
            .ok_or_else(unavailable)?;
        if live_result(tool) {
            return Err(unavailable());
        }
        if let Some(scope) = receipt.get("tool_scope").and_then(Value::as_str) {
            // A project may have been rebound or its permissions changed
            // during the current turn, even if the branch head is identical.
            let project = match &self.project_id {
                None => None,
                Some(id) => Some(
                    self.storage
                        .projects()
                        .get_project(id)
                        .await
                        .map_err(|_| unavailable())?
                        .ok_or_else(unavailable)?,
                ),
            };
            if scope != chat_tool_scope(project.as_ref())
                || self
                    .current
                    .as_ref()
                    .is_some_and(|turn| turn.scope != scope)
            {
                return Err(unavailable());
            }
        }
        Ok(receipt)
    }

    async fn read_archive(&self, id: &str) -> Result<ArchivedToolOutput, ToolError> {
        let meta = self
            .storage
            .settings()
            .get_artifact_meta(id)
            .await
            .map_err(|_| unavailable())?
            .filter(|m| {
                m.kind == "raw_tool_output" && id.strip_prefix("art_") == Some(m.sha256.as_str())
            })
            .ok_or_else(unavailable)?;
        let store = self.storage.artifacts().clone();
        tokio::task::spawn_blocking(move || {
            let bytes = store
                .read_bytes(&meta.artifact_id)
                .map_err(|_| unavailable())?;
            if bytes.len() as u64 != meta.byte_len
                || openo1_storage::sha256::sha256_hex(&bytes) != meta.sha256
            {
                return Err(unavailable());
            }
            serde_json::from_slice(&bytes).map_err(|_| unavailable())
        })
        .await
        .map_err(|_| unavailable())?
    }
}

#[async_trait]
impl ToolHandler for ReadToolOutput {
    fn name(&self) -> &'static str {
        "read_tool_output"
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().into(),
            description: "Read an archived result from this turn or a visible ancestor under the same project and permissions. Use the ORIGINAL node_id and 0-based index, following next_byte with start_byte. Use memory_recall and inspect_work directly for live records. Never repeat a side effect to recover a missing result.".into(),
            parameters: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "node_id":{"type":"string"},
                    "index":{"type":"integer","minimum":0},
                    "start_byte":{"type":"integer","minimum":0}
                },
                "required":["node_id","index"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }
    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }
    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::LocalStoreRead
    }
    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ReadArgs = parse_fn_args(self.name(), &invocation.payload)?;
        // Serialize reads only for this turn so concurrent pages do not each
        // allocate a complete archive. Check the live grant after waiting.
        let mut slot = self.partial.lock().await;
        let receipt = self.checked_receipt(&args).await?;
        if let Some(tool) = receipt.get("tool_name").and_then(Value::as_str)
            && !openo1_tools::capability::workspace_tool_allowed(
                tool,
                &invocation.context.capability_policy,
            )
        {
            return Err(unavailable());
        }
        let Some(id) = receipt
            .get("raw_artifact_ref")
            .and_then(Value::as_str)
            .filter(|_| receipt.get("tool_scope").is_some_and(Value::is_string))
        else {
            let preview = receipt
                .get("output_preview")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Ok(ToolResult::ok(format!(
                "Preview only. No verifiable original is available.\n{preview}"
            )));
        };
        if slot.as_ref().is_none_or(|(key, _)| key != id) {
            slot.take();
            let value = self.read_archive(id).await?;
            if self.checked_receipt(&args).await? != receipt {
                return Err(unavailable());
            }
            *slot = Some((id.to_owned(), value));
        }
        let (_, original) = slot.as_ref().ok_or_else(unavailable)?;
        if receipt.get("call_id").and_then(Value::as_str) != Some(original.call_id.as_str())
            || receipt.get("tool_name").and_then(Value::as_str) != Some(original.tool_name.as_str())
        {
            slot.take();
            return Err(unavailable());
        }
        let (text, more) = original.page(args.start_byte, invocation.context.truncation_policy)?;
        if !more {
            slot.take();
        }
        Ok(ToolResult::ok(text))
    }
}
