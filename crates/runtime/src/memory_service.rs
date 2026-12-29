use std::sync::Arc;

use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_storage::AppendThinkingEntry;
use openo1_storage::CreateMemory;
use openo1_storage::CreateThinkingThread;
use openo1_storage::MemoryEntry;
use openo1_storage::MemoryLayer;
use openo1_storage::MemoryMeshEdge;
use openo1_storage::MemoryStatus;
use openo1_storage::RecallEntityKind;
use openo1_storage::RecallHit;
use openo1_storage::RecallRequest;
use openo1_storage::Storage;
use openo1_storage::ThinkingThread;
use openo1_storage::ThinkingThreadEntry;
use openo1_storage::ThinkingThreadStatus;
use openo1_storage::UpdateMemoryPatch;
use openo1_storage::UpdateThinkingThread;
use openo1_storage::UpsertMemoryMeshEdge;
use openo1_storage::WriteActor;
use serde::Deserialize;
use serde::Serialize;

use crate::error::RuntimeError;
use crate::error::RuntimeResult;
use crate::event_bus::EventBus;

/// Explicit attribution tag for Chat's live `save_explicit_memory` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryAttribution {
    UserStated,
    UserConfirmedChoice,
    ExplicitRemember,
}

impl MemoryAttribution {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::UserStated => "attribution:user_stated",
            Self::UserConfirmedChoice => "attribution:user_confirmed_choice",
            Self::ExplicitRemember => "attribution:explicit_remember",
        }
    }
}

/// Scope guard preventing one-off task remarks from polluting long-term L-A2 memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    #[default]
    LongTerm,
    CurrentTask,
}

/// Input for Chat's live `save_explicit_memory` tool (`L-A2` Append-Only version chain).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveExplicitMemoryInput {
    #[serde(default)]
    pub title: String,
    pub summary_text: String,
    #[serde(default)]
    pub detail_text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional attribution confirming the fact originated from the user rather than assistant inference.
    #[serde(default)]
    pub attribution: Option<MemoryAttribution>,
    /// Optional scope guard; `CurrentTask` is refused from persisting into long-term L-A2.
    #[serde(default)]
    pub scope: Option<MemoryScope>,
    /// Optional existing memory ID or `[mem:a2_xxxx]` anchor handle to supersede.
    #[serde(default)]
    pub supersede_memory_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_range: Option<String>,
}

/// Outcome of Chat's real-time `L-A2` capture, explicitly preserving user sovereignty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SaveExplicitMemoryOutcome {
    Created(MemoryEntry),
    Updated(MemoryEntry),
    ConflictDetected {
        existing_memory_id: String,
        existing_layer: MemoryLayer,
        existing_anchor: String,
        reason: String,
    },
}

/// Domain service for Dual-Track 5-Layer Personal Memory, Memory Mesh, Thinking Threads,
/// and Chat-isolated hybrid parallel `memory_recall`.
#[derive(Clone)]
pub struct MemoryService {
    storage: Storage,
    event_bus: Arc<EventBus>,
}

impl MemoryService {
    pub fn new(storage: Storage, event_bus: Arc<EventBus>) -> Arc<Self> {
        Arc::new(Self { storage, event_bus })
    }

    // -----------------------------------------------------------------------
    // User CRUD + CAS Optimistic Locking + Restore
    // -----------------------------------------------------------------------

    pub async fn list_memories(
        &self,
        layer: Option<MemoryLayer>,
        status: Option<MemoryStatus>,
    ) -> RuntimeResult<Vec<MemoryEntry>> {
        Ok(self.storage.memory().list_memories(layer, status).await?)
    }

    pub async fn get_memory(&self, id: &str) -> RuntimeResult<MemoryEntry> {
        self.storage
            .memory()
            .get_memory(id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "memory",
                id: id.to_string(),
            })
    }

    pub async fn get_version_chain(&self, chain_id: &str) -> RuntimeResult<Vec<MemoryEntry>> {
        Ok(self
            .storage
            .memory()
            .get_memory_version_chain(chain_id)
            .await?)
    }

    pub async fn create_memory_user(&self, input: CreateMemory) -> RuntimeResult<MemoryEntry> {
        Ok(self
            .storage
            .memory()
            .create_memory(WriteActor::User, input)
            .await?)
    }

    pub async fn update_memory_user(
        &self,
        id: &str,
        patch: UpdateMemoryPatch,
    ) -> RuntimeResult<MemoryEntry> {
        Ok(self
            .storage
            .memory()
            .update_memory_cas(id, WriteActor::User, patch)
            .await?)
    }

    pub async fn delete_memory_user(&self, id: &str, expected_version: u64) -> RuntimeResult<()> {
        Ok(self
            .storage
            .memory()
            .soft_delete_memory_cas(id, expected_version, WriteActor::User)
            .await?)
    }

    pub async fn restore_memory(&self, historical_id: &str) -> RuntimeResult<MemoryEntry> {
        Ok(self.storage.memory().restore_memory(historical_id).await?)
    }

    /// Explicitly soft-deletes turn-scoped `L-A2` memories ONLY when the user opts in via
    /// `revert_turn_l_a2 = true` during `edit_node` / `revert_node` (PRD §4.1).
    pub async fn revert_turn_la2_memories(
        &self,
        memory_ids: &[String],
    ) -> RuntimeResult<Vec<String>> {
        let mut reverted = Vec::new();
        for mid in memory_ids {
            let Some(entry) = self.storage.memory().get_memory(mid).await? else {
                continue;
            };
            if entry.status != MemoryStatus::Active || entry.layer != MemoryLayer::LA2 {
                continue;
            }
            if self
                .storage
                .memory()
                .soft_delete_memory_cas(&entry.id, entry.version, WriteActor::User)
                .await
                .is_ok()
            {
                reverted.push(entry.id);
            }
        }
        Ok(reverted)
    }

    // -----------------------------------------------------------------------
    // Live L-A2 Capture from Chat (Append-Only + Conflict Protection, PRD §4.2)
    // -----------------------------------------------------------------------

    /// Saves or appends a new version to an `L-A2` explicit pinned memory from Chat.
    ///
    /// Hard sovereignty invariants:
    /// - NEVER silently overwrites `L-A1` or any `user_locked = true` memory; instead emits
    ///   `EventMsg::MemoryConflictDetected` so the user decides.
    /// - Updates to existing unlocked `L-A2` use Append-Only CAS (`WriteActor::ChatRuntime`),
    ///   preserving original `created_at_ms` and `anchor_handle` for Prefix-Cache stability.
    pub async fn save_explicit_memory_from_chat(
        &self,
        input: SaveExplicitMemoryInput,
    ) -> RuntimeResult<SaveExplicitMemoryOutcome> {
        if input.scope == Some(MemoryScope::CurrentTask) {
            return Err(RuntimeError::InvalidArgument(
                "current_task scope notes must not be saved into long-term L-A2 memory".to_string(),
            ));
        }
        let summary = input.summary_text.trim().to_string();
        if summary.is_empty() {
            return Err(RuntimeError::InvalidArgument(
                "summary_text cannot be empty when saving explicit memory".to_string(),
            ));
        }
        let mut tags = input.tags;
        if let Some(attr) = input.attribution {
            let tag = attr.as_tag();
            if !tags.iter().any(|t| t == tag) {
                tags.push(tag.to_string());
            }
        }
        let title = input.title.trim().to_string();

        // 1. Resolve explicit supersede target (by memory ID or anchor handle) if provided.
        let explicit_target = if let Some(ref raw_target) = input.supersede_memory_id {
            let cleaned = raw_target.trim().trim_matches(|c| c == '[' || c == ']');
            if cleaned.is_empty() {
                None
            } else if cleaned.starts_with("mem:") {
                self.storage
                    .memory()
                    .get_active_memory_by_anchor(cleaned)
                    .await?
            } else {
                self.storage.memory().get_memory(cleaned).await?
            }
        } else {
            None
        };

        // 2. Otherwise detect title collision against active L-A1 / L-A2 entries.
        let target = match explicit_target {
            Some(found) => Some(found),
            None if !title.is_empty() => self.find_active_track_title_match(&title).await?,
            None => None,
        };

        if let Some(existing) = target {
            if existing.layer == MemoryLayer::LA1 || existing.user_locked {
                let reason = if existing.layer == MemoryLayer::LA1 {
                    format!(
                        "Cannot overwrite L-A1 persistent instruction '{}' ([{}]); user confirmation required",
                        existing.title, existing.anchor_handle
                    )
                } else {
                    format!(
                        "Cannot overwrite user-locked {} memory '{}' ([{}]); user confirmation required",
                        existing.layer.as_str(),
                        existing.title,
                        existing.anchor_handle
                    )
                };
                self.emit_conflict(&existing, &reason, input.source_chat_id.as_deref())
                    .await;
                return Ok(SaveExplicitMemoryOutcome::ConflictDetected {
                    existing_memory_id: existing.id,
                    existing_layer: existing.layer,
                    existing_anchor: existing.anchor_handle,
                    reason,
                });
            }

            if existing.status == MemoryStatus::Active && existing.layer == MemoryLayer::LA2 {
                let patch = UpdateMemoryPatch {
                    expected_version: existing.version,
                    title: if title.is_empty() { None } else { Some(title) },
                    summary_text: Some(summary),
                    detail_text: if input.detail_text.trim().is_empty() {
                        None
                    } else {
                        Some(input.detail_text)
                    },
                    tags: if tags.is_empty() {
                        None
                    } else {
                        Some(tags.clone())
                    },
                    user_locked: None,
                    source_chat_id: input.source_chat_id.clone().map(Some),
                    source_node_range: input.source_node_range.clone().map(Some),
                    confidence_bps: Some(10_000),
                    salience_bps: Some(10_000),
                };
                match self
                    .storage
                    .memory()
                    .update_memory_cas(&existing.id, WriteActor::ChatRuntime, patch)
                    .await
                {
                    Ok(updated) => return Ok(SaveExplicitMemoryOutcome::Updated(updated)),
                    Err(openo1_storage::StorageError::Locked { reason, .. })
                    | Err(openo1_storage::StorageError::Conflict { reason, .. }) => {
                        self.emit_conflict(&existing, &reason, input.source_chat_id.as_deref())
                            .await;
                        return Ok(SaveExplicitMemoryOutcome::ConflictDetected {
                            existing_memory_id: existing.id,
                            existing_layer: existing.layer,
                            existing_anchor: existing.anchor_handle,
                            reason,
                        });
                    }
                    Err(other) => return Err(other.into()),
                }
            }
        }

        // 3. Create brand-new L-A2 explicit pinned fact.
        let created = self
            .storage
            .memory()
            .create_memory(
                WriteActor::ChatRuntime,
                CreateMemory {
                    layer: MemoryLayer::LA2,
                    title,
                    summary_text: summary,
                    detail_text: input.detail_text,
                    tags,
                    user_locked: false,
                    source_chat_id: input.source_chat_id,
                    source_node_range: input.source_node_range,
                    confidence_bps: 10_000,
                    salience_bps: 10_000,
                },
            )
            .await?;
        Ok(SaveExplicitMemoryOutcome::Created(created))
    }

    async fn find_active_track_title_match(
        &self,
        title: &str,
    ) -> RuntimeResult<Option<MemoryEntry>> {
        let needle = title.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        // Check L-A1 first (highest sovereignty), then L-A2.
        for layer in [MemoryLayer::LA1, MemoryLayer::LA2] {
            let entries = self
                .storage
                .memory()
                .list_memories(Some(layer), Some(MemoryStatus::Active))
                .await?;
            if let Some(found) = entries.into_iter().find(|m| {
                !m.title.trim().is_empty() && m.title.trim().to_ascii_lowercase() == needle
            }) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn emit_conflict(&self, existing: &MemoryEntry, reason: &str, chat_id: Option<&str>) {
        self.event_bus
            .publish(
                EventScope {
                    project_id: None,
                    chat_id: chat_id.map(str::to_string),
                    work_id: None,
                    worker_id: None,
                },
                EventMsg::MemoryConflictDetected {
                    memory_id: existing.id.clone(),
                    layer: existing.layer.as_str().to_string(),
                    reason: reason.to_string(),
                },
            )
            .await;
    }

    // -----------------------------------------------------------------------
    // Hybrid Parallel Recall (Chat-Isolated vs User Memory Center)
    // -----------------------------------------------------------------------

    /// Memory Center `/v1/memories/recall` (runs on Interactive WAL read lane).
    pub async fn recall(&self, req: RecallRequest) -> RuntimeResult<Vec<RecallHit>> {
        Ok(self.storage.memory().recall(req).await?)
    }

    /// Strict Chat-side `memory_recall` enforcing PRD §4.1 isolation:
    /// NEVER queries or resolves Work-only `ProjectMemory` entries!
    pub async fn recall_for_chat(&self, req: RecallRequest) -> RuntimeResult<Vec<RecallHit>> {
        self.recall_chat_page(req, 0).await
    }

    pub(crate) async fn recall_chat_page(
        &self, mut req: RecallRequest, offset: usize,
    ) -> RuntimeResult<Vec<RecallHit>> {
        req.entity_kinds
            .retain(|k| *k != RecallEntityKind::ProjectMemory);
        if req.entity_kinds.is_empty() {
            req.entity_kinds = vec![
                RecallEntityKind::Memory,
                RecallEntityKind::ChatNode,
                RecallEntityKind::ThinkingEntry,
            ];
        }
        // Strip any direct `pmem_` ref attempts before hitting storage.
        req.refs.retain(|r| {
            let cleaned = r.trim().trim_matches(|c| c == '[' || c == ']');
            !cleaned.starts_with("pmem_")
        });
        Ok(self.storage.memory().recall_chat_page(req, offset).await?)
    }

    // -----------------------------------------------------------------------
    // Memory Mesh & Thinking Threads
    // -----------------------------------------------------------------------

    pub async fn list_mesh_edges(
        &self,
        node_id: Option<&str>,
        limit: usize,
    ) -> RuntimeResult<Vec<MemoryMeshEdge>> {
        Ok(self
            .storage
            .memory()
            .list_mesh_edges(node_id, limit)
            .await?)
    }

    pub async fn upsert_mesh_edge(
        &self,
        input: UpsertMemoryMeshEdge,
    ) -> RuntimeResult<MemoryMeshEdge> {
        Ok(self.storage.memory().upsert_mesh_edge(input).await?)
    }

    pub async fn delete_mesh_edge(&self, id: &str) -> RuntimeResult<bool> {
        Ok(self.storage.memory().delete_mesh_edge(id).await?)
    }

    pub async fn list_thinking_threads(
        &self,
        status: Option<ThinkingThreadStatus>,
    ) -> RuntimeResult<Vec<ThinkingThread>> {
        Ok(self.storage.memory().list_thinking_threads(status).await?)
    }

    pub async fn create_thinking_thread(
        &self,
        input: CreateThinkingThread,
    ) -> RuntimeResult<ThinkingThread> {
        Ok(self.storage.memory().create_thinking_thread(input).await?)
    }

    pub async fn update_thinking_thread_user(
        &self,
        id: &str,
        patch: UpdateThinkingThread,
    ) -> RuntimeResult<ThinkingThread> {
        Ok(self
            .storage
            .memory()
            .update_thinking_thread_cas(id, WriteActor::User, patch)
            .await?)
    }

    pub async fn merge_thinking_threads(
        &self,
        source_thread_id: &str,
        target_thread_id: &str,
    ) -> RuntimeResult<usize> {
        Ok(self
            .storage
            .memory()
            .merge_thinking_threads(source_thread_id, target_thread_id)
            .await?)
    }

    pub async fn list_thinking_entries(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> RuntimeResult<Vec<ThinkingThreadEntry>> {
        Ok(self
            .storage
            .memory()
            .list_thinking_entries(thread_id, limit)
            .await?)
    }

    pub async fn append_thinking_entry(
        &self,
        input: AppendThinkingEntry,
    ) -> RuntimeResult<ThinkingThreadEntry> {
        Ok(self.storage.memory().append_thinking_entry(input).await?)
    }
}
