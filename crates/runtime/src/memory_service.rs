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
    /// Required attribution confirming the fact originated from the user rather than assistant inference.
    pub attribution: MemoryAttribution,
    /// Required scope guard; `CurrentTask` is refused from persisting into long-term L-A2.
    pub scope: MemoryScope,
    /// Optional existing memory ID or `[mem:a2_xxxx]` anchor handle to supersede.
    #[serde(default)]
    pub supersede_memory_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    /// Runtime-bound source node ID/range (never model-supplied) required for live L-A2 rollback cleanup.
    #[serde(default)]
    pub source_node_range: Option<String>,
}

impl MemoryAttribution {
    pub const fn default_confidence_salience_bps(self) -> (u16, u16) {
        match self {
            Self::ExplicitRemember => (10_000, 10_000),
            Self::UserConfirmedChoice => (9_000, 8_500),
            Self::UserStated => (8_000, 7_500),
        }
    }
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
        if input.layer == MemoryLayer::LA2 {
            return Err(RuntimeError::InvalidArgument(
                "已保存的记忆（L-A2）由对话中的 Agent 根据你的明确要求自动记录，不支持手动新建；如需长期指令请添加到「用户指令（L-A1）」。".to_string(),
            ));
        }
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
        let existing = self.get_memory(id).await?;
        if existing.layer == MemoryLayer::LA2 {
            return Err(RuntimeError::InvalidArgument(
                "已保存的记忆（L-A2）仅支持查看和删除，不支持手动修改；如需更新请在对话中告诉 Agent 或删除后重新记录。".to_string(),
            ));
        }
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
        let target = self.get_memory(historical_id).await?;
        if target.layer == MemoryLayer::LA2 && target.status != MemoryStatus::Active {
            return Err(RuntimeError::InvalidArgument(
                "已保存的记忆（L-A2）不支持通过恢复历史版本进行修改或复活。".to_string(),
            ));
        }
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
        if input.scope == MemoryScope::CurrentTask {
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
        let source_node_range = input
            .source_node_range
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                RuntimeError::InvalidArgument(
                    "live L-A2 save requires a runtime-bound non-empty source_node_range".to_string(),
                )
            })?;
        // Strip any caller-supplied stale `attribution:*` tags and always stamp the verified one.
        let mut tags: Vec<String> = input
            .tags
            .into_iter()
            .filter(|t| !t.trim().starts_with("attribution:"))
            .collect();
        let attr_tag = input.attribution.as_tag().to_string();
        tags.push(attr_tag.clone());
        let (confidence_bps, salience_bps) = input.attribution.default_confidence_salience_bps();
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
                // If caller passed no custom tags, retain existing non-attribution tags while
                // replacing any stale `attribution:*` tag with the new verified attribution tag.
                let merged_tags = if tags.len() == 1 {
                    let mut retained: Vec<String> = existing
                        .tags
                        .iter()
                        .filter(|t| !t.trim().starts_with("attribution:"))
                        .cloned()
                        .collect();
                    retained.push(attr_tag.clone());
                    retained
                } else {
                    tags.clone()
                };
                let patch = UpdateMemoryPatch {
                    expected_version: existing.version,
                    title: if title.is_empty() { None } else { Some(title) },
                    summary_text: Some(summary),
                    detail_text: if input.detail_text.trim().is_empty() {
                        None
                    } else {
                        Some(input.detail_text)
                    },
                    tags: Some(merged_tags),
                    user_locked: None,
                    source_chat_id: input.source_chat_id.clone().map(Some),
                    source_node_range: Some(Some(source_node_range.clone())),
                    confidence_bps: Some(confidence_bps),
                    salience_bps: Some(salience_bps),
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
                    source_node_range: Some(source_node_range),
                    confidence_bps,
                    salience_bps,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn save_explicit_memory_enforces_source_node_range_scope_tags_and_confidence() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(openo1_storage::StorageConfig::in_dir(dir.path())).unwrap();
        let bus = EventBus::new(storage.clone(), 16).await.unwrap();
        let svc = MemoryService::new(storage, bus);

        // CurrentTask rejected.
        let err = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "temp".into(),
                summary_text: "one-off".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::UserStated,
                scope: MemoryScope::CurrentTask,
                supersede_memory_id: None,
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n1".into()),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // Missing source_node_range rejected.
        let err = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "missing-range".into(),
                summary_text: "fact".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::UserStated,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: None,
                source_chat_id: Some("c1".into()),
                source_node_range: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // Stale caller attribution:* tag is stripped; UserStated doesn't impersonate 10_000 bps.
        let SaveExplicitMemoryOutcome::Created(entry) = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "editor".into(),
                summary_text: "Uses Helix".into(),
                detail_text: String::new(),
                tags: vec!["prefs".into(), "attribution:explicit_remember".into()],
                attribution: MemoryAttribution::UserStated,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: None,
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n1".into()),
            })
            .await
            .unwrap()
        else {
            panic!("expected Created");
        };
        assert_eq!(entry.confidence_bps, 8_000);
        assert_eq!(entry.salience_bps, 7_500);
        assert!(entry.tags.contains(&"attribution:user_stated".to_string()));
        assert!(!entry.tags.contains(&"attribution:explicit_remember".to_string()));

        // Updating with empty custom tags keeps `prefs` and replaces attribution tag cleanly.
        let SaveExplicitMemoryOutcome::Updated(updated) = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "editor".into(),
                summary_text: "Uses Neovim".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::ExplicitRemember,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: Some(entry.id),
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n2".into()),
            })
            .await
            .unwrap()
        else {
            panic!("expected Updated");
        };
        assert_eq!(updated.confidence_bps, 10_000);
        assert!(updated.tags.contains(&"prefs".into()));
        assert!(updated.tags.contains(&"attribution:explicit_remember".to_string()));
        assert!(!updated.tags.contains(&"attribution:user_stated".to_string()));
    }

    #[tokio::test]
    async fn user_cannot_create_update_or_restore_la2_but_can_delete_and_runtime_keeps_writing() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(openo1_storage::StorageConfig::in_dir(dir.path())).unwrap();
        let bus = EventBus::new(storage.clone(), 16).await.unwrap();
        let svc = MemoryService::new(storage, bus);

        // User cannot manually create L-A2.
        let err = svc
            .create_memory_user(CreateMemory {
                layer: MemoryLayer::LA2,
                title: "manual".into(),
                summary_text: "should fail".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                user_locked: false,
                source_chat_id: None,
                source_node_range: None,
                confidence_bps: 10_000,
                salience_bps: 10_000,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // ChatRuntime creates v1 and supersedes it with v2.
        let SaveExplicitMemoryOutcome::Created(v1) = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "tone".into(),
                summary_text: "用户希望回复直接深入，不要浅尝辄止。".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::ExplicitRemember,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: None,
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n1".into()),
            })
            .await
            .unwrap()
        else {
            panic!("expected Created");
        };
        let SaveExplicitMemoryOutcome::Updated(v2) = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "tone".into(),
                summary_text: "用户希望分析类回答展开关键推理细节。".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::ExplicitRemember,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: Some(v1.id.clone()),
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n2".into()),
            })
            .await
            .unwrap()
        else {
            panic!("expected Updated");
        };

        // User cannot update active L-A2.
        let err = svc
            .update_memory_user(
                &v2.id,
                UpdateMemoryPatch {
                    expected_version: v2.version,
                    summary_text: Some("tampered".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // User cannot restore superseded L-A2 v1.
        let err = svc.restore_memory(&v1.id).await.unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // User CAN delete active L-A2 v2, and cannot restore deleted v2 either.
        svc.delete_memory_user(&v2.id, v2.version).await.unwrap();
        let err = svc.restore_memory(&v2.id).await.unwrap_err();
        assert!(matches!(err, RuntimeError::InvalidArgument(_)));

        // Turn rollback helper still works for L-A2 created by ChatRuntime.
        let SaveExplicitMemoryOutcome::Created(v3) = svc
            .save_explicit_memory_from_chat(SaveExplicitMemoryInput {
                title: "editor2".into(),
                summary_text: "用户偏好 Helix 编辑器。".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                attribution: MemoryAttribution::ExplicitRemember,
                scope: MemoryScope::LongTerm,
                supersede_memory_id: None,
                source_chat_id: Some("c1".into()),
                source_node_range: Some("n3".into()),
            })
            .await
            .unwrap()
        else {
            panic!("expected Created");
        };
        let reverted = svc.revert_turn_la2_memories(&[v3.id.clone()]).await.unwrap();
        assert_eq!(reverted, vec![v3.id]);
    }
}
