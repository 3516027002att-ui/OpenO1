//! Domain service for OpenUI Lang documents, atomic Edit Mode merge, read-only
//! UI tool queries (`UiToolRegistry`), and ancestor-verified `@ToAssistant` turns.
//!
//! Security invariants:
//! - Default `Profile::read_only()` forbids `Mutation` and `@Run` and enforces
//!   literal `Query` tool names.
//! - `UiToolRegistry` strictly rejects `shell`, `exec_command`, `shell_command`,
//!   `apply_patch`, `browser`, `computer_use`, and any unregistered tool.
//! - Queries never enter LLM `tool_calls` / `FunctionCallOutput` history (avoids
//!   DeepSeek `ReasoningReplay::ToolHistory` rewriting).
//! - Work-owned OpenUI documents can only read public metadata — never `ReasoningTree`.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use openo1_openui::{
    LibrarySpec, OpenUiError, ParseMode, Profile, StreamParser, builtin_library, merge_patch,
};
use openo1_protocol::{EventMsg, EventScope};
use openo1_storage::{
    OpenUiDocument, OpenUiOwnerKind, OpenUiSurface, Storage, UpsertOpenUiDocument,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chat_engine::{ChatEngine, SendMessageRequest};
use crate::error::{RuntimeError, RuntimeResult};
use crate::event_bus::EventBus;
use crate::interactions::OpenUiPanelSink;

/// Read-only query handler allowed inside OpenUI `Query("tool_name", args)`.
#[async_trait]
pub trait UiToolHandler: Send + Sync {
    fn name(&self) -> &str;
    async fn call(
        &self,
        doc: &OpenUiDocument,
        args: Value,
    ) -> RuntimeResult<Value>;
}

/// Explicit allowlist registry for OpenUI `Query(...)` RPC calls.
pub struct UiToolRegistry {
    handlers: BTreeMap<String, Arc<dyn UiToolHandler>>,
}

impl Default for UiToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl UiToolRegistry {
    pub fn new() -> Self {
        Self {
            handlers: BTreeMap::new(),
        }
    }

    pub fn is_forbidden_tool(name: &str) -> bool {
        matches!(
            name,
            "shell" | "exec_command" | "shell_command" | "apply_patch" | "browser" | "computer_use"
        )
    }

    pub fn register(&mut self, handler: Arc<dyn UiToolHandler>) {
        let name = handler.name().to_owned();
        if Self::is_forbidden_tool(&name) {
            return;
        }
        self.handlers.insert(name, handler);
    }

    pub fn allowed_names(&self) -> Vec<String> {
        self.handlers.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn UiToolHandler>> {
        if Self::is_forbidden_tool(name) {
            return None;
        }
        self.handlers.get(name)
    }
}

struct LibraryInfoTool;

#[async_trait]
impl UiToolHandler for LibraryInfoTool {
    fn name(&self) -> &str {
        "openui.library_info"
    }

    async fn call(&self, _doc: &OpenUiDocument, _args: Value) -> RuntimeResult<Value> {
        let lib = builtin_library();
        Ok(json!({
            "id": lib.id,
            "version": lib.version,
            "component_count": lib.components.len(),
            "components": lib.components.iter().map(|c| &c.name).collect::<Vec<_>>(),
        }))
    }
}

struct DocMetaTool;

#[async_trait]
impl UiToolHandler for DocMetaTool {
    fn name(&self) -> &str {
        "openui.doc_meta"
    }

    async fn call(&self, doc: &OpenUiDocument, _args: Value) -> RuntimeResult<Value> {
        Ok(json!({
            "doc_id": doc.doc_id,
            "title": doc.title,
            "surface": doc.surface.as_str(),
            "library_id": doc.library_id,
            "library_version": doc.library_version,
            "revision": doc.revision,
            "owner_kind": doc.owner_kind.as_str(),
            "updated_at_ms": doc.updated_at_ms,
        }))
    }
}

struct ChatOutlineTool {
    storage: Storage,
}

#[async_trait]
impl UiToolHandler for ChatOutlineTool {
    fn name(&self) -> &str {
        "openui.chat_outline"
    }

    async fn call(&self, doc: &OpenUiDocument, _args: Value) -> RuntimeResult<Value> {
        // Work-scoped documents never gain access to chat outlines or private reasoning trees.
        let Some(chat_id) = doc.chat_id.as_deref() else {
            return Err(RuntimeError::InvalidArgument(
                "openui.chat_outline is only available for chat-scoped documents".into(),
            ));
        };
        let outline = self
            .storage
            .chats()
            .get_chat_outline(chat_id, doc.branch_id.as_deref())
            .await?;
        Ok(serde_json::to_value(outline)?)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PatchStateInput {
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub expected_revision: u64,
    #[serde(default)]
    pub expected_state_revision: Option<u64>,
    pub state_json: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PatchSourceInput {
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub expected_revision: u64,
    #[serde(default)]
    pub expected_source_revision: Option<u64>,
    pub patch_source: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub component_id: Option<String>,
    #[serde(default)]
    pub expected_slice_hash: Option<String>,
    #[serde(default = "default_root_name")]
    pub root_id: String,
}

fn default_root_name() -> String {
    "root".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitEventInput {
    #[serde(default)]
    pub chat_id: Option<String>,
    pub message: String,
    #[serde(default)]
    pub context: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmitEventResponse {
    pub doc_id: String,
    pub chat_id: String,
    pub turn_id: String,
    pub user_node_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueryRpcInput {
    pub doc_id: String,
    #[serde(default)]
    pub chat_id: Option<String>,
    pub tool_name: String,
    #[serde(default = "empty_obj")]
    pub args: Value,
}

fn empty_obj() -> Value {
    json!({})
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryRpcResponse {
    pub doc_id: String,
    pub tool_name: String,
    pub data: Value,
}

pub struct OpenUiService {
    storage: Storage,
    event_bus: Arc<EventBus>,
    ui_tools: Arc<UiToolRegistry>,
    /// Weak handle breaks the `OpenUiService -> ChatEngine -> WorkManager -> Questions -> OpenUiService`
    /// strong `Arc` cycle so runtime shutdown cleanly releases SQLite handles.
    chat_engine: OnceLock<Weak<ChatEngine>>,
}

impl OpenUiService {
    pub fn new(storage: Storage, event_bus: Arc<EventBus>) -> Arc<Self> {
        let mut tools = UiToolRegistry::new();
        tools.register(Arc::new(LibraryInfoTool));
        tools.register(Arc::new(DocMetaTool));
        tools.register(Arc::new(ChatOutlineTool {
            storage: storage.clone(),
        }));
        Arc::new(Self {
            storage,
            event_bus,
            ui_tools: Arc::new(tools),
            chat_engine: OnceLock::new(),
        })
    }

    pub(crate) fn bind_chat_engine(&self, chat_engine: Weak<ChatEngine>) {
        let _ = self.chat_engine.set(chat_engine);
    }

    pub fn library_spec(&self) -> LibrarySpec {
        builtin_library()
    }

    pub fn allowed_tools(&self) -> Vec<String> {
        self.ui_tools.allowed_names()
    }

    fn build_profile(&self) -> Profile {
        Profile::read_only().with_allowed_tools(self.ui_tools.allowed_names())
    }

    pub fn validate_read_only_source(&self, source: &str) -> RuntimeResult<()> {
        let lib = builtin_library();
        let profile = self.build_profile();
        let mut parser = StreamParser::new(ParseMode::OpenUiOnly);
        parser.set_source(source);
        let (_, diags) = openo1_openui::eval::validate_program(
            parser.statements(),
            &lib,
            &profile,
            "root",
        );
        if let Some(fatal) = diags
            .iter()
            .find(|d| d.code == openo1_openui::ErrorCode::NotAllowed)
        {
            return Err(RuntimeError::InvalidArgument(fatal.message.clone()));
        }
        for stmt in parser.statements() {
            if stmt.kind == openo1_openui::StmtKind::Query
                && let Some(tool) = stmt.query_tool.as_deref()
                && UiToolRegistry::is_forbidden_tool(tool)
            {
                return Err(RuntimeError::InvalidArgument(format!(
                    "Query tool '{tool}' is forbidden in read_only mode"
                )));
            }
        }
        Ok(())
    }

    pub async fn get_document(
        &self,
        doc_id: &str,
        chat_id_hint: Option<&str>,
    ) -> RuntimeResult<OpenUiDocument> {
        self.storage
            .openui()
            .get_document(doc_id, chat_id_hint)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "openui_document",
                id: doc_id.to_owned(),
            })
    }

    pub async fn list_chat_documents(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> RuntimeResult<Vec<OpenUiDocument>> {
        Ok(self.storage.openui().list_for_chat(chat_id, branch_id).await?)
    }

    pub async fn list_work_documents(&self, work_id: &str) -> RuntimeResult<Vec<OpenUiDocument>> {
        Ok(self.storage.openui().list_for_work(work_id).await?)
    }

    pub async fn save_document(
        &self,
        scope: EventScope,
        input: UpsertOpenUiDocument,
    ) -> RuntimeResult<OpenUiDocument> {
        self.validate_read_only_source(&input.source_text)?;
        let doc = self.storage.openui().upsert_document(input).await?;
        self.event_bus
            .publish(
                scope,
                EventMsg::OpenUiUpdated {
                    doc_id: doc.doc_id.clone(),
                    owner_kind: doc.owner_kind.as_str().to_owned(),
                    node_id: doc.node_id.clone(),
                    title: doc.title.clone(),
                    surface: doc.surface.as_str().to_owned(),
                    library_id: doc.library_id.clone(),
                    revision: doc.revision,
                    source_revision: doc.source_revision,
                    state_revision: doc.state_revision,
                },
            )
            .await;
        Ok(doc)
    }

    async fn resolve_event_scope(&self, doc: &OpenUiDocument) -> EventScope {
        let project_id = if let Some(cid) = doc.chat_id.as_deref() {
            self.storage
                .chats()
                .get_chat(cid)
                .await
                .ok()
                .flatten()
                .and_then(|c| c.project_id)
        } else if let Some(wid) = doc.work_id.as_deref() {
            self.storage
                .works()
                .get_work(wid)
                .await
                .ok()
                .flatten()
                .and_then(|w| w.project_id)
        } else {
            None
        };
        EventScope {
            project_id,
            chat_id: doc.chat_id.clone(),
            work_id: doc.work_id.clone(),
            worker_id: None,
        }
    }

    pub async fn patch_state(
        &self,
        doc_id: &str,
        input: PatchStateInput,
    ) -> RuntimeResult<OpenUiDocument> {
        // Ensure valid JSON object before storing.
        let parsed: Value = serde_json::from_str(&input.state_json)
            .map_err(|e| RuntimeError::InvalidArgument(format!("invalid state_json: {e}")))?;
        if !parsed.is_object() {
            return Err(RuntimeError::InvalidArgument(
                "state_json must be a JSON object".into(),
            ));
        }
        let expected_state_rev = input
            .expected_state_revision
            .unwrap_or(input.expected_revision);
        let doc = self
            .storage
            .openui()
            .patch_state_cas(
                doc_id,
                input.chat_id.as_deref(),
                expected_state_rev,
                input.state_json,
            )
            .await?;
        let scope = self.resolve_event_scope(&doc).await;
        self.event_bus
            .publish(
                scope,
                EventMsg::OpenUiStateChanged {
                    doc_id: doc.doc_id.clone(),
                    revision: doc.revision,
                    state_revision: doc.state_revision,
                    state_json: doc.state_json.clone(),
                },
            )
            .await;
        Ok(doc)
    }

    pub async fn patch_source(
        &self,
        doc_id: &str,
        input: PatchSourceInput,
    ) -> RuntimeResult<OpenUiDocument> {
        let existing = self
            .get_document(doc_id, input.chat_id.as_deref())
            .await?;
        let expected_source_rev = input
            .expected_source_revision
            .unwrap_or(input.expected_revision);
        if existing.source_revision != expected_source_rev {
            return Err(RuntimeError::conflict(
                "openui_revision_conflict",
                "openui_document",
                doc_id,
                format!(
                    "source_revision mismatch: expected {}, actual {}",
                    expected_source_rev, existing.source_revision
                ),
                json!({
                    "actual_revision": existing.revision,
                    "actual_source_revision": existing.source_revision,
                    "actual_state_revision": existing.state_revision,
                }),
            ));
        }
        let cas = match (
            input.component_id.as_deref(),
            input.expected_slice_hash.as_deref(),
        ) {
            (Some(cid), Some(hash)) => Some((cid, hash)),
            (Some(_), None) | (None, Some(_)) => {
                return Err(RuntimeError::InvalidArgument(
                    "component_id and expected_slice_hash must be provided together".into(),
                ));
            }
            (None, None) => None,
        };
        let merged = merge_patch(&existing.source_text, &input.patch_source, &input.root_id, cas)
            .map_err(|err| match err {
                OpenUiError::SliceHashMismatch {
                    component_id,
                    expected,
                    actual,
                } => RuntimeError::conflict(
                    "openui_slice_hash_mismatch",
                    "openui_document",
                    doc_id,
                    format!("component '{component_id}' changed since annotation was taken"),
                    json!({ "component_id": component_id, "expected": expected, "actual": actual }),
                ),
                other => RuntimeError::InvalidArgument(other.to_string()),
            })?;
        if let Some(parse_err) = merged.diagnostics.iter().find(|d| {
            matches!(
                d.code,
                openo1_openui::ErrorCode::ParseFailed
                    | openo1_openui::ErrorCode::ParseException
                    | openo1_openui::ErrorCode::TooDeep
                    | openo1_openui::ErrorCode::TooLarge
            )
        }) {
            return Err(RuntimeError::InvalidArgument(format!(
                "patch rejected ({}): {}",
                parse_err.code.as_str(),
                parse_err.message
            )));
        }
        self.validate_read_only_source(&merged.source_text)?;

        let doc = self
            .storage
            .openui()
            .patch_source_cas(
                doc_id,
                input.chat_id.as_deref(),
                expected_source_rev,
                merged.source_text,
                input.title,
            )
            .await?;
        let scope = self.resolve_event_scope(&doc).await;
        self.event_bus
            .publish(
                scope,
                EventMsg::OpenUiUpdated {
                    doc_id: doc.doc_id.clone(),
                    owner_kind: doc.owner_kind.as_str().to_owned(),
                    node_id: doc.node_id.clone(),
                    title: doc.title.clone(),
                    surface: doc.surface.as_str().to_owned(),
                    library_id: doc.library_id.clone(),
                    revision: doc.revision,
                    source_revision: doc.source_revision,
                    state_revision: doc.state_revision,
                },
            )
            .await;
        Ok(doc)
    }

    /// Executes a read-only `Query` via the explicit `UiToolRegistry` allowlist.
    /// Never writes into LLM `tool_calls` / `FunctionCallOutput` history.
    pub async fn execute_query(&self, input: QueryRpcInput) -> RuntimeResult<QueryRpcResponse> {
        if UiToolRegistry::is_forbidden_tool(&input.tool_name) {
            return Err(RuntimeError::InvalidArgument(format!(
                "tool '{}' is forbidden in OpenUI read-only queries",
                input.tool_name
            )));
        }
        let Some(handler) = self.ui_tools.get(&input.tool_name) else {
            return Err(RuntimeError::NotFound {
                entity: "openui_tool",
                id: input.tool_name,
            });
        };
        let doc = self
            .get_document(&input.doc_id, input.chat_id.as_deref())
            .await?;
        let data = handler.call(&doc, input.args).await?;
        Ok(QueryRpcResponse {
            doc_id: doc.doc_id,
            tool_name: input.tool_name,
            data,
        })
    }

    /// Submits an `@ToAssistant` interaction as a standard `Role::User` turn after
    /// verifying `(chat_id, branch_id, node_id)` is still on the visible ancestor lineage.
    pub async fn submit_event(
        &self,
        doc_id: &str,
        input: SubmitEventInput,
    ) -> RuntimeResult<SubmitEventResponse> {
        if input.message.trim().is_empty() {
            return Err(RuntimeError::InvalidArgument(
                "event message cannot be empty".into(),
            ));
        }
        let doc = self
            .get_document(doc_id, input.chat_id.as_deref())
            .await?;
        let chat_id = doc.chat_id.clone().ok_or_else(|| {
            RuntimeError::InvalidArgument(
                "@ToAssistant events are only supported for chat-scoped OpenUI documents".into(),
            )
        })?;
        if let (Some(branch_id), Some(node_id)) = (doc.branch_id.as_deref(), doc.node_id.as_deref()) {
            let visible = self
                .storage
                .openui()
                .verify_node_in_visible_lineage(&chat_id, branch_id, node_id)
                .await?;
            if !visible {
                return Err(RuntimeError::conflict(
                    "openui_stale_node",
                    "openui_document",
                    doc_id,
                    "source message node is no longer on the active visible branch",
                    json!({ "chat_id": chat_id, "branch_id": branch_id, "node_id": node_id }),
                ));
            }
        }
        let chat_engine = self
            .chat_engine
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                RuntimeError::Internal("OpenUiService chat_engine not initialized".into())
            })?;
        let content = if let Some(ctx) = input.context
            && !ctx.is_null()
        {
            format!("{}\n\n[UI context: {}]", input.message.trim(), ctx)
        } else {
            input.message.trim().to_owned()
        };
        let resp = chat_engine
            .send_message(
                &chat_id,
                SendMessageRequest {
                    content,
                    expected_branch_id: doc.branch_id.clone(),
                    attachments: Vec::new(),
                    annotations: Vec::new(),
                    reasoning_effort: None,
                    refresh_memory_snapshot: false,
                },
            )
            .await?;
        Ok(SubmitEventResponse {
            doc_id: doc.doc_id,
            chat_id: resp.chat_id,
            turn_id: resp.turn_id,
            user_node_id: resp.user_node.id,
        })
    }
}

#[async_trait]
impl OpenUiPanelSink for OpenUiService {
    async fn persist_panel_openui(
        &self,
        scope: EventScope,
        doc_id: Option<String>,
        title: String,
        source_text: String,
        surface: String,
        library: Option<String>,
    ) -> RuntimeResult<openo1_protocol::PanelContent> {
        let lib_spec = builtin_library();
        let owner_kind = if scope.work_id.is_some() {
            OpenUiOwnerKind::Work
        } else {
            OpenUiOwnerKind::ChatCanvas
        };
        let surf = OpenUiSurface::parse(&surface);
        let branch_id = if let Some(cid) = scope.chat_id.as_deref()
            && scope.work_id.is_none()
        {
            self.storage
                .chats()
                .get_chat(cid)
                .await?
                .map(|c| c.active_branch_id)
        } else {
            None
        };
        let chat_id = if owner_kind == OpenUiOwnerKind::Work {
            None
        } else {
            scope.chat_id.clone()
        };
        let work_id = if owner_kind == OpenUiOwnerKind::Work {
            scope.work_id.clone()
        } else {
            None
        };
        let doc = self
            .save_document(
                scope,
                UpsertOpenUiDocument {
                    doc_id,
                    owner_kind,
                    chat_id,
                    branch_id,
                    node_id: None,
                    work_id,
                    title: title.clone(),
                    surface: surf,
                    library_id: library.unwrap_or(lib_spec.id),
                    library_version: lib_spec.version,
                    source_text,
                    state_json: None,
                    saved_queries_json: None,
                },
            )
            .await?;
        Ok(openo1_protocol::PanelContent::OpenUi {
            doc_id: doc.doc_id,
            title: doc.title,
            surface: doc.surface.as_str().to_owned(),
            library: doc.library_id,
            mode: "read_only".into(),
            revision: doc.revision,
        })
    }
}
