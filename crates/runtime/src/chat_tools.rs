use std::sync::Arc;

use async_trait::async_trait;
use openo1_heraclitus::WorkInjection;
use openo1_protocol::BudgetMode;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ReasoningEffort;
use openo1_storage::RecallEntityKind;
use openo1_storage::RecallRequest;
use openo1_storage::Storage;
use openo1_storage::WorkCallbackPolicy;
use openo1_tools::ApprovalRequirement;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::FunctionToolSpec;
use openo1_tools::MutationDomain;
use openo1_tools::ToolError;
use openo1_tools::ToolHandler;
use openo1_tools::ToolInvocation;
use openo1_tools::ToolPayload;
use openo1_tools::ToolRegistry;
use openo1_tools::ToolResult;
use openo1_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::event_bus::EventBus;
use crate::memory_service::MemoryService;
use crate::memory_service::SaveExplicitMemoryInput;
use crate::memory_service::SaveExplicitMemoryOutcome;
use crate::work_manager::StartWorkRequest;
use crate::work_manager::WorkDispatchSpec;
use crate::work_manager::WorkManager;

/// Context shared by all Chat-native domain tools for a single Chat turn.
#[derive(Clone)]
pub struct ChatToolBindings {
    pub chat_id: String,
    pub execution_tier: OrchestrationProfileKind,
    pub project_id: Option<String>,
    pub branch_id: String,
    pub turn_id: String,
    pub user_node_id: Option<String>,
    pub storage: Storage,
    pub event_bus: Arc<EventBus>,
    pub memory_service: Arc<MemoryService>,
    pub work_manager: Arc<WorkManager>,
}

/// Registers all 7 Chat-native tools (`memory_recall`, `save_explicit_memory`, `react_to_message`,
/// `spawn_work`, `inspect_work`, `steer_work`, `cancel_work`) into `registry`.
pub fn register_chat_native_tools(registry: &mut ToolRegistry, bindings: ChatToolBindings) {
    registry.register(Arc::new(MemoryRecallTool {
        memory: Arc::clone(&bindings.memory_service),
    }));
    registry.register(Arc::new(SaveExplicitMemoryTool {
        chat_id: bindings.chat_id.clone(),
        user_node_id: bindings.user_node_id.clone(),
        memory: Arc::clone(&bindings.memory_service),
    }));
    registry.register(Arc::new(ReactToMessageTool {
        chat_id: bindings.chat_id.clone(),
        branch_id: bindings.branch_id.clone(),
        default_node_id: bindings.user_node_id.clone(),
        storage: bindings.storage.clone(),
        event_bus: Arc::clone(&bindings.event_bus),
    }));
    registry.register(Arc::new(SpawnWorkTool {
        chat_id: bindings.chat_id.clone(),
        execution_tier: bindings.execution_tier,
        project_id: bindings.project_id.clone(),
        user_node_id: bindings.user_node_id.clone(),
        default_batch_id: bindings.turn_id.clone(),
        work_manager: Arc::clone(&bindings.work_manager),
    }));
    registry.register(Arc::new(InspectWorkTool {
        chat_id: bindings.chat_id.clone(),
        work_manager: Arc::clone(&bindings.work_manager),
    }));
    registry.register(Arc::new(SteerWorkTool {
        work_manager: Arc::clone(&bindings.work_manager),
    }));
    registry.register(Arc::new(CancelWorkTool {
        work_manager: bindings.work_manager,
    }));
}

fn parse_fn_args<T: for<'de> Deserialize<'de>>(
    tool: &str,
    payload: &ToolPayload,
) -> Result<T, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(format!(
            "{tool} expects JSON function arguments"
        )));
    };
    serde_json::from_str(arguments)
        .map_err(|e| ToolError::RespondToModel(format!("invalid {tool} arguments: {e}")))
}

// ---------------------------------------------------------------------------
// 1. memory_recall (WAL parallel read on Interactive Chat lane, strict Chat isolation)
// ---------------------------------------------------------------------------

struct MemoryRecallTool {
    memory: Arc<MemoryService>,
}

#[derive(Deserialize)]
struct MemoryRecallArgs {
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    scope_id: Option<String>,
    #[serde(default)]
    layers: Vec<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl ToolHandler for MemoryRecallTool {
    fn name(&self) -> &'static str {
        "memory_recall"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "memory_recall".to_string(),
            description: "Recalls full details from the user's personal memory layers (L-A1/L-A2/L-P1/L-P2/L-P3), thinking threads, and past chat messages via direct anchor handles (`[mem:a2_xxxx]`, `[mem:p2_xxxx]`, `[mem:p3_xxxx]`, node IDs) and/or CJK/English hybrid FTS5 search.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "refs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Anchor handles (e.g. `mem:a2_...`, `mem:p3_...`) or node IDs to resolve directly."
                    },
                    "query": {
                        "type": "string",
                        "description": "Free-text search query (supports Chinese, English, and code identifiers)."
                    },
                    "scope_id": {
                        "type": "string",
                        "description": "Optional chat_id or thread_id filter."
                    },
                    "layers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional layer filter (e.g. `L-A2`, `L-P2`, `L-P3`)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 30,
                        "description": "Maximum hits to return (default 10)."
                    }
                },
                "additionalProperties": false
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
        let args: MemoryRecallArgs = parse_fn_args("memory_recall", &invocation.payload)?;
        if args.refs.is_empty() && args.query.as_deref().is_none_or(|q| q.trim().is_empty()) {
            return Err(ToolError::RespondToModel(
                "memory_recall requires at least one entry in `refs` or a non-empty `query`"
                    .to_string(),
            ));
        }

        let hits = self
            .memory
            .recall_for_chat(RecallRequest {
                refs: args.refs,
                query: args.query,
                entity_kinds: vec![
                    RecallEntityKind::Memory,
                    RecallEntityKind::ChatNode,
                    RecallEntityKind::ThinkingEntry,
                ],
                scope_id: args.scope_id,
                layers: args.layers,
                limit: args.limit.unwrap_or(10).clamp(1, 30),
                fallback_relaxed_or: true,
            })
            .await
            .map_err(|e| ToolError::RespondToModel(format!("memory_recall failed: {e}")))?;

        if hits.is_empty() {
            return Ok(ToolResult::ok(
                "No matching personal memories or past chat messages found.",
            ));
        }

        let mut lines = Vec::with_capacity(hits.len());
        for hit in &hits {
            let anchor = hit
                .anchor_handle
                .as_deref()
                .map(|a| format!("[{a}] "))
                .unwrap_or_default();
            lines.push(format!(
                "- {anchor}({} | {} | id={} | score={}bps) {}: {}",
                hit.entity_kind.as_str(),
                hit.layer,
                hit.entity_id,
                hit.relevance_bps,
                hit.title,
                openo1_protocol::take_bytes_at_char_boundary(&hit.content, 800)
            ));
        }
        Ok(ToolResult::ok_with_metadata(
            lines.join("\n"),
            json!({ "hits_count": hits.len() }),
        ))
    }
}

// ---------------------------------------------------------------------------
// 2. save_explicit_memory (Real-time L-A2 Append-Only + Conflict Protection)
// ---------------------------------------------------------------------------

struct SaveExplicitMemoryTool {
    chat_id: String,
    user_node_id: Option<String>,
    memory: Arc<MemoryService>,
}

#[derive(Deserialize)]
struct SaveExplicitMemoryArgs {
    #[serde(default)]
    title: String,
    summary_text: String,
    #[serde(default)]
    detail_text: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    supersede_memory_id: Option<String>,
}

#[async_trait]
impl ToolHandler for SaveExplicitMemoryTool {
    fn name(&self) -> &'static str {
        "save_explicit_memory"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "save_explicit_memory".to_string(),
            description: "Persists an explicit user-requested fact or preference into the active L-A2 pinned memory track (Append-Only version chain). Never silently overwrites L-A1 or user-locked entries; emits a conflict notification instead.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short memorable title." },
                    "summary_text": { "type": "string", "description": "Concise fact to remember verbatim." },
                    "detail_text": { "type": "string", "description": "Optional additional context." },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "supersede_memory_id": { "type": "string", "description": "Optional existing L-A2 memory ID or anchor handle (`mem:a2_...`) to supersede with a new version." }
                },
                "required": ["summary_text"],
                "additionalProperties": false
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
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: SaveExplicitMemoryArgs =
            parse_fn_args("save_explicit_memory", &invocation.payload)?;
        let outcome = self
            .memory
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: args.title,
                summary_text: args.summary_text,
                detail_text: args.detail_text,
                tags: args.tags,
                supersede_memory_id: args.supersede_memory_id,
                source_chat_id: Some(self.chat_id.clone()),
                source_node_range: self.user_node_id.clone(),
            })
            .await
            .map_err(|e| ToolError::RespondToModel(format!("save_explicit_memory failed: {e}")))?;

        match outcome {
            SaveExplicitMemoryOutcome::Created(entry) => Ok(ToolResult::ok_with_metadata(
                format!(
                    "Saved L-A2 explicit memory [{}] (id={}, v{}): {}",
                    entry.anchor_handle, entry.id, entry.version, entry.summary_text
                ),
                json!({ "memory_id": entry.id, "anchor": entry.anchor_handle, "action": "created" }),
            )),
            SaveExplicitMemoryOutcome::Updated(entry) => Ok(ToolResult::ok_with_metadata(
                format!(
                    "Updated L-A2 explicit memory [{}] (id={}, v{}): {}",
                    entry.anchor_handle, entry.id, entry.version, entry.summary_text
                ),
                json!({ "memory_id": entry.id, "anchor": entry.anchor_handle, "action": "updated" }),
            )),
            SaveExplicitMemoryOutcome::ConflictDetected {
                existing_memory_id,
                existing_layer,
                existing_anchor,
                reason,
            } => Ok(ToolResult::ok_with_metadata(
                format!(
                    "Memory conflict detected with existing {} [{}] ({}): {}. User has been notified to confirm in Memory Center.",
                    existing_layer.as_str(),
                    existing_anchor,
                    existing_memory_id,
                    reason
                ),
                json!({
                    "action": "conflict_detected",
                    "existing_memory_id": existing_memory_id,
                    "existing_layer": existing_layer.as_str(),
                }),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. react_to_message (Emoji reactions on chat nodes, PRD §3.3)
// ---------------------------------------------------------------------------

struct ReactToMessageTool {
    chat_id: String,
    branch_id: String,
    default_node_id: Option<String>,
    storage: Storage,
    event_bus: Arc<EventBus>,
}

#[derive(Deserialize)]
struct ReactArgs {
    emoji: String,
    #[serde(default)]
    node_id: Option<String>,
}

#[async_trait]
impl ToolHandler for ReactToMessageTool {
    fn name(&self) -> &'static str {
        "react_to_message"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "react_to_message".to_string(),
            description: "Attaches an emoji reaction (e.g. 👍, 🎉, 🤔, 💩) directly to a user message node when natural in conversation.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "emoji": { "type": "string", "description": "Emoji character(s) to react with." },
                    "node_id": { "type": "string", "description": "Target message node_id (defaults to the current user message)." }
                },
                "required": ["emoji"],
                "additionalProperties": false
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
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ReactArgs = parse_fn_args("react_to_message", &invocation.payload)?;
        let node_id = args
            .node_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.default_node_id.clone())
            .ok_or_else(|| {
                ToolError::RespondToModel("no target message node_id available to react to".into())
            })?;
        let reactions = self
            .storage
            .chats()
            .add_reaction(
                &self.chat_id,
                &node_id,
                args.emoji.clone(),
                "assistant".into(),
            )
            .await
            .map_err(|e| ToolError::RespondToModel(format!("react_to_message failed: {e}")))?;

        self.event_bus
            .publish(
                EventScope {
                    project_id: None,
                    chat_id: Some(self.chat_id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: self.chat_id.clone(),
                    node_id: node_id.clone(),
                    branch_id: self.branch_id.clone(),
                    kind: "reaction_added".to_string(),
                },
            )
            .await;

        Ok(ToolResult::ok_with_metadata(
            format!("Reacted with {} on node {}", args.emoji, node_id),
            json!({ "node_id": node_id, "reaction_count": reactions.len() }),
        ))
    }
}

// ---------------------------------------------------------------------------
// 4. spawn_work (Launch L3 child Work with strict WorkDispatchSpec isolation + Decision C)
// ---------------------------------------------------------------------------

struct SpawnWorkTool {
    chat_id: String,
    execution_tier: OrchestrationProfileKind,
    project_id: Option<String>,
    user_node_id: Option<String>,
    default_batch_id: String,
    work_manager: Arc<WorkManager>,
}

#[derive(Deserialize)]
struct SpawnWorkArgs {
    #[serde(default)]
    title: String,
    prompt: String,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    context_brief: Option<String>,
    #[serde(default)]
    constraints: Vec<String>,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    artifact_ids: Vec<String>,
    #[serde(default)]
    execution_tier: Option<OrchestrationProfileKind>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    budget_mode: Option<BudgetMode>,
    #[serde(default)]
    notify_policy: Option<WorkCallbackPolicy>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    allow_computer_use: Option<bool>,
}

#[test]
fn spawn_work_rejects_unknown_tiers_and_efforts_instead_of_falling_back() {
    let parse = |json: &str| serde_json::from_str::<SpawnWorkArgs>(json);
    assert!(parse(r#"{"prompt":"p"}"#).unwrap().execution_tier.is_none());
    assert_eq!(parse(r#"{"prompt":"p","execution_tier":"standard"}"#).unwrap().execution_tier,
        Some(OrchestrationProfileKind::Standard));
    assert_eq!(parse(r#"{"prompt":"p","execution_tier":"deep_research"}"#).unwrap().execution_tier,
        Some(OrchestrationProfileKind::Pro));
    assert!(parse(r#"{"prompt":"p","execution_tier":"prof"}"#).is_err());
    assert!(parse(r#"{"prompt":"p","reasoning_effort":"hi"}"#).is_err());
}

#[async_trait]
impl ToolHandler for SpawnWorkTool {
    fn name(&self) -> &'static str {
        "spawn_work"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "spawn_work".to_string(),
            description: "Spawns an asynchronous background Work. Standard is single-agent, Boost uses a coordinator with at most one specialist and independent verification, and Pro uses the dynamic multi-agent path. Work is isolated from personal memory, so include relevant task context explicitly in `context_brief`.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short task title for sidebar & tracking." },
                    "prompt": { "type": "string", "description": "Full self-contained instructions for the Work." },
                    "objective": { "type": "string", "description": "Clear goal statement." },
                    "context_brief": { "type": "string", "description": "Relevant curated background context (Work does not see personal memory)." },
                    "constraints": { "type": "array", "items": { "type": "string" } },
                    "acceptance_criteria": { "type": "array", "items": { "type": "string" } },
                    "artifact_ids": { "type": "array", "items": { "type": "string" } },
                    "execution_tier": { "type": "string", "enum": ["standard", "boost", "pro"], "description": "Omit to inherit this Chat turn's execution tier. Set explicitly only to override it." },
                    "reasoning_effort": { "type": "string", "enum": ["low", "medium", "high"] },
                    "budget_mode": { "type": "object", "description": "Optional BudgetMode (`{mode:'total_tokens', limit:200000}`, `{mode:'output_tokens', limit:40000}`, or `{mode:'unlimited'}`)." },
                    "notify_policy": { "type": "string", "enum": ["report_on_complete", "report_on_milestone", "silent_inbox"], "description": "Subagent-to-Chat reporting policy override." },
                    "batch_id": { "type": "string", "description": "Optional sibling batch ID for fan-in reporting." },
                    "allow_computer_use": { "type": "boolean", "description": "Explicit opt-in if the Work needs Windows desktop Computer-Use." }
                },
                "required": ["prompt"],
                "additionalProperties": false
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
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: SpawnWorkArgs = parse_fn_args("spawn_work", &invocation.payload)?;
        let execution_tier = args.execution_tier.unwrap_or(self.execution_tier);

        let dispatch_spec = if args.objective.is_some()
            || args.context_brief.is_some()
            || !args.constraints.is_empty()
            || !args.acceptance_criteria.is_empty()
            || !args.artifact_ids.is_empty()
        {
            Some(WorkDispatchSpec {
                objective: args.objective.unwrap_or_default(),
                context_brief: args.context_brief.unwrap_or_default(),
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                artifact_ids: args.artifact_ids,
            })
        } else {
            None
        };

        let batch_id = args
            .batch_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_batch_id.clone());

        let record = self
            .work_manager
            .create_work(StartWorkRequest {
                project_id: self.project_id.clone(),
                parent_chat_id: Some(self.chat_id.clone()),
                parent_node_id: self.user_node_id.clone(),
                batch_id: Some(batch_id.clone()),
                title: args.title,
                prompt: args.prompt,
                dispatch_spec,
                execution_tier: Some(execution_tier),
                reasoning_effort: args.reasoning_effort,
                budget_mode: args.budget_mode.unwrap_or_default(),
                callback_policy: args.notify_policy.unwrap_or_default(),
                capability_policy_override: None,
                allow_computer_use: args.allow_computer_use,
                workflow_json: None,
                workdir_override: None,
                max_turns_override: None,
            })
            .await
            .map_err(|e| ToolError::RespondToModel(format!("spawn_work failed: {e}")))?;

        Ok(ToolResult::ok_with_metadata(
            format!(
                "Spawned background Work '{}' (work_id={}, tier={:?}, status={}, batch_id={}, notify_policy={}). It will run asynchronously and report back automatically.",
                record.title,
                record.id,
                record.execution_tier,
                record.status.as_str(),
                batch_id,
                record.callback_policy.as_str()
            ),
            json!({
                "work_id": record.id,
                "status": record.status.as_str(),
                "batch_id": batch_id,
            }),
        ))
    }
}

// ---------------------------------------------------------------------------
// 5. inspect_work
// ---------------------------------------------------------------------------

struct InspectWorkTool {
    chat_id: String,
    work_manager: Arc<WorkManager>,
}

#[derive(Deserialize)]
struct InspectWorkArgs {
    #[serde(default)]
    work_id: Option<String>,
}

#[async_trait]
impl ToolHandler for InspectWorkTool {
    fn name(&self) -> &'static str {
        "inspect_work"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "inspect_work".to_string(),
            description: "Inspects the live status, phase, token usage, summary, and diff counts of a spawned background Work (or lists all Works spawned from this Chat when `work_id` is omitted).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "description": "Optional specific work_id to inspect." }
                },
                "additionalProperties": false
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
        let args: InspectWorkArgs = parse_fn_args("inspect_work", &invocation.payload)?;
        if let Some(work_id) = args.work_id.filter(|s| !s.trim().is_empty()) {
            let work = self
                .work_manager
                .get_work(&work_id)
                .await
                .map_err(|e| ToolError::RespondToModel(format!("inspect_work failed: {e}")))?;
            let diff_count = self
                .work_manager
                .get_work_diff(&work_id)
                .await
                .map(|d| d.files.len())
                .unwrap_or(0);
            let out = json!({
                "work_id": work.id,
                "title": work.title,
                "status": work.status.as_str(),
                "phase": work.phase,
                "execution_tier": work.execution_tier,
                "usage": work.usage,
                "diff_files_count": diff_count,
                "summary": work.summary,
                "error_message": work.error_message,
            });
            return Ok(ToolResult::ok(
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
            ));
        }

        let works = self
            .work_manager
            .list_works(None, Some(&self.chat_id), None, 20)
            .await
            .map_err(|e| ToolError::RespondToModel(format!("inspect_work list failed: {e}")))?;
        if works.is_empty() {
            return Ok(ToolResult::ok(
                "No child Works have been spawned in this Chat yet.",
            ));
        }
        let items: Vec<Value> = works
            .into_iter()
            .map(|w| {
                json!({
                    "work_id": w.id,
                    "title": w.title,
                    "status": w.status.as_str(),
                    "phase": w.phase,
                    "summary": w.summary,
                })
            })
            .collect();
        Ok(ToolResult::ok(
            serde_json::to_string_pretty(&items).unwrap_or_else(|_| json!(items).to_string()),
        ))
    }
}

// ---------------------------------------------------------------------------
// 6. steer_work
// ---------------------------------------------------------------------------

struct SteerWorkTool {
    work_manager: Arc<WorkManager>,
}

#[derive(Deserialize)]
struct SteerWorkArgs {
    work_id: String,
    message: String,
    #[serde(default)]
    artifact_ids: Vec<String>,
    #[serde(default)]
    target_worker_id: Option<String>,
}

#[async_trait]
impl ToolHandler for SteerWorkTool {
    fn name(&self) -> &'static str {
        "steer_work"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "steer_work".to_string(),
            description: "Sends mid-flight steering guidance and/or additional artifact IDs to a currently running background Work.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string" },
                    "message": { "type": "string", "description": "Steering or correction guidance." },
                    "artifact_ids": { "type": "array", "items": { "type": "string" } },
                    "target_worker_id": { "type": "string" }
                },
                "required": ["work_id", "message"],
                "additionalProperties": false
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
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: SteerWorkArgs = parse_fn_args("steer_work", &invocation.payload)?;
        self.work_manager
            .inject_work(
                &args.work_id,
                WorkInjection {
                    message: args.message,
                    artifact_ids: args.artifact_ids,
                    target_worker_id: args.target_worker_id,
                },
            )
            .await
            .map_err(|e| ToolError::RespondToModel(format!("steer_work failed: {e}")))?;
        Ok(ToolResult::ok(format!(
            "Delivered steering injection to running Work '{}'",
            args.work_id
        )))
    }
}

// ---------------------------------------------------------------------------
// 7. cancel_work
// ---------------------------------------------------------------------------

struct CancelWorkTool {
    work_manager: Arc<WorkManager>,
}

#[derive(Deserialize)]
struct CancelWorkArgs {
    work_id: String,
}

#[async_trait]
impl ToolHandler for CancelWorkTool {
    fn name(&self) -> &'static str {
        "cancel_work"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "cancel_work".to_string(),
            description:
                "Cancels a running or queued background Work cleanly and releases its resources."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string" }
                },
                "required": ["work_id"],
                "additionalProperties": false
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
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: CancelWorkArgs = parse_fn_args("cancel_work", &invocation.payload)?;
        let updated = self
            .work_manager
            .cancel_work(&args.work_id)
            .await
            .map_err(|e| ToolError::RespondToModel(format!("cancel_work failed: {e}")))?;
        Ok(ToolResult::ok(format!(
            "Work '{}' is now {}",
            updated.id,
            updated.status.as_str()
        )))
    }
}
