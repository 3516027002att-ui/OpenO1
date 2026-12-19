use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use openo1_core::ApprovalBroker;
use openo1_core::ApprovalContext;
use openo1_core::ContextManager;
use openo1_core::TurnHook;
use openo1_core::TurnParams;
use openo1_core::run_turn_with_hooks;
use openo1_protocol::CapabilityKind;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::ContentItem;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::ImageDetail;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::TurnAbortReason;
use openo1_protocol::take_bytes_at_char_boundary;
use openo1_storage::AppendChatNode;
use openo1_storage::Chat;
use openo1_storage::ChatNode;
use openo1_storage::ChatNodeMutationOutcome;
use openo1_storage::ChatNodeWindow;
use openo1_storage::ChatOutlineItem;
use openo1_storage::ChatRevertOutcome;
use openo1_storage::ChatRole;
use openo1_storage::ChatTreeView;
use openo1_storage::CreateChat;
use openo1_storage::CreateWorkNotification;
use openo1_storage::DreamState;
use openo1_storage::InlineAnnotation;
use openo1_storage::MemoryLayer;
use openo1_storage::MemoryStatus;
use openo1_storage::NodeReaction;
use openo1_storage::Project;
use openo1_storage::Storage;
use openo1_storage::ThinkingThreadStatus;
use openo1_storage::UpdateChat;
use openo1_storage::WorkCallbackPolicy;
use openo1_storage::WorkNotification;
use openo1_storage::WorkNotificationKind;
use openo1_storage::WorkNotificationStatus;
use openo1_storage::WorkspaceMode;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ExecutionTier;
use openo1_tools::RawOutputRecorder;
use openo1_tools::ResourcePriority;
use openo1_tools::SessionApprovals;
use openo1_tools::ToolCall;
use openo1_tools::ToolCallRuntime;
use openo1_tools::ToolContext;
use openo1_tools::ToolResult;
use openo1_tools::ToolRouter;
use openo1_tools::handlers::ApplyPatchHandler;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::chat_tools::ChatToolBindings;
use crate::chat_tools::register_chat_native_tools;
use crate::dream::DreamEngine;
use crate::error::RuntimeError;
use crate::error::RuntimeResult;
use crate::event_bus::EventBus;
use crate::event_bus::now_epoch_ms;
use crate::lifecycle::TaskPermit;
use crate::memory_service::MemoryService;
use crate::model_pool::ModelPool;
use crate::model_pool::ROLE_CHAT;
use crate::work_manager::WorkCompletionObserver;
use crate::work_manager::WorkManager;
use crate::work_manager::WorkReportEvent;

mod branch_context;
#[cfg(test)]
mod stream_tests;
use branch_context::{BranchContextCache, BranchSlot, KEEP_LAST_ITEMS};

pub const DEFAULT_ZONE1_IDLE_REFRESH_MS: u64 = 15 * 60 * 1000;
const LA2_INLINE_BYTE_BUDGET: usize = 8_192;
const MAX_CHAT_HISTORY_TOKENS: usize = 100_000;
const MAX_CHAT_TOOL_TURNS: usize = 16;

/// Session-locked Zone 1 personal memory snapshot for Prefix-Cache stability (PRD §4.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone1Snapshot {
    pub version: u64,
    pub locked_at_ms: u64,
    pub rendered_text: String,
    pub la1_count: usize,
    pub la2_inline_count: usize,
    pub la2_handle_only_count: usize,
    pub lp_index_count: usize,
    pub thinking_thread_count: usize,
}

/// Request payload for `POST /v1/chats/:id/messages`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
    /// Guard against another client activating a different branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_branch_id: Option<String>,
    /// Content-addressed artifact IDs (`art_...`) uploaded via `POST /v1/artifacts`.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Multi-point inline annotations targeting prior assistant messages (PRD §3.3).
    #[serde(default)]
    pub annotations: Vec<InlineAnnotation>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub execution_tier: Option<OrchestrationProfileKind>,
    /// Explicitly forces Zone 1 memory snapshot refresh before this turn.
    #[serde(default)]
    pub refresh_memory_snapshot: bool,
}

/// Immediate response returned when a Chat turn is accepted and streaming begins over SSE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub chat_id: String,
    pub turn_id: String,
    pub user_node: ChatNode,
    pub memory_snapshot_version: u64,
}

/// Request payload for `POST /v1/chats/:id/nodes/:node_id/edit`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditNodeRequest {
    pub content: String,
    #[serde(default)]
    pub attachments: Option<Vec<String>>,
    #[serde(default)]
    pub annotations: Option<Vec<InlineAnnotation>>,
    /// Explicit opt-in flag: NEVER silently kills running child Works unless true.
    #[serde(default)]
    pub cancel_running_works: bool,
    /// Explicit opt-in flag: NEVER silently deletes turn-created L-A2 memories unless true.
    #[serde(default)]
    pub revert_turn_l_a2: bool,
    /// When true (default), automatically regenerates an assistant reply on the edited branch.
    #[serde(default = "default_true")]
    pub regenerate: bool,
}

/// Request payload for `POST /v1/chats/:id/nodes/:node_id/branch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BranchNodeRequest {
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<InlineAnnotation>,
    #[serde(default = "default_true")]
    pub regenerate: bool,
}

/// Request payload for `POST /v1/chats/:id/nodes/:node_id/revert`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RevertNodeRequest {
    /// Explicit opt-in flag: NEVER silently kills running child Works unless true.
    #[serde(default)]
    pub cancel_running_works: bool,
    /// Explicit opt-in flag: NEVER silently deletes turn-created L-A2 memories unless true.
    #[serde(default)]
    pub revert_turn_l_a2: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNodeMutationResult {
    pub outcome: ChatNodeMutationOutcome,
    pub cancelled_work_ids: Vec<String>,
    pub reverted_memory_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRevertResult {
    pub outcome: ChatRevertOutcome,
    pub cancelled_work_ids: Vec<String>,
    pub reverted_memory_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoRevertResult {
    pub chat_id: String,
    pub revert_group_id: String,
    pub restored_count: usize,
}

fn default_true() -> bool {
    true
}

const MAX_FULL_LINEAGE_REBUILD_NODES: usize = 1_000;

#[derive(Clone, Copy)]
enum ChatStream {
    // Preparation, cleanup and proactive Work reports also hold a turn slot.
    Idle,
    // The ID is visible while TurnStarted is in flight. Its sequence remains
    // unknown if publication yielded a global recovery event instead.
    Streaming { start_seq: Option<u64> },
}

struct ActiveChatTurn {
    turn_id: String,
    stream: ChatStream,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
}

struct ChatTurnReservation {
    _permit: TaskPermit,
    engine: Arc<ChatEngine>,
    chat_id: String,
    turn_id: String,
    cancel: CancellationToken,
    done_tx: Option<watch::Sender<bool>>,
    armed: bool,
}

impl ChatTurnReservation {
    async fn start_stream(&self, project_id: Option<String>) -> EventScope {
        let scope = EventScope {
            project_id,
            chat_id: Some(self.chat_id.clone()),
            ..Default::default()
        };
        self.set_stream(ChatStream::Streaming { start_seq: None });
        let started = self
            .engine
            .event_bus
            .publish(
                scope.clone(),
                EventMsg::TurnStarted {
                    turn_id: self.turn_id.clone(),
                },
            )
            .await;
        // The bus can broadcast other events before this task resumes. Its
        // head and the SQLite row ID are not the cursor of this start event.
        if started.scope == scope
            && matches!(&started.event, EventMsg::TurnStarted { turn_id } if turn_id == &self.turn_id)
        {
            self.set_stream(ChatStream::Streaming {
                start_seq: Some(started.seq),
            });
        }
        scope
    }

    fn set_stream(&self, stream: ChatStream) {
        if let Some(turn) = self
            .engine
            .active_turns
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&self.chat_id)
            && turn.turn_id == self.turn_id
        {
            turn.stream = stream;
        }
    }
}

impl Drop for ChatTurnReservation {
    fn drop(&mut self) {
        if self.armed {
            let scope_id = ChatEngine::chat_scope_id(&self.chat_id);
            self.engine.approval_broker.abort_scope(&scope_id);
            self.engine.approval_broker.clear_scope_context(&scope_id);
            {
                let mut active = self
                    .engine
                    .active_turns
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if active
                    .get(&self.chat_id)
                    .is_some_and(|t| t.turn_id == self.turn_id)
                {
                    active.remove(&self.chat_id);
                }
            }
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(true);
            }
        }
    }
}

struct ScopedChatTurnGuard<'a> {
    engine: &'a ChatEngine,
    chat_id: String,
    turn_id: String,
    done_tx: Option<watch::Sender<bool>>,
}

impl Drop for ScopedChatTurnGuard<'_> {
    fn drop(&mut self) {
        {
            let mut active = self
                .engine
                .active_turns
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(&self.chat_id)
                .is_some_and(|t| t.turn_id == self.turn_id)
            {
                active.remove(&self.chat_id);
            }
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// T1 Chat Engine implementing 4-Zone Prefix-Cache Lock, Decision A tools + prompt guidance,
/// non-destructive Session Tree mutations, and Decision C Subagent-to-Chat Work reporting.
pub struct ChatEngine {
    storage: Storage,
    event_bus: Arc<EventBus>,
    model_pool: Arc<ModelPool>,
    memory_service: Arc<MemoryService>,
    dream_engine: Arc<DreamEngine>,
    work_manager: Arc<WorkManager>,
    capabilities: Arc<CapabilityRegistry>,
    approval_broker: Arc<ApprovalBroker>,
    binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
    raw_output_recorder: Arc<dyn RawOutputRecorder>,
    home_dir: PathBuf,
    daemon_loopback_port: Arc<AtomicU16>,
    zone1_idle_refresh_ms: u64,
    active_turns: StdRwLock<HashMap<String, ActiveChatTurn>>,
    /// Per-chat SessionApprovals cache so session approvals remain scoped per chat.
    chat_session_approvals: StdRwLock<HashMap<String, Arc<SessionApprovals>>>,
    /// Tracks chats where the user is actively typing so Decision C defers proactive wake-up.
    typing_chats: StdRwLock<HashSet<String>>,
    /// Warm per-`(chat_id, branch_id)` `ContextManager` cache preserving 80%->40% hysteresis
    /// `CompactionView` (Zone 2) and exact Zone 3 suffix across turns for Prefix-Cache invariance.
    branch_contexts: BranchContextCache,
}

impl ChatEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        event_bus: Arc<EventBus>,
        model_pool: Arc<ModelPool>,
        memory_service: Arc<MemoryService>,
        dream_engine: Arc<DreamEngine>,
        work_manager: Arc<WorkManager>,
        capabilities: Arc<CapabilityRegistry>,
        approval_broker: Arc<ApprovalBroker>,
        binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
        raw_output_recorder: Arc<dyn RawOutputRecorder>,
        home_dir: PathBuf,
        daemon_loopback_port: Arc<AtomicU16>,
        zone1_idle_refresh_ms: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            storage,
            event_bus,
            model_pool,
            memory_service,
            dream_engine,
            work_manager,
            capabilities,
            approval_broker,
            binary_artifact_writer,
            raw_output_recorder,
            home_dir,
            daemon_loopback_port,
            zone1_idle_refresh_ms,
            active_turns: StdRwLock::new(HashMap::new()),
            chat_session_approvals: StdRwLock::new(HashMap::new()),
            typing_chats: StdRwLock::new(HashSet::new()),
            branch_contexts: BranchContextCache::default(),
        })
    }

    pub fn active_chat_count(&self) -> usize {
        self.active_turns
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn streaming_turn_id(&self, chat_id: &str) -> Option<String> {
        self.streaming_turn(chat_id).map(|(id, _)| id)
    }

    /// One read of the current Chat stream and its exact TurnStarted cursor.
    /// A cursor is meaningful only in the epoch of this runtime's event bus.
    pub fn streaming_turn(&self, chat_id: &str) -> Option<(String, Option<u64>)> {
        self.active_turns
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .and_then(|turn| match turn.stream {
                ChatStream::Idle => None,
                ChatStream::Streaming { start_seq } => Some((turn.turn_id.clone(), start_seq)),
            })
    }

    pub fn set_typing_state(self: &Arc<Self>, chat_id: &str, typing: bool) {
        let stopped_typing = {
            let mut guard = self
                .typing_chats
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if typing {
                guard.insert(chat_id.to_string());
                false
            } else {
                guard.remove(chat_id)
            }
        };
        if stopped_typing {
            self.schedule_pending_work_reports(chat_id);
        }
    }

    fn schedule_pending_work_reports(self: &Arc<Self>, chat_id: &str) {
        // Count the queued task even before its first poll. A shutdown during
        // that interval must not leave a detached task owning the engine.
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && let Ok(permit) = self.work_manager.lifecycle.admit()
        {
            let engine = Arc::clone(self);
            let cid = chat_id.to_string();
            handle.spawn(async move {
                engine.deliver_pending_work_reports(&cid, permit).await;
            });
        }
    }

    fn is_user_typing(&self, chat_id: &str) -> bool {
        self.typing_chats
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(chat_id)
    }

    fn current_loopback_port(&self) -> Option<u16> {
        let p = self.daemon_loopback_port.load(Ordering::Relaxed);
        if p == 0 { None } else { Some(p) }
    }

    fn chat_scope_id(chat_id: &str) -> String {
        format!("chat:{chat_id}")
    }

    fn session_approvals_for(&self, chat_id: &str) -> Arc<SessionApprovals> {
        let mut guard = self
            .chat_session_approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            guard
                .entry(chat_id.to_string())
                .or_insert_with(|| Arc::new(SessionApprovals::new())),
        )
    }

    // -----------------------------------------------------------------------
    // Chat CRUD & Tree Queries
    // -----------------------------------------------------------------------

    pub async fn create_chat(&self, input: CreateChat) -> RuntimeResult<Chat> {
        let chat = self.storage.chats().create_chat(input).await?;
        Ok(chat)
    }

    pub async fn get_chat(&self, chat_id: &str) -> RuntimeResult<Chat> {
        self.storage
            .chats()
            .get_chat(chat_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "chat",
                id: chat_id.to_string(),
            })
    }

    pub async fn list_chats(
        &self,
        project_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> RuntimeResult<Vec<Chat>> {
        Ok(self
            .storage
            .chats()
            .list_chats(project_id, include_archived, limit)
            .await?)
    }

    pub async fn update_chat(&self, chat_id: &str, patch: UpdateChat) -> RuntimeResult<Chat> {
        Ok(self.storage.chats().update_chat(chat_id, patch).await?)
    }

    pub async fn delete_chat(&self, chat_id: &str) -> RuntimeResult<bool> {
        self.interrupt_and_wait(chat_id).await;
        self.chat_session_approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(chat_id);
        self.typing_chats
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(chat_id);
        self.invalidate_chat_contexts(chat_id);
        Ok(self.storage.chats().delete_chat(chat_id).await?)
    }

    pub async fn get_chat_tree(
        &self,
        chat_id: &str,
        include_reverted: bool,
    ) -> RuntimeResult<ChatTreeView> {
        Ok(self
            .storage
            .chats()
            .get_chat_tree(chat_id, include_reverted)
            .await?)
    }

    pub async fn get_chat_outline(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> RuntimeResult<Vec<ChatOutlineItem>> {
        Ok(self
            .storage
            .chats()
            .get_chat_outline(chat_id, branch_id)
            .await?)
    }

    pub async fn get_chat_nodes(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
        before_depth: Option<u32>,
        after_depth: Option<u32>,
        limit: usize,
    ) -> RuntimeResult<ChatNodeWindow> {
        Ok(self
            .storage
            .chats()
            .get_chat_nodes_window(chat_id, branch_id, before_depth, after_depth, limit)
            .await?)
    }

    pub async fn list_work_notifications(
        &self,
        chat_id: &str,
        status: Option<WorkNotificationStatus>,
        limit: usize,
    ) -> RuntimeResult<Vec<WorkNotification>> {
        Ok(self
            .storage
            .works()
            .list_work_notifications(chat_id, status, limit)
            .await?)
    }

    // -----------------------------------------------------------------------
    // 4-Zone Prefix-Cache Lock: Zone 1 Snapshot Assembly & Locking (PRD §4.2)
    // -----------------------------------------------------------------------

    pub async fn refresh_memory_snapshot(&self, chat_id: &str) -> RuntimeResult<Zone1Snapshot> {
        let chat = self.get_chat(chat_id).await?;
        let next_ver = chat.memory_snapshot_version.saturating_add(1);
        let snap = self.build_zone1_snapshot(next_ver).await?;
        let json = serde_json::to_string(&snap)?;
        self.storage
            .chats()
            .set_chat_memory_snapshot(chat_id, snap.version, json)
            .await?;
        Ok(snap)
    }

    async fn resolve_locked_zone1(
        &self,
        chat: &Chat,
        force_refresh: bool,
        compaction_triggered: bool,
    ) -> RuntimeResult<Zone1Snapshot> {
        let existing: Option<Zone1Snapshot> = chat
            .memory_snapshot_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());

        let now = now_epoch_ms();
        let idle_expired = chat.active_leaf_node_id.is_some()
            && now.saturating_sub(chat.last_message_at_ms) >= self.zone1_idle_refresh_ms;

        if !force_refresh
            && !compaction_triggered
            && !idle_expired
            && let Some(locked) = existing
        {
            return Ok(locked);
        }

        let next_ver = chat.memory_snapshot_version.saturating_add(1);
        let snap = self.build_zone1_snapshot(next_ver).await?;
        let json = serde_json::to_string(&snap)?;
        self.storage
            .chats()
            .set_chat_memory_snapshot(&chat.id, snap.version, json)
            .await?;
        Ok(snap)
    }

    /// Assembles deterministic Zone 1 memory text ordered strictly by `(created_at_ms ASC, id ASC)`
    /// per layer so append-only updates preserve Prefix-Cache bytes.
    async fn build_zone1_snapshot(&self, version: u64) -> RuntimeResult<Zone1Snapshot> {
        let la1 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LA1), Some(MemoryStatus::Active))
            .await?;
        let la2 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LA2), Some(MemoryStatus::Active))
            .await?;
        let lp3 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP3), Some(MemoryStatus::Active))
            .await?;
        let lp2 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP2), Some(MemoryStatus::Active))
            .await?;
        let lp1 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP1), Some(MemoryStatus::Active))
            .await?;
        let threads = self
            .storage
            .memory()
            .list_thinking_threads(Some(ThinkingThreadStatus::Active))
            .await?;

        let mut out = String::with_capacity(2048);
        out.push_str("## Personal Memory Snapshot (Zone 1 — Session Locked)\n");

        // 1. L-A1: User explicit persistent instructions (verbatim, append order).
        if !la1.is_empty() {
            out.push_str("### L-A1 Persistent User Instructions\n");
            for m in &la1 {
                if m.title.trim().is_empty() {
                    out.push_str(&format!("- [{}] {}\n", m.anchor_handle, m.summary_text));
                } else {
                    out.push_str(&format!(
                        "- [{}] {}: {}\n",
                        m.anchor_handle, m.title, m.summary_text
                    ));
                }
                if !m.detail_text.trim().is_empty() {
                    out.push_str(&format!("  {}\n", m.detail_text.trim()));
                }
            }
        }

        // 2. L-A2: Explicit pinned facts strictly ordered (created_at_ms ASC, id ASC).
        // Over-budget items project to mandatory `[mem:a2_xxxx]` handles (zero loss!).
        let mut la2_inline_count = 0usize;
        let mut la2_handle_only_count = 0usize;
        if !la2.is_empty() {
            out.push_str("### L-A2 Explicit Pinned Facts\n");
            let mut used_bytes = 0usize;
            for m in &la2 {
                let full_line = if m.title.trim().is_empty() {
                    format!("- [{}] {}\n", m.anchor_handle, m.summary_text)
                } else {
                    format!("- [{}] {}: {}\n", m.anchor_handle, m.title, m.summary_text)
                };
                if used_bytes + full_line.len() <= LA2_INLINE_BYTE_BUDGET {
                    used_bytes += full_line.len();
                    out.push_str(&full_line);
                    la2_inline_count += 1;
                } else {
                    let short_label = if !m.title.trim().is_empty() {
                        take_bytes_at_char_boundary(&m.title, 48)
                    } else {
                        take_bytes_at_char_boundary(&m.summary_text, 48)
                    };
                    out.push_str(&format!(
                        "- [{}] {} (recall via `memory_recall`)\n",
                        m.anchor_handle, short_label
                    ));
                    la2_handle_only_count += 1;
                }
            }
        }

        // 3. L-P3 & L-P2: Layer-1 compact index + anchor handles for parallel recall.
        let mut lp_index_count = 0usize;
        if !lp3.is_empty() {
            out.push_str("### L-P3 Long-Term Context Index\n");
            for m in &lp3 {
                let compact = take_bytes_at_char_boundary(&m.summary_text, 180);
                if m.title.trim().is_empty() {
                    out.push_str(&format!("- [{}] {}\n", m.anchor_handle, compact));
                } else {
                    out.push_str(&format!(
                        "- [{}] {}: {}\n",
                        m.anchor_handle, m.title, compact
                    ));
                }
                lp_index_count += 1;
            }
        }
        if !lp2.is_empty() {
            out.push_str("### L-P2 Mid-Term Pursuits Index\n");
            for m in &lp2 {
                let compact = take_bytes_at_char_boundary(&m.summary_text, 180);
                if m.title.trim().is_empty() {
                    out.push_str(&format!("- [{}] {}\n", m.anchor_handle, compact));
                } else {
                    out.push_str(&format!(
                        "- [{}] {}: {}\n",
                        m.anchor_handle, m.title, compact
                    ));
                }
                lp_index_count += 1;
            }
        }

        // 4. L-P1: Short-term recent conversation topics.
        if !lp1.is_empty() {
            out.push_str("### L-P1 Recent Topics\n");
            for m in &lp1 {
                let compact = take_bytes_at_char_boundary(&m.summary_text, 160);
                out.push_str(&format!("- [{}] {}\n", m.anchor_handle, compact));
                lp_index_count += 1;
            }
        }

        // 5. Thinking Threads single-line index.
        if !threads.is_empty() {
            out.push_str("### Thinking Threads\n");
            for th in &threads {
                let line = take_bytes_at_char_boundary(&th.summary_line, 160);
                out.push_str(&format!("- {} ({}): {}\n", th.topic, th.slug, line));
            }
        }

        if la1.is_empty()
            && la2.is_empty()
            && lp3.is_empty()
            && lp2.is_empty()
            && lp1.is_empty()
            && threads.is_empty()
        {
            out.push_str("(No stored personal memories yet.)\n");
        }

        Ok(Zone1Snapshot {
            version,
            locked_at_ms: now_epoch_ms(),
            rendered_text: out.trim_end().to_string(),
            la1_count: la1.len(),
            la2_inline_count,
            la2_handle_only_count,
            lp_index_count,
            thinking_thread_count: threads.len(),
        })
    }

    // -----------------------------------------------------------------------
    // Send Message (Non-Blocking Stream Start + Synchronous Wait Helper)
    // -----------------------------------------------------------------------

    pub async fn send_message(
        self: &Arc<Self>,
        chat_id: &str,
        req: SendMessageRequest,
    ) -> RuntimeResult<SendMessageResponse> {
        if req.content.trim().is_empty() && req.attachments.is_empty() && req.annotations.is_empty()
        {
            return Err(RuntimeError::InvalidArgument(
                "message content, attachments, and annotations cannot all be empty".to_string(),
            ));
        }

        let reservation = self.reserve_chat_turn(chat_id)?;
        let mut chat = self.get_chat(chat_id).await?;
        if let Some(expected) = &req.expected_branch_id
            && expected != &chat.active_branch_id
        {
            return Err(RuntimeError::conflict(
                "chat_branch_changed",
                "chat_branch",
                chat_id,
                "active branch changed before send",
                Value::Null,
            ));
        }

        // Fail fast if no LLM provider is configured before mutating conversation state.
        let resolved_model = self.model_pool.resolve_role(ROLE_CHAT).await?;

        // Resolve attachment artifact IDs into lightweight `ContentItem::ImageArtifact` handles.
        let attachment_items = self.resolve_attachment_items(&req.attachments).await?;

        // Record activity for Dream idle timer and clear typing marker.
        self.dream_engine.note_user_activity();
        self.set_typing_state(chat_id, false);

        // Lock or refresh Zone 1 BEFORE updating `last_message_at_ms` so idle-timeout check sees
        // the true gap since the previous turn!
        let zone1 = self
            .resolve_locked_zone1(&chat, req.refresh_memory_snapshot, false)
            .await?;

        // The write rechecks both identifiers after all awaited preparation.
        // Store overrides in the same transaction as the user node.
        let effective_effort = req.reasoning_effort.or(chat.reasoning_effort);
        let user_node = self
            .storage
            .chats()
            .append_at_head(AppendChatNode {
                id: None,
                chat_id: chat_id.to_string(),
                parent_id: chat.active_leaf_node_id.clone(),
                branch_id: Some(chat.active_branch_id.clone()),
                role: ChatRole::User,
                content_text: req.content,
                reasoning_text: None,
                attachments: attachment_items,
                annotations: req.annotations,
                tool_calls: Vec::new(),
                usage: None,
                metadata: json!({}),
                dream_state: DreamState::Pending,
            }, req.reasoning_effort, req.execution_tier)
            .await?;
        chat.reasoning_effort = effective_effort;
        if let Some(tier) = req.execution_tier {
            chat.execution_tier = tier;
        }

        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: user_node.id.clone(),
                    branch_id: user_node.branch_id.clone(),
                    kind: "created".to_string(),
                },
            )
            .await;

        let turn_id = self.launch_reserved_assistant_turn(
            reservation,
            chat,
            user_node.clone(),
            zone1.clone(),
            resolved_model,
            effective_effort,
        );

        Ok(SendMessageResponse {
            chat_id: chat_id.to_string(),
            turn_id,
            user_node,
            memory_snapshot_version: zone1.version,
        })
    }

    /// Waits for an active Chat turn to finish and returns the active leaf node (for CLI/tests).
    pub async fn wait_for_turn(&self, chat_id: &str) -> RuntimeResult<Option<ChatNode>> {
        let maybe_rx = {
            let guard = self
                .active_turns
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(chat_id).map(|t| t.done_rx.clone())
        };
        if let Some(mut rx) = maybe_rx {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        let chat = self.get_chat(chat_id).await?;
        match chat.active_leaf_node_id {
            Some(leaf_id) => Ok(self.storage.chats().get_node(&leaf_id).await?),
            None => Ok(None),
        }
    }

    // -----------------------------------------------------------------------
    // Non-Destructive Session Tree Operations (PRD §4.1)
    // -----------------------------------------------------------------------

    pub async fn edit_node(
        self: &Arc<Self>,
        chat_id: &str,
        node_id: &str,
        req: EditNodeRequest,
    ) -> RuntimeResult<ChatNodeMutationResult> {
        let _permit = self.work_manager.lifecycle.admit()?;
        self.interrupt_and_wait(chat_id).await;
        let attachments = match req.attachments {
            Some(ids) => Some(self.resolve_attachment_items(&ids).await?),
            None => None,
        };
        let outcome = self
            .storage
            .chats()
            .edit_node(chat_id, node_id, req.content, attachments, req.annotations)
            .await?;
        self.invalidate_chat_contexts(chat_id);

        let (cancelled_work_ids, reverted_memory_ids) = self
            .apply_explicit_side_effect_flags(
                &outcome.side_effects.linked_active_work_ids,
                &outcome.side_effects.linked_la2_memory_ids,
                req.cancel_running_works,
                req.revert_turn_l_a2,
            )
            .await;

        let chat = self.get_chat(chat_id).await?;
        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: outcome.node.id.clone(),
                    branch_id: outcome.new_branch_id.clone(),
                    kind: "edited".to_string(),
                },
            )
            .await;

        let mut turn_id = None;
        if req.regenerate
            && outcome.node.role == ChatRole::User
            && let Ok(resolved) = self.model_pool.resolve_role(ROLE_CHAT).await
        {
            let zone1 = self.resolve_locked_zone1(&chat, false, false).await?;
            let effort = chat.reasoning_effort;
            if let Ok(tid) =
                self.spawn_assistant_turn(chat, outcome.node.clone(), zone1, resolved, effort)
            {
                turn_id = Some(tid);
            }
        }

        Ok(ChatNodeMutationResult {
            outcome,
            cancelled_work_ids,
            reverted_memory_ids,
            turn_id,
        })
    }

    pub async fn branch_node(
        self: &Arc<Self>,
        chat_id: &str,
        parent_node_id: &str,
        req: BranchNodeRequest,
    ) -> RuntimeResult<ChatNodeMutationResult> {
        let _permit = self.work_manager.lifecycle.admit()?;
        self.interrupt_and_wait(chat_id).await;
        let attachments = self.resolve_attachment_items(&req.attachments).await?;
        let outcome = self
            .storage
            .chats()
            .branch_from_node(
                chat_id,
                parent_node_id,
                ChatRole::User,
                req.content,
                attachments,
                req.annotations,
            )
            .await?;
        self.invalidate_chat_contexts(chat_id);

        let chat = self.get_chat(chat_id).await?;
        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: outcome.node.id.clone(),
                    branch_id: outcome.new_branch_id.clone(),
                    kind: "branched".to_string(),
                },
            )
            .await;

        let mut turn_id = None;
        if req.regenerate
            && let Ok(resolved) = self.model_pool.resolve_role(ROLE_CHAT).await
        {
            let zone1 = self.resolve_locked_zone1(&chat, false, false).await?;
            let effort = chat.reasoning_effort;
            if let Ok(tid) =
                self.spawn_assistant_turn(chat, outcome.node.clone(), zone1, resolved, effort)
            {
                turn_id = Some(tid);
            }
        }

        Ok(ChatNodeMutationResult {
            outcome,
            cancelled_work_ids: Vec::new(),
            reverted_memory_ids: Vec::new(),
            turn_id,
        })
    }

    pub async fn revert_node(
        &self,
        chat_id: &str,
        node_id: &str,
        req: RevertNodeRequest,
    ) -> RuntimeResult<ChatRevertResult> {
        self.interrupt_and_wait(chat_id).await;
        let outcome = self.storage.chats().revert_node(chat_id, node_id).await?;
        self.invalidate_chat_contexts(chat_id);

        let (cancelled_work_ids, reverted_memory_ids) = self
            .apply_explicit_side_effect_flags(
                &outcome.side_effects.linked_active_work_ids,
                &outcome.side_effects.linked_la2_memory_ids,
                req.cancel_running_works,
                req.revert_turn_l_a2,
            )
            .await;

        let chat = self.get_chat(chat_id).await?;
        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: node_id.to_string(),
                    branch_id: chat.active_branch_id,
                    kind: "reverted".to_string(),
                },
            )
            .await;

        Ok(ChatRevertResult {
            outcome,
            cancelled_work_ids,
            reverted_memory_ids,
        })
    }

    pub async fn undo_revert(
        &self,
        chat_id: &str,
        revert_group_id: &str,
    ) -> RuntimeResult<UndoRevertResult> {
        let restored_count = self
            .storage
            .chats()
            .undo_revert(chat_id, revert_group_id)
            .await?;
        self.invalidate_chat_contexts(chat_id);
        let chat = self.get_chat(chat_id).await?;
        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: chat.active_leaf_node_id.unwrap_or_default(),
                    branch_id: chat.active_branch_id,
                    kind: "revert_undone".to_string(),
                },
            )
            .await;
        Ok(UndoRevertResult {
            chat_id: chat_id.to_string(),
            revert_group_id: revert_group_id.to_string(),
            restored_count,
        })
    }

    pub async fn activate_branch(
        self: &Arc<Self>,
        chat_id: &str,
        branch_id: &str,
    ) -> RuntimeResult<Chat> {
        let _permit = self.work_manager.lifecycle.admit()?;
        self.interrupt_and_wait(chat_id).await;
        let chat = self
            .storage
            .chats()
            .activate_branch(chat_id, branch_id)
            .await?;
        self.event_bus
            .publish(
                EventScope {
                    project_id: chat.project_id.clone(),
                    chat_id: Some(chat.id.clone()),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: chat.active_leaf_node_id.clone().unwrap_or_default(),
                    branch_id: chat.active_branch_id.clone(),
                    kind: "branch_activated".to_string(),
                },
            )
            .await;

        // If any completed child Work reports were queued for this branch while user was away,
        // deliver them gracefully in the background!
        self.schedule_pending_work_reports(&chat.id);

        Ok(chat)
    }

    pub async fn interrupt(&self, chat_id: &str) -> RuntimeResult<bool> {
        let cancelled = {
            let guard = self
                .active_turns
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(active) = guard.get(chat_id) {
                active.cancel.cancel();
                true
            } else {
                false
            }
        };
        let scope = Self::chat_scope_id(chat_id);
        self.work_manager.abort_scope_approvals(&scope).await;
        Ok(cancelled)
    }

    async fn interrupt_and_wait(&self, chat_id: &str) {
        let maybe_rx = {
            let guard = self
                .active_turns
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(chat_id).map(|active| {
                active.cancel.cancel();
                active.done_rx.clone()
            })
        };
        let scope = Self::chat_scope_id(chat_id);
        self.work_manager.abort_scope_approvals(&scope).await;

        if let Some(mut rx) = maybe_rx {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
    }

    pub async fn interrupt_all(&self) {
        let ids: Vec<String> = {
            let guard = self
                .active_turns
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.keys().cloned().collect()
        };
        for id in ids {
            let _ = self.interrupt(&id).await;
        }
    }

    pub async fn add_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: String,
        actor: String,
    ) -> RuntimeResult<Vec<NodeReaction>> {
        let reactions = self
            .storage
            .chats()
            .add_reaction(chat_id, node_id, emoji, actor)
            .await?;
        if let Ok(Some(chat)) = self.storage.chats().get_chat(chat_id).await {
            self.event_bus
                .publish(
                    EventScope {
                        project_id: chat.project_id,
                        chat_id: Some(chat.id),
                        work_id: None,
                        worker_id: None,
                    },
                    EventMsg::ChatNodeUpdated {
                        chat_id: chat_id.to_string(),
                        node_id: node_id.to_string(),
                        branch_id: chat.active_branch_id,
                        kind: "reaction_added".to_string(),
                    },
                )
                .await;
        }
        Ok(reactions)
    }

    pub async fn remove_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: &str,
        actor: &str,
    ) -> RuntimeResult<Vec<NodeReaction>> {
        let reactions = self
            .storage
            .chats()
            .remove_reaction(chat_id, node_id, emoji, actor)
            .await?;
        if let Ok(Some(chat)) = self.storage.chats().get_chat(chat_id).await {
            self.event_bus
                .publish(
                    EventScope {
                        project_id: chat.project_id,
                        chat_id: Some(chat.id),
                        work_id: None,
                        worker_id: None,
                    },
                    EventMsg::ChatNodeUpdated {
                        chat_id: chat_id.to_string(),
                        node_id: node_id.to_string(),
                        branch_id: chat.active_branch_id,
                        kind: "reaction_removed".to_string(),
                    },
                )
                .await;
        }
        Ok(reactions)
    }

    // -----------------------------------------------------------------------
    // Internal Assistant Turn Execution (4-Zone Lock + Decision A Tools)
    // -----------------------------------------------------------------------

    /// Atomically reserves the active turn slot for `chat_id` with an RAII guard that releases
    /// the slot on early error before the background task takes ownership.
    fn reserve_chat_turn(self: &Arc<Self>, chat_id: &str) -> RuntimeResult<ChatTurnReservation> {
        let permit = self.work_manager.lifecycle.admit()?;
        let turn_id = format!("turn_{}", Uuid::new_v4().simple());
        let cancel = self.work_manager.lifecycle.child_token();
        let (done_tx, done_rx) = watch::channel(false);

        {
            let mut active = self
                .active_turns
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = active.get(chat_id) {
                return Err(RuntimeError::Busy(format!(
                    "chat '{chat_id}' already has an active turn '{}'",
                    existing.turn_id
                )));
            }
            active.insert(
                chat_id.to_string(),
                ActiveChatTurn {
                    turn_id: turn_id.clone(),
                    stream: ChatStream::Idle,
                    cancel: cancel.clone(),
                    done_rx,
                },
            );
        }

        Ok(ChatTurnReservation {
            _permit: permit,
            engine: Arc::clone(self),
            chat_id: chat_id.to_string(),
            turn_id,
            cancel,
            done_tx: Some(done_tx),
            armed: true,
        })
    }

    fn launch_reserved_assistant_turn(
        self: &Arc<Self>,
        reservation: ChatTurnReservation,
        chat: Chat,
        user_node: ChatNode,
        zone1: Zone1Snapshot,
        resolved_model: crate::model_pool::ResolvedModel,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> String {
        let turn_id = reservation.turn_id.clone();
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            // Keep `reservation` armed inside the spawned task so panics/aborts ALWAYS
            // release `active_turns`, clear approvals, and signal `done_tx`.
            engine
                .run_assistant_turn_inner(
                    reservation,
                    chat,
                    user_node,
                    zone1,
                    resolved_model,
                    reasoning_effort,
                )
                .await;
        });

        turn_id
    }

    fn spawn_assistant_turn(
        self: &Arc<Self>,
        chat: Chat,
        user_node: ChatNode,
        zone1: Zone1Snapshot,
        resolved_model: crate::model_pool::ResolvedModel,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> RuntimeResult<String> {
        let reservation = self.reserve_chat_turn(&chat.id)?;
        Ok(self.launch_reserved_assistant_turn(
            reservation,
            chat,
            user_node,
            zone1,
            resolved_model,
            reasoning_effort,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_assistant_turn_inner(
        self: &Arc<Self>,
        reservation: ChatTurnReservation,
        chat: Chat,
        user_node: ChatNode,
        mut zone1: Zone1Snapshot,
        resolved_model: crate::model_pool::ResolvedModel,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        let turn_id = reservation.turn_id.clone();
        let cancel = reservation.cancel.clone();
        let chat_id = chat.id.clone();
        let branch_id = user_node.branch_id.clone();
        let scope_id = Self::chat_scope_id(&chat_id);

        // Register approval context so Chat-triggered tool approvals route back to `chat_id`.
        self.approval_broker.set_scope_context(
            scope_id.clone(),
            ApprovalContext {
                work_id: None,
                chat_id: Some(chat_id.clone()),
                capability: None,
            },
        );

        let project = match chat.project_id.as_deref() {
            Some(pid) => self
                .storage
                .projects()
                .get_project(pid)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let (workspace_root, has_workspace, capability_policy) =
            self.resolve_chat_workspace_and_policy(&chat_id, project.as_ref());

        // Reuse warm per-branch ContextManager (preserving Zone 2 CompactionView & 80%->40%
        // hysteresis across turns for Prefix-Cache invariance); rebuild from full paginated
        // lineage only on cold start or branch mutation.
        let branch_slot = self.branch_contexts.slot(&chat_id, &branch_id);
        let mut history = self
            .prepare_branch_context_for_turn(&branch_slot, &user_node)
            .await;
        if let Ok(context) = &mut history
            && context.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS)
            && let Ok(refreshed) = self.resolve_locked_zone1(&chat, false, true).await
        {
            zone1 = refreshed;
        }
        let history_arc = history.map(|context| Arc::new(AsyncMutex::new(context)));

        // Build Decision A tool registry: Chat-native tools + ChatLight capabilities.
        let allowed_kinds: &[CapabilityKind] = if has_workspace {
            &[
                CapabilityKind::Workspace,
                CapabilityKind::Web,
                CapabilityKind::Math,
            ]
        } else {
            &[CapabilityKind::Web, CapabilityKind::Math]
        };
        let mut tool_registry = self.capabilities.build_tool_registry(
            &capability_policy,
            ExecutionTier::ChatLight,
            Some(allowed_kinds),
        );
        if tool_registry.get("apply_patch").is_some() {
            tool_registry.register(Arc::new(ApplyPatchHandler::new(
                resolved_model.client.preferred_apply_patch_mode(),
            )));
        }
        register_chat_native_tools(
            &mut tool_registry,
            ChatToolBindings {
                chat_id: chat_id.clone(),
                execution_tier: chat.execution_tier,
                project_id: chat.project_id.clone(),
                branch_id: branch_id.clone(),
                turn_id: turn_id.clone(),
                user_node_id: Some(user_node.id.clone()),
                storage: self.storage.clone(),
                event_bus: Arc::clone(&self.event_bus),
                memory_service: Arc::clone(&self.memory_service),
                work_manager: Arc::clone(&self.work_manager),
            },
        );

        let tool_runtime = ToolCallRuntime::with_coordinator(
            Arc::new(ToolRouter::new(tool_registry)),
            Arc::clone(self.capabilities.coordinator()),
        );

        // Assemble SINGLE leading system prompt: Zone 0 + active capability guidance + locked Zone 1.
        let cap_appendix = self.capabilities.render_prompt_appendix(
            &capability_policy,
            ExecutionTier::ChatLight,
            Some(allowed_kinds),
        );
        let instructions = assemble_single_system_prompt(&cap_appendix, &zone1);

        // Chat owns lifecycle ordering. The core loop still streams content,
        // approvals and tool events through the bridge. Only a settled node
        // write may be followed by a successful terminal notification.
        let event_scope = reservation.start_stream(chat.project_id.clone()).await;
        let (ev_tx, bridge_handle) = self.event_bus.spawn_tracked_event_bridge(
            event_scope.clone(),
            Arc::clone(&self.approval_broker),
            None,
            Some(reservation._permit.clone()),
        );

        let hook = Arc::new(ChatTurnHook::new(
            chat_id.clone(),
            capability_policy.clone(),
            self.current_loopback_port(),
            Arc::clone(&self.binary_artifact_writer),
        ));

        let outcome = match &history_arc {
            Ok(history) => {
                run_turn_with_hooks(
                    TurnParams {
                        submission_id: turn_id.clone(),
                        // User node is already at the tail of `history` (preserving multimodal ImageArtifacts + annotations).
                        items: Vec::new(),
                        cwd: workspace_root.clone(),
                        workspace_root,
                        role_tag: "chat".to_string(),
                        scope_id: scope_id.clone(),
                        model: resolved_model.model,
                        instructions,
                        approval_policy: capability_policy.to_approval_policy(),
                        sandbox_policy: capability_policy.to_sandbox_policy(),
                        truncation_policy: TruncationPolicy::default(),
                        max_turns: MAX_CHAT_TOOL_TURNS,
                        max_history_tokens: MAX_CHAT_HISTORY_TOKENS,
                        max_output_tokens: resolved_model.max_output_tokens,
                        reasoning_effort: reasoning_effort.or(resolved_model.reasoning_effort),
                        temperature: resolved_model.temperature,
                        model_client: resolved_model.client,
                        runtime: tool_runtime,
                        history: Arc::clone(history),
                        approvals: self.session_approvals_for(&chat_id),
                        approval_broker: Arc::clone(&self.approval_broker),
                        plan_state: Arc::new(AsyncMutex::new(None)),
                        access_policy: None,
                        verification_shell_policy: None,
                        raw_output_recorder: Some(Arc::clone(&self.raw_output_recorder)),
                        event_tx: ev_tx.clone(),
                        cancel: cancel.clone(),
                        emit_turn_lifecycle: false,
                        emit_agent_messages: true,
                    },
                    vec![Arc::clone(&hook) as Arc<dyn TurnHook>],
                )
                .await
            }
            Err(err) => {
                // Keep the same stream terminal and cleanup path as an aborted
                // generation. A missing lineage must never reach the model.
                if !cancel.is_cancelled() {
                    tracing::warn!(%chat_id, %turn_id, code = err.error_code(), "failed to prepare chat history");
                    self.event_bus
                        .publish(
                            event_scope.clone(),
                            EventMsg::Error {
                                message:
                                    "未能加载当前分支的会话历史，本轮未生成回复。请检查分支后重试。"
                                        .into(),
                            },
                        )
                        .await;
                }
                openo1_core::TurnOutcome {
                    completed: false,
                    last_agent_message: None,
                    usage: Default::default(),
                    tool_calls_count: 0,
                    abort_reason: Some(TurnAbortReason::Error),
                }
            }
        };

        drop(ev_tx);
        let _ = bridge_handle.await;

        let mut abort_reason = outcome.abort_reason;
        let mut stored = None;
        if cancel.is_cancelled() {
            abort_reason = Some(TurnAbortReason::Interrupted);
        } else if !outcome.completed || abort_reason.is_some() {
            // The core may return the last tool-step message on abort.
            // It is not a final assistant answer and must never become one.
            abort_reason.get_or_insert(TurnAbortReason::Error);
        } else if let Some(reply) = outcome.last_agent_message.as_deref().filter(|v| !v.trim().is_empty()) {
            let result = self.storage.chats().append_at_head(
                AppendChatNode {
                    id: None,
                    chat_id: chat_id.clone(),
                    parent_id: Some(user_node.id.clone()),
                    branch_id: Some(branch_id.clone()),
                    role: ChatRole::Assistant,
                    content_text: reply.to_owned(),
                    // Chat reasoning deltas are transient. Do not persist model
                    // reasoning in the historical node or a secondary artifact.
                    reasoning_text: None,
                    attachments: Vec::new(),
                    annotations: Vec::new(),
                    tool_calls: hook.take_tool_calls(),
                    usage: Some(outcome.usage),
                    metadata: json!({
                        "turn_id": turn_id,
                        "completed": outcome.completed,
                        "abort_reason": outcome.abort_reason,
                    }),
                    dream_state: DreamState::Pending,
                },
                None,
                None,
            ).await;
            match result {
                Ok(node) => {
                    // The model and bridge have stopped using this history.
                    // Move a long context into the warm cache when uniquely owned.
                    if let Ok(history) = history_arc
                        && let Some(history) = Arc::into_inner(history)
                    {
                        branch_slot.store(node.id.clone(), history.into_inner());
                    }
                    stored = Some((node.id, node.branch_id));
                }
                Err(err) => {
                    tracing::warn!(%chat_id, %turn_id, %err, "failed to persist assistant reply");
                    abort_reason = Some(TurnAbortReason::Error);
                    self.event_bus.publish(event_scope.clone(), EventMsg::Error {
                        message: "助手回复未能保存，请检查会话分支和存储状态".to_owned(),
                    }).await;
                }
            }
        } else {
            abort_reason = Some(TurnAbortReason::Error);
            self.event_bus.publish(event_scope.clone(), EventMsg::Error {
                message: "模型未返回有效答复，本轮未写入助手消息".to_owned(),
            }).await;
        }
        reservation.set_stream(ChatStream::Idle);
        let terminal = match abort_reason {
            Some(reason) => EventMsg::TurnAborted { turn_id, reason },
            None => EventMsg::TurnComplete {
                turn_id,
                last_agent_message: outcome.last_agent_message,
                usage: outcome.usage,
                tool_calls_count: outcome.tool_calls_count,
            },
        };
        self.event_bus.publish(event_scope.clone(), terminal).await;
        if let Some((node_id, branch_id)) = stored {
            self.event_bus
                .publish(
                    event_scope,
                    EventMsg::ChatNodeUpdated {
                        chat_id: chat_id.clone(),
                        node_id,
                        branch_id,
                        kind: "created".to_string(),
                    },
                )
                .await;
        }

        // Cleanup approval scope (RAM + DB) and release RAII turn guard BEFORE draining
        // queued Decision C child Work reports.
        self.capabilities.dispose_scope(&scope_id).await;
        self.work_manager.abort_scope_approvals(&scope_id).await;
        self.approval_broker.clear_scope_context(&scope_id);
        drop(reservation);

        // Drain any Decision C child Work reports that queued while this Chat turn was busy!
        if !cancel.is_cancelled() {
            self.try_deliver_pending_work_reports(&chat_id).await;
        }
    }

    // -----------------------------------------------------------------------
    // Decision C: Subagent-to-Main-Agent Work Reporting Delivery
    // -----------------------------------------------------------------------

    async fn try_deliver_pending_work_reports(&self, chat_id: &str) {
        // A Work finishing during shutdown still queues its notification, but
        // must not start a new proactive model call or mark the inbox read.
        if let Ok(permit) = self.work_manager.lifecycle.admit() {
            self.deliver_pending_work_reports(chat_id, permit).await;
        }
    }

    async fn deliver_pending_work_reports(&self, chat_id: &str, _permit: TaskPermit) {
        let stop = self.work_manager.lifecycle.child_token();
        // Loop so concurrent Work completions arriving during synthesis are picked up
        // on the very next pass without stranding unread reports.
        for _ in 0..8 {
            if stop.is_cancelled() || self.is_user_typing(chat_id) {
                return;
            }
            {
                let active = self
                    .active_turns
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if active.contains_key(chat_id) {
                    return;
                }
            }

            let Ok(Some(chat)) = self.storage.chats().get_chat(chat_id).await else {
                return;
            };
            let Ok(unread) = self
                .storage
                .works()
                .list_work_notifications(chat_id, Some(WorkNotificationStatus::Unread), 32)
                .await
            else {
                return;
            };
            if unread.is_empty() {
                return;
            }

            // Filter notifications eligible for proactive delivery on the currently active branch.
            let mut eligible = Vec::new();
            for notif in unread {
                let policy_str = notif
                    .payload
                    .get("callback_policy")
                    .and_then(|v| v.as_str())
                    .unwrap_or("report_on_complete");
                if WorkCallbackPolicy::parse(policy_str) == WorkCallbackPolicy::SilentInbox {
                    continue;
                }
                // Wait for sibling fan-in unless this is an urgent Blocker or ReportOnMilestone.
                if notif.kind != WorkNotificationKind::Blocked
                    && WorkCallbackPolicy::parse(policy_str) == WorkCallbackPolicy::ReportOnComplete
                    && let Some(ref bid) = notif.batch_id
                    && self.work_manager.has_active_work_in_batch(bid)
                {
                    continue;
                }
                // Branch guard: do NOT interrupt if user switched to a different branch!
                if let Some(parent_node_id) =
                    notif.payload.get("parent_node_id").and_then(|v| v.as_str())
                    && let Ok(Some(pnode)) = self.storage.chats().get_node(parent_node_id).await
                    && pnode.branch_id != chat.active_branch_id
                {
                    continue;
                }
                eligible.push(notif);
            }

            if eligible.is_empty() {
                return;
            }

            // Atomically claim the Chat turn slot under an RAII guard so even panics/aborts
            // release `active_turns` and wake waiters.
            let turn_id = format!("wrep_{}", Uuid::new_v4().simple());
            let cancel = stop.child_token();
            let (done_tx, done_rx) = watch::channel(false);
            {
                let mut active = self
                    .active_turns
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if cancel.is_cancelled()
                    || active.contains_key(chat_id)
                    || self.is_user_typing(chat_id)
                {
                    return;
                }
                active.insert(
                    chat_id.to_string(),
                    ActiveChatTurn {
                        turn_id: turn_id.clone(),
                        stream: ChatStream::Idle,
                        cancel: cancel.clone(),
                        done_rx,
                    },
                );
            }
            let turn_guard = ScopedChatTurnGuard {
                engine: self,
                chat_id: chat_id.to_string(),
                turn_id: turn_id.clone(),
                done_tx: Some(done_tx),
            };

            // Mark eligible notifications Delivered before synthesizing so they never double-deliver.
            for notif in &eligible {
                let _ = self
                    .storage
                    .works()
                    .update_work_notification_status(&notif.id, WorkNotificationStatus::Delivered)
                    .await;
            }

            let work_ids: Vec<String> = eligible.iter().map(|n| n.work_id.clone()).collect();
            let report_brief = format_subagent_report_brief(&eligible);

            let branch_slot = self.branch_contexts.slot(&chat.id, &chat.active_branch_id);
            let synthesized = self
                .synthesize_work_report_reply(&chat, &branch_slot, &report_brief, cancel.clone())
                .await
                .unwrap_or(report_brief);

            let event_scope = EventScope {
                project_id: chat.project_id.clone(),
                chat_id: Some(chat.id.clone()),
                work_id: work_ids.first().cloned(),
                worker_id: None,
            };

            // Compare both identifiers from the prompt snapshot in the write
            // transaction. Re-reading the head here could attach a stale report
            // to a new message on the same branch, including an empty -> first turn.
            let appended = if !cancel.is_cancelled()
                && !synthesized.trim().is_empty()
                && let Ok(node) = self
                    .storage
                    .chats()
                    .append_at_head(
                        AppendChatNode {
                            id: None,
                            chat_id: chat.id.clone(),
                            parent_id: chat.active_leaf_node_id.clone(),
                            branch_id: Some(chat.active_branch_id.clone()),
                            role: ChatRole::Assistant,
                            content_text: synthesized.clone(),
                            reasoning_text: None,
                            attachments: Vec::new(),
                            annotations: Vec::new(),
                            tool_calls: Vec::new(),
                            usage: None,
                            metadata: json!({
                                "source": "work_report",
                                "turn_id": turn_id,
                                "work_ids": work_ids,
                            }),
                            dream_state: DreamState::Pending,
                        },
                        None,
                        None,
                    )
                    .await
            {
                // Advance warm branch context cache in place so subsequent user turns hit cache.
                branch_slot.advance_report(chat.active_leaf_node_id.as_deref(), &node);
                self.event_bus
                    .publish(
                        event_scope.clone(),
                        EventMsg::AgentMessage {
                            message: synthesized,
                        },
                    )
                    .await;
                self.event_bus
                    .publish(
                        event_scope,
                        EventMsg::ChatNodeUpdated {
                            chat_id: chat.id.clone(),
                            node_id: node.id,
                            branch_id: node.branch_id,
                            kind: "work_report_created".to_string(),
                        },
                    )
                    .await;
                true
            } else {
                // Retry on the next delivery trigger if cancelled or the head changed.
                for notif in &eligible {
                    let _ = self
                        .storage
                        .works()
                        .update_work_notification_status(&notif.id, WorkNotificationStatus::Unread)
                        .await;
                }
                false
            };

            drop(turn_guard);
            if !appended {
                break;
            }
        }
    }

    async fn synthesize_work_report_reply(
        &self,
        chat: &Chat,
        branch_slot: &BranchSlot,
        report_brief: &str,
        cancel: CancellationToken,
    ) -> Option<String> {
        let resolved = self.model_pool.resolve_role(ROLE_CHAT).await.ok()?;
        let zone1 = self.resolve_locked_zone1(chat, false, false).await.ok()?;
        let mut prompt = self
            .prepare_branch_context_for_leaf(branch_slot, chat)
            .await
            .map_err(|err| {
                tracing::warn!(
                    chat_id = %chat.id, code = err.error_code(),
                    "chat history unavailable, using the original Work report"
                )
            })
            .ok()?;
        prompt.push(ResponseItem::message(
            Role::User,
            format!(
                "[Subagent Work Report Received — Synthesize clearly and concisely for the user]\n{report_brief}"
            ),
        ));

        let instructions = assemble_single_system_prompt("", &zone1);
        let mut req =
            openo1_core::ModelRequest::new(resolved.model, instructions, prompt, Vec::new());
        req.parallel_tool_calls = false;
        req.max_output_tokens = resolved.max_output_tokens.or(Some(1024));

        // A background synthesis has no Chat TurnStarted/TurnComplete pair. Publish
        // only the committed report with its Work scope in the caller.
        if cancel.is_cancelled() {
            return None;
        }
        let resp = resolved.client.generate(req, None, cancel).await.ok()?;
        let text = resp
            .items
            .iter()
            .filter_map(ResponseItem::message_text)
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    // -----------------------------------------------------------------------
    // Helper Functions
    // -----------------------------------------------------------------------

    async fn resolve_attachment_items(
        &self,
        artifact_ids: &[String],
    ) -> RuntimeResult<Vec<ContentItem>> {
        let mut items = Vec::with_capacity(artifact_ids.len());
        for raw_id in artifact_ids {
            let aid = raw_id.trim();
            if aid.is_empty() {
                continue;
            }
            if let Some(meta) = self.storage.settings().get_artifact_meta(aid).await? {
                if meta.mime_type.starts_with("image/") {
                    items.push(ContentItem::image_artifact(
                        meta.artifact_id,
                        meta.mime_type,
                        meta.width,
                        meta.height,
                        Some(ImageDetail::Auto),
                    ));
                } else {
                    items.push(ContentItem::text(format!(
                        "[Attached Artifact: id={} mime={} name={}]",
                        meta.artifact_id,
                        meta.mime_type,
                        meta.original_name.as_deref().unwrap_or("unnamed")
                    )));
                }
            } else if self.storage.artifacts().exists(aid)? {
                items.push(ContentItem::image_artifact(
                    aid.to_string(),
                    "image/png".to_string(),
                    None,
                    None,
                    Some(ImageDetail::Auto),
                ));
            } else {
                return Err(RuntimeError::NotFound {
                    entity: "artifact",
                    id: aid.to_string(),
                });
            }
        }
        Ok(items)
    }

    fn invalidate_chat_contexts(&self, chat_id: &str) {
        self.branch_contexts.invalidate_chat(chat_id);
    }

    async fn prepare_branch_context_for_turn(
        &self,
        slot: &BranchSlot,
        user: &ChatNode,
    ) -> RuntimeResult<ContextManager> {
        if let Some(history) = slot.take_for_turn(user) {
            return Ok(history);
        }
        self.rebuild_lineage_context(&user.chat_id, &user.branch_id, Some(&user.id))
            .await
    }

    async fn prepare_branch_context_for_leaf(
        &self,
        slot: &BranchSlot,
        chat: &Chat,
    ) -> RuntimeResult<Vec<ResponseItem>> {
        let leaf = chat.active_leaf_node_id.as_deref();
        if let Some(prompt) = slot.report_prompt(leaf) {
            return Ok(prompt);
        }
        let mut history = self
            .rebuild_lineage_context(&chat.id, &chat.active_branch_id, leaf)
            .await?;
        history.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS);
        Ok(history.for_prompt())
    }

    async fn rebuild_lineage_context(
        &self,
        chat_id: &str,
        branch_id: &str,
        expected_leaf: Option<&str>,
    ) -> RuntimeResult<ContextManager> {
        // Consume the newest page first. A node's parent must also match the
        // next page's final node, even if the branch changed between reads.
        let mut items = Vec::new();
        let mut expected = expected_leaf.map(str::to_owned);
        let mut total_loaded = 0usize;
        let mut visible_total = None;
        let mut before_depth = None;
        let changed = || {
            RuntimeError::conflict(
                "chat_branch_changed",
                "chat_branch",
                chat_id,
                "chat lineage changed while preparing history",
                Value::Null,
            )
        };
        while total_loaded < MAX_FULL_LINEAGE_REBUILD_NODES {
            let page_limit = (MAX_FULL_LINEAGE_REBUILD_NODES - total_loaded).min(200);
            let window = self
                .storage
                .chats()
                .get_chat_nodes_window(chat_id, Some(branch_id), before_depth, None, page_limit)
                .await?;
            let total = window.total_in_lineage as usize;
            if *visible_total.get_or_insert(total) != total
                || window.nodes.len() != total.saturating_sub(total_loaded).min(page_limit)
            {
                return Err(changed());
            }
            let Some(first) = window.nodes.first() else {
                if expected.is_some() {
                    return Err(changed());
                }
                break;
            };
            let oldest_depth = first.depth;
            total_loaded += window.nodes.len();
            items.reserve(window.nodes.len());
            for mut node in window.nodes.into_iter().rev() {
                if expected.as_ref() != Some(&node.id) || node.chat_id != chat_id {
                    return Err(changed());
                }
                expected = node.parent_id.take();
                if let Some(item) = chat_node_into_response_item(node) {
                    items.push(item);
                }
            }
            if total_loaded == total {
                // A reverted ancestor ends a visible segment. A missing or
                // still-visible parent would mean the history is incomplete.
                if let Some(parent) = expected.as_deref() {
                    let prior = self.storage.chats().get_node(parent).await?;
                    if !prior.is_some_and(|node| {
                        node.chat_id == chat_id
                            && node.visibility == openo1_storage::NodeVisibility::Reverted
                    }) {
                        return Err(changed());
                    }
                }
                break;
            }
            if !window.has_more_before || oldest_depth == 0 || expected.is_none() {
                return Err(changed());
            }
            before_depth = Some(oldest_depth);
        }
        if expected_leaf.is_some() && items.is_empty() {
            return Err(changed());
        }
        items.reverse();
        Ok(ContextManager::from_parts(items, None))
    }

    fn resolve_chat_workspace_and_policy(
        &self,
        chat_id: &str,
        project: Option<&Project>,
    ) -> (PathBuf, bool, CapabilityPolicy) {
        if let Some(proj) = project {
            let policy = proj.capability_policy.clone();
            match proj.workspace_mode {
                WorkspaceMode::BoundLocalDir => {
                    if let Some(ref path) = proj.workspace_path
                        && !path.trim().is_empty()
                    {
                        return (PathBuf::from(path), true, policy);
                    }
                }
                WorkspaceMode::ManagedSandbox => {
                    let dir = proj
                        .workspace_path
                        .as_deref()
                        .filter(|p| !p.trim().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| self.work_manager.project_sandbox_dir(&proj.id));
                    let _ = std::fs::create_dir_all(&dir);
                    return (dir, true, policy);
                }
                WorkspaceMode::None => {
                    let mut p = policy;
                    p.allow_workspace_read = false;
                    p.allow_workspace_write = false;
                    let scratch = self.home_dir.join("chats").join(chat_id);
                    let _ = std::fs::create_dir_all(&scratch);
                    return (scratch, false, p);
                }
            }
        }

        let mut policy = CapabilityPolicy::for_restricted();
        policy.allow_workspace_read = false;
        policy.allow_workspace_write = false;
        let scratch = self.home_dir.join("chats").join(chat_id);
        let _ = std::fs::create_dir_all(&scratch);
        (scratch, false, policy)
    }

    async fn apply_explicit_side_effect_flags(
        &self,
        linked_active_work_ids: &[String],
        linked_la2_memory_ids: &[String],
        cancel_running_works: bool,
        revert_turn_l_a2: bool,
    ) -> (Vec<String>, Vec<String>) {
        let mut cancelled_work_ids = Vec::new();
        if cancel_running_works {
            for wid in linked_active_work_ids {
                if self
                    .work_manager
                    .cancel_work(wid)
                    .await
                    .is_ok_and(|work| work.status == openo1_storage::WorkStatus::Cancelled)
                {
                    cancelled_work_ids.push(wid.clone());
                }
            }
        }

        let reverted_memory_ids = if revert_turn_l_a2 {
            self.memory_service
                .revert_turn_la2_memories(linked_la2_memory_ids)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        (cancelled_work_ids, reverted_memory_ids)
    }
}

#[async_trait]
impl WorkCompletionObserver for ChatEngine {
    async fn on_work_report(&self, report: WorkReportEvent) {
        let mut payload = report.payload.clone();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("title".to_string(), json!(report.title));
            obj.insert("status".to_string(), json!(report.status.as_str()));
            obj.insert(
                "callback_policy".to_string(),
                json!(report.callback_policy.as_str()),
            );
            if let Some(ref pnode) = report.parent_node_id {
                obj.insert("parent_node_id".to_string(), json!(pnode));
            }
        }

        let _ = self
            .storage
            .works()
            .enqueue_work_notification(CreateWorkNotification {
                work_id: report.work_id.clone(),
                chat_id: report.parent_chat_id.clone(),
                batch_id: report.batch_id.clone(),
                kind: report.kind,
                summary: report.summary.clone(),
                payload,
            })
            .await;

        self.event_bus
            .publish(
                EventScope {
                    project_id: report.project_id,
                    chat_id: Some(report.parent_chat_id.clone()),
                    work_id: Some(report.work_id.clone()),
                    worker_id: None,
                },
                EventMsg::WorkNotification {
                    work_id: report.work_id,
                    chat_id: report.parent_chat_id.clone(),
                    status: report.status.as_str().to_string(),
                    summary: report.summary,
                },
            )
            .await;

        // Trigger proactive Subagent -> Main Agent wake-up delivery unless SilentInbox.
        if report.callback_policy != WorkCallbackPolicy::SilentInbox {
            self.try_deliver_pending_work_reports(&report.parent_chat_id)
                .await;
        }
    }
}

// ---------------------------------------------------------------------------
// ChatTurnHook: interactive priority and tool receipts
// ---------------------------------------------------------------------------

struct ChatTurnHook {
    chat_id: String,
    capability_policy: CapabilityPolicy,
    daemon_loopback_port: Option<u16>,
    binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
    tool_calls: StdMutex<Vec<Value>>,
}

impl ChatTurnHook {
    fn new(
        chat_id: String,
        capability_policy: CapabilityPolicy,
        daemon_loopback_port: Option<u16>,
        binary_artifact_writer: Arc<dyn BinaryArtifactWriter>,
    ) -> Self {
        Self {
            chat_id,
            capability_policy,
            daemon_loopback_port,
            binary_artifact_writer,
            tool_calls: StdMutex::new(Vec::new()),
        }
    }

    fn take_tool_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

#[async_trait]
impl TurnHook for ChatTurnHook {
    fn configure_tool_context(&self, ctx: &mut ToolContext) {
        ctx.chat_id = Some(self.chat_id.clone());
        ctx.capability_policy = self.capability_policy.clone();
        // Reserve Interactive priority fast lane for Chat over background Work traffic.
        ctx.resource_priority = ResourcePriority::Interactive;
        ctx.daemon_loopback_port = self.daemon_loopback_port;
        ctx.binary_artifact_writer = Some(Arc::clone(&self.binary_artifact_writer));
    }

    async fn on_tool_result(
        &self,
        _step: usize,
        call: &ToolCall,
        result: &ToolResult,
    ) -> Option<String> {
        let mut guard = self
            .tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push(json!({
            "call_id": call.call_id,
            "tool_name": call.name,
            "success": result.success,
            "output_preview": take_bytes_at_char_boundary(&result.content, 240),
        }));
        None
    }
}

// ---------------------------------------------------------------------------
// Prompt Formatting Helpers
// ---------------------------------------------------------------------------

fn assemble_single_system_prompt(cap_appendix: &str, zone1: &Zone1Snapshot) -> String {
    let mut out = String::with_capacity(
        CHAT_ZONE0_CORE_PROMPT.len() + cap_appendix.len() + zone1.rendered_text.len() + 64,
    );
    out.push_str(CHAT_ZONE0_CORE_PROMPT);
    if !cap_appendix.is_empty() {
        out.push_str("\n\n");
        out.push_str(cap_appendix);
    }
    out.push_str("\n\n");
    out.push_str(&zone1.rendered_text);
    out
}

fn chat_node_to_response_item(node: &ChatNode) -> Option<ResponseItem> {
    response_item_from_parts(
        node.role,
        node.content_text.as_str().into(),
        node.attachments.iter().cloned(),
        &node.annotations,
    )
}

fn chat_node_into_response_item(node: ChatNode) -> Option<ResponseItem> {
    response_item_from_parts(
        node.role,
        node.content_text.into(),
        node.attachments,
        &node.annotations,
    )
}

fn response_item_from_parts(
    role: ChatRole,
    text: std::borrow::Cow<'_, str>,
    attachments: impl IntoIterator<Item = ContentItem>,
    annotations: &[InlineAnnotation],
) -> Option<ResponseItem> {
    match role {
        ChatRole::User => {
            let mut content = Vec::new();
            let formatted = if annotations.is_empty() {
                text.into_owned()
            } else {
                format_annotated_text(&text, annotations)
            };
            if !formatted.is_empty() {
                content.push(ContentItem::text(formatted));
            }
            content.extend(attachments);
            if content.is_empty() {
                None
            } else {
                Some(ResponseItem::message_with_content(Role::User, content))
            }
        }
        ChatRole::Assistant => {
            if text.is_empty() {
                None
            } else {
                Some(ResponseItem::message(Role::Assistant, text.into_owned()))
            }
        }
        ChatRole::System | ChatRole::Tool => {
            // Never inject a second system message into Zone 3!
            if text.is_empty() {
                None
            } else {
                Some(ResponseItem::message(
                    Role::User,
                    format!("[Context Notice] {text}"),
                ))
            }
        }
    }
}

fn format_annotated_text(text: &str, annotations: &[InlineAnnotation]) -> String {
    let mut out = String::new();
    out.push_str("[Inline Annotations]\n");
    for ann in annotations {
        if let Some(ref file) = ann.source_file {
            out.push_str(&format!(
                "- Target {} ({}:{:?}) quote=\"{}\": {}\n",
                ann.target_node_id, file, ann.source_line, ann.quote, ann.note
            ));
        } else {
            out.push_str(&format!(
                "- Target {} quote=\"{}\": {}\n",
                ann.target_node_id, ann.quote, ann.note
            ));
        }
    }
    if !text.trim().is_empty() {
        out.push('\n');
        out.push_str(text);
    }
    out
}

fn format_subagent_report_brief(notifs: &[WorkNotification]) -> String {
    let mut out = String::new();
    for n in notifs {
        let title = n
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or(&n.work_id);
        let status = n
            .payload
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or(n.kind.as_str());
        out.push_str(&format!(
            "- **{}** (`{}` — `{}`): {}\n",
            title, n.work_id, status, n.summary
        ));
        if let Some(files) = n.payload.get("touched_files").and_then(|v| v.as_array())
            && !files.is_empty()
        {
            let names: Vec<&str> = files.iter().filter_map(|v| v.as_str()).take(10).collect();
            out.push_str(&format!("  Changed files: {}\n", names.join(", ")));
        }
    }
    out.trim_end().to_string()
}

/// Zone 0 immutable core system prompt (PRD §1.5, §4.1, §4.2):
/// - Zero preset personality template (voice grows organically from real conversation & user memory).
/// - Clear Decision A guidance: Chat can answer directly, use memory/reactions/quick web/light edits,
///   and should proactively suggest & delegate substantial multi-step work to background Work (`spawn_work`).
const CHAT_ZONE0_CORE_PROMPT: &str = r#"You are OpenO1 Chat (T1), the user's local-first personal AI partner.
Adapt naturally to the user's language, preferences, and ongoing thinking threads reflected in Zone 1 memory — never force a canned persona.

## Tool Usage & Delegation Guidance
- **Memory & Continuity**: When an anchor handle such as `[mem:a2_xxxx]`, `[mem:p2_xxxx]`, or `[mem:p3_xxxx]` is relevant, call `memory_recall` to retrieve full details in parallel. When the user explicitly asks you to remember a fact or preference, call `save_explicit_memory` (never overwrite locked instructions silently). You may naturally attach an emoji reaction via `react_to_message` when fitting.
- **Direct Light Actions**: You can answer questions directly, run quick `web_search` / `web_fetch` lookups, evaluate expressions (`math_eval`), or make small targeted workspace reads/edits when a project workspace is attached (subject to the project's permission policy).
- **Delegate Real Work to Background Work (`spawn_work`)**: Whenever a request involves multi-step engineering, deep multi-source research, complex code refactoring, independent verification/testing, long-running investigations, controllable browser automation, or Windows desktop computer-use, **proactively recommend and delegate it to background Work via `spawn_work`**. Choose `standard` for focused single-agent execution, `boost` for the report-style coordinator plus at most one specialist with independent verification, and `pro` for dynamic multi-agent deep work. Because Work is strictly isolated from global personal memory, always pass clear curated task context inside `context_brief` and `acceptance_criteria`. You can monitor, steer, or cancel spawned Works with `inspect_work`, `steer_work`, and `cancel_work`; completed Works will report back to you automatically."#;
