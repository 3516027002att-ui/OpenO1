use std::collections::HashMap;
use std::collections::HashSet;

use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use rusqlite::types::Value;

use crate::db::DbEngine;
use crate::db::ReadPriority;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::fts::FtsMatchMode;
use crate::fts::bm25_to_relevance_bps;
use crate::fts::compile_fts_query;
use crate::fts::delete_fts_document;
use crate::fts::upsert_fts_document;
use crate::models::AppendThinkingEntry;
use crate::models::CreateMemory;
use crate::models::CreateThinkingThread;
use crate::models::DreamConfig;
use crate::models::DreamRun;
use crate::models::DreamRunStatus;
use crate::models::DreamTriggerKind;
use crate::models::FinishDreamRun;
use crate::models::MemoryEntry;
use crate::models::MemoryLayer;
use crate::models::MemoryMeshEdge;
use crate::models::MemoryStatus;
use crate::models::MemoryTrack;
use crate::models::RecallEntityKind;
use crate::models::RecallHit;
use crate::models::RecallRequest;
use crate::models::ThinkingThread;
use crate::models::ThinkingThreadEntry;
use crate::models::ThinkingThreadStatus;
use crate::models::UpdateMemoryPatch;
use crate::models::UpdateThinkingThread;
use crate::models::UpsertMemoryMeshEdge;
use crate::models::WriteActor;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

/// Repository for Dual-Track 5-Layer `memories`, `memory_mesh_edges`, `thinking_threads`,
/// `dream_config`/`dream_runs`, and sub-millisecond hybrid parallel `memory_recall`.
#[derive(Clone)]
pub struct MemoryRepo {
    db: DbEngine,
}

impl MemoryRepo {
    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    // -----------------------------------------------------------------------
    // Dual-Track 5-Layer Memories (Append-Only Version Chain + CAS Lock)
    // -----------------------------------------------------------------------

    pub async fn create_memory(
        &self,
        actor: WriteActor,
        input: CreateMemory,
    ) -> StorageResult<MemoryEntry> {
        if input.summary_text.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "memory summary_text cannot be empty".to_string(),
            ));
        }
        if actor == WriteActor::Dream && input.layer.track() == MemoryTrack::Active {
            return Err(StorageError::Locked {
                entity: "memory",
                id: input.layer.as_str().to_string(),
                reason: "Dream cannot create active-track (L-A1/L-A2) memories".to_string(),
            });
        }
        if actor == WriteActor::ChatRuntime && input.layer == MemoryLayer::LA1 {
            return Err(StorageError::Locked {
                entity: "memory",
                id: "L-A1".to_string(),
                reason: "L-A1 persistent instructions can only be authored by the user".to_string(),
            });
        }

        let id = new_id("mem");
        let chain_id = id.clone();
        let short_suffix = &id[4..16.min(id.len())];
        let anchor_handle = format!("{}{}", input.layer.anchor_prefix(), short_suffix);
        let tags_json = serde_json::to_string(&input.tags)?;
        let confidence_bps = input.confidence_bps.min(10_000);
        let salience_bps = input.salience_bps.min(10_000);
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO memories (
                        id, chain_id, previous_version_id, track, layer, status,
                        version, user_locked, anchor_handle, title, summary_text,
                        detail_text, tags_json, source_chat_id, source_node_range,
                        confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                        last_confirmed_at_ms
                     ) VALUES (
                        ?1, ?2, NULL, ?3, ?4, 'active',
                        1, ?5, ?6, ?7, ?8,
                        ?9, ?10, ?11, ?12,
                        ?13, ?14, ?15, ?15,
                        ?15
                     )",
                    params![
                        id,
                        chain_id,
                        input.layer.track().as_str(),
                        input.layer.as_str(),
                        i64::from(input.user_locked),
                        anchor_handle,
                        input.title,
                        input.summary_text,
                        input.detail_text,
                        tags_json,
                        input.source_chat_id,
                        input.source_node_range,
                        i64::from(confidence_bps),
                        i64::from(salience_bps),
                        u64_to_i64(now),
                    ],
                )?;

                let fts_body =
                    combine_memory_fts_body(&input.summary_text, &input.detail_text, &input.tags);
                upsert_fts_document(
                    tx,
                    RecallEntityKind::Memory.as_str(),
                    &id,
                    input.source_chat_id.as_deref().unwrap_or("global"),
                    input.layer.as_str(),
                    &input.title,
                    &fts_body,
                )?;

                Ok(MemoryEntry {
                    id,
                    chain_id,
                    previous_version_id: None,
                    track: input.layer.track(),
                    layer: input.layer,
                    status: MemoryStatus::Active,
                    version: 1,
                    user_locked: input.user_locked,
                    anchor_handle,
                    title: input.title,
                    summary_text: input.summary_text,
                    detail_text: input.detail_text,
                    tags: input.tags,
                    source_chat_id: input.source_chat_id,
                    source_node_range: input.source_node_range,
                    confidence_bps,
                    salience_bps,
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_confirmed_at_ms: now,
                })
            })
            .await
    }

    pub async fn get_memory(&self, id: &str) -> StorageResult<Option<MemoryEntry>> {
        let id = id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, chain_id, previous_version_id, track, layer, status,
                            version, user_locked, anchor_handle, title, summary_text,
                            detail_text, tags_json, source_chat_id, source_node_range,
                            confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                            last_confirmed_at_ms
                     FROM memories WHERE id = ?1",
                    params![id],
                    row_to_memory_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    pub async fn get_active_memory_by_anchor(
        &self,
        anchor_handle: &str,
    ) -> StorageResult<Option<MemoryEntry>> {
        let anchor = anchor_handle.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, chain_id, previous_version_id, track, layer, status,
                            version, user_locked, anchor_handle, title, summary_text,
                            detail_text, tags_json, source_chat_id, source_node_range,
                            confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                            last_confirmed_at_ms
                     FROM memories WHERE anchor_handle = ?1 AND status = 'active'",
                    params![anchor],
                    row_to_memory_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    /// Lists active memories strictly ordered by `(created_at_ms ASC, id ASC)` per layer to
    /// guarantee append-only Zone-1 Prefix-Cache stability (PRD §4.2).
    pub async fn list_memories(
        &self,
        layer: Option<MemoryLayer>,
        status: Option<MemoryStatus>,
    ) -> StorageResult<Vec<MemoryEntry>> {
        let status = status.unwrap_or(MemoryStatus::Active);
        self.db
            .read_interactive(move |conn| {
                let mut out = Vec::new();
                if let Some(l) = layer {
                    let mut stmt = conn.prepare(
                        "SELECT id, chain_id, previous_version_id, track, layer, status,
                                version, user_locked, anchor_handle, title, summary_text,
                                detail_text, tags_json, source_chat_id, source_node_range,
                                confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                                last_confirmed_at_ms
                         FROM memories
                         WHERE status = ?1 AND layer = ?2
                         ORDER BY created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query(params![status.as_str(), l.as_str()])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_memory_sql(row)??);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, chain_id, previous_version_id, track, layer, status,
                                version, user_locked, anchor_handle, title, summary_text,
                                detail_text, tags_json, source_chat_id, source_node_range,
                                confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                                last_confirmed_at_ms
                         FROM memories
                         WHERE status = ?1
                         ORDER BY layer ASC, created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query(params![status.as_str()])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_memory_sql(row)??);
                    }
                }
                Ok(out)
            })
            .await
    }

    /// Returns the full Append-Only version chain for a logical `chain_id` (newest version first).
    pub async fn get_memory_version_chain(
        &self,
        chain_id: &str,
    ) -> StorageResult<Vec<MemoryEntry>> {
        let chain_id = chain_id.to_string();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, chain_id, previous_version_id, track, layer, status,
                            version, user_locked, anchor_handle, title, summary_text,
                            detail_text, tags_json, source_chat_id, source_node_range,
                            confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                            last_confirmed_at_ms
                     FROM memories
                     WHERE chain_id = ?1
                     ORDER BY version DESC",
                )?;
                let mut rows = stmt.query(params![chain_id])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_memory_sql(row)??);
                }
                Ok(out)
            })
            .await
    }

    /// Append-Only CAS update for personal memories (PRD §4.2, §4.3):
    /// - Marks old row `superseded` via `WHERE id = ? AND version = ? AND user_locked = 0`
    ///   (for `Dream` / `ChatRuntime`; `User` can edit locked items while still guarded by `version`).
    /// - Inserts a brand-new row (`version + 1`, `previous_version_id = old.id`, same `chain_id`
    ///   and `anchor_handle`), preserving original `created_at_ms` so Zone-1 append order never shifts!
    /// - Atomically updates `search_fts`.
    pub async fn update_memory_cas(
        &self,
        id: &str,
        actor: WriteActor,
        patch: UpdateMemoryPatch,
    ) -> StorageResult<MemoryEntry> {
        let id = id.to_string();
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                let current = tx
                    .query_row(
                        "SELECT id, chain_id, previous_version_id, track, layer, status,
                                version, user_locked, anchor_handle, title, summary_text,
                                detail_text, tags_json, source_chat_id, source_node_range,
                                confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                                last_confirmed_at_ms
                         FROM memories WHERE id = ?1",
                        params![id],
                        row_to_memory_sql,
                    )
                    .optional()?
                    .transpose()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "memory",
                        id: id.clone(),
                    })?;

                if current.status != MemoryStatus::Active {
                    return Err(StorageError::Conflict {
                        entity: "memory",
                        id,
                        reason: format!("memory is {:?}, not active", current.status),
                    });
                }

                if actor != WriteActor::User {
                    if current.layer == MemoryLayer::LA1 {
                        return Err(StorageError::Locked {
                            entity: "memory",
                            id,
                            reason: "L-A1 persistent instructions cannot be modified automatically"
                                .to_string(),
                        });
                    }
                    if actor == WriteActor::Dream && current.layer == MemoryLayer::LA2 {
                        return Err(StorageError::Locked {
                            entity: "memory",
                            id,
                            reason: "Dream cannot overwrite user-pinned L-A2 memory".to_string(),
                        });
                    }
                    if current.user_locked {
                        return Err(StorageError::Locked {
                            entity: "memory",
                            id,
                            reason: "memory is user_locked".to_string(),
                        });
                    }
                }

                // Explicit SQL-level CAS guard (`WHERE id = ? AND version = ? AND user_locked = 0`
                // for non-User actors) guaranteeing zero TOCTOU overwrite.
                let changed = if actor == WriteActor::User {
                    tx.execute(
                        "UPDATE memories
                         SET status = 'superseded', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active'",
                        params![id, u64_to_i64(patch.expected_version), u64_to_i64(now)],
                    )?
                } else {
                    tx.execute(
                        "UPDATE memories
                         SET status = 'superseded', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active' AND user_locked = 0",
                        params![id, u64_to_i64(patch.expected_version), u64_to_i64(now)],
                    )?
                };
                if changed == 0 {
                    return Err(StorageError::Conflict {
                        entity: "memory",
                        id,
                        reason: format!(
                            "CAS version mismatch: expected {}, actual {}",
                            patch.expected_version, current.version
                        ),
                    });
                }

                delete_fts_document(tx, RecallEntityKind::Memory.as_str(), &current.id)?;

                let new_row_id = new_id("mem");
                let next_version = current.version.saturating_add(1);
                let title = patch.title.unwrap_or(current.title);
                let summary_text = patch.summary_text.unwrap_or(current.summary_text);
                let detail_text = patch.detail_text.unwrap_or(current.detail_text);
                let tags = patch.tags.unwrap_or(current.tags);
                let user_locked = if actor == WriteActor::User {
                    patch.user_locked.unwrap_or(current.user_locked)
                } else {
                    current.user_locked
                };
                let source_chat_id = patch.source_chat_id.unwrap_or(current.source_chat_id);
                let source_node_range =
                    patch.source_node_range.unwrap_or(current.source_node_range);
                let confidence_bps = patch
                    .confidence_bps
                    .unwrap_or(current.confidence_bps)
                    .min(10_000);
                let salience_bps = patch
                    .salience_bps
                    .unwrap_or(current.salience_bps)
                    .min(10_000);
                let tags_json = serde_json::to_string(&tags)?;

                tx.execute(
                    "INSERT INTO memories (
                        id, chain_id, previous_version_id, track, layer, status,
                        version, user_locked, anchor_handle, title, summary_text,
                        detail_text, tags_json, source_chat_id, source_node_range,
                        confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                        last_confirmed_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, 'active',
                        ?6, ?7, ?8, ?9, ?10,
                        ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18,
                        ?18
                     )",
                    params![
                        new_row_id,
                        current.chain_id,
                        current.id,
                        current.track.as_str(),
                        current.layer.as_str(),
                        u64_to_i64(next_version),
                        i64::from(user_locked),
                        current.anchor_handle,
                        title,
                        summary_text,
                        detail_text,
                        tags_json,
                        source_chat_id,
                        source_node_range,
                        i64::from(confidence_bps),
                        i64::from(salience_bps),
                        u64_to_i64(current.created_at_ms),
                        u64_to_i64(now),
                    ],
                )?;

                let fts_body = combine_memory_fts_body(&summary_text, &detail_text, &tags);
                upsert_fts_document(
                    tx,
                    RecallEntityKind::Memory.as_str(),
                    &new_row_id,
                    source_chat_id.as_deref().unwrap_or("global"),
                    current.layer.as_str(),
                    &title,
                    &fts_body,
                )?;

                Ok(MemoryEntry {
                    id: new_row_id,
                    chain_id: current.chain_id,
                    previous_version_id: Some(current.id),
                    track: current.track,
                    layer: current.layer,
                    status: MemoryStatus::Active,
                    version: next_version,
                    user_locked,
                    anchor_handle: current.anchor_handle,
                    title,
                    summary_text,
                    detail_text,
                    tags,
                    source_chat_id,
                    source_node_range,
                    confidence_bps,
                    salience_bps,
                    created_at_ms: current.created_at_ms,
                    updated_at_ms: now,
                    last_confirmed_at_ms: now,
                })
            })
            .await
    }

    /// Soft-deletes a memory with CAS optimistic lock (`status = 'deleted'`, never physically wiped).
    pub async fn soft_delete_memory_cas(
        &self,
        id: &str,
        expected_version: u64,
        actor: WriteActor,
    ) -> StorageResult<()> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let row: Option<(String, String, i64, i64)> = tx
                    .query_row(
                        "SELECT layer, status, version, user_locked FROM memories WHERE id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                let Some((layer, status, ver, locked)) = row else {
                    return Err(StorageError::NotFound {
                        entity: "memory",
                        id,
                    });
                };
                if status != "active" {
                    return Err(StorageError::Conflict {
                        entity: "memory",
                        id,
                        reason: format!("memory is '{status}', not active"),
                    });
                }
                if actor != WriteActor::User {
                    if layer == "L-A1" || (actor == WriteActor::Dream && layer == "L-A2") {
                        return Err(StorageError::Locked {
                            entity: "memory",
                            id,
                            reason: format!("cannot automatically delete active-track {layer}"),
                        });
                    }
                    if locked != 0 {
                        return Err(StorageError::Locked {
                            entity: "memory",
                            id,
                            reason: "memory is user_locked".to_string(),
                        });
                    }
                }

                let changed = if actor == WriteActor::User {
                    tx.execute(
                        "UPDATE memories SET status = 'deleted', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active'",
                        params![id, u64_to_i64(expected_version), u64_to_i64(now)],
                    )?
                } else {
                    tx.execute(
                        "UPDATE memories SET status = 'deleted', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active' AND user_locked = 0",
                        params![id, u64_to_i64(expected_version), u64_to_i64(now)],
                    )?
                };
                if changed == 0 {
                    return Err(StorageError::Conflict {
                        entity: "memory",
                        id,
                        reason: format!(
                            "CAS version mismatch: expected {expected_version}, actual {ver}"
                        ),
                    });
                }
                delete_fts_document(tx, RecallEntityKind::Memory.as_str(), &id)?;
                Ok(())
            })
            .await
    }

    /// Restores any `deleted` or `superseded` historical memory version by appending a new
    /// `active` version to its chain (superseding any currently active head in the same chain).
    pub async fn restore_memory(&self, historical_id: &str) -> StorageResult<MemoryEntry> {
        let historical_id = historical_id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let target = tx
                    .query_row(
                        "SELECT id, chain_id, previous_version_id, track, layer, status,
                                version, user_locked, anchor_handle, title, summary_text,
                                detail_text, tags_json, source_chat_id, source_node_range,
                                confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                                last_confirmed_at_ms
                         FROM memories WHERE id = ?1",
                        params![historical_id],
                        row_to_memory_sql,
                    )
                    .optional()?
                    .transpose()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "memory",
                        id: historical_id.clone(),
                    })?;

                if target.status == MemoryStatus::Active {
                    return Ok(target);
                }

                // Supersede any existing active head in the same chain before restoring.
                let active_head: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT id, version FROM memories
                         WHERE chain_id = ?1 AND status = 'active'",
                        params![target.chain_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let max_ver: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(version), 0) FROM memories WHERE chain_id = ?1",
                    params![target.chain_id],
                    |r| r.get(0),
                )?;

                if let Some((active_id, _)) = &active_head {
                    tx.execute(
                        "UPDATE memories SET status = 'superseded', updated_at_ms = ?2 WHERE id = ?1",
                        params![active_id, u64_to_i64(now)],
                    )?;
                    delete_fts_document(tx, RecallEntityKind::Memory.as_str(), active_id)?;
                }

                let new_row_id = new_id("mem");
                let next_version = i64_to_u64(max_ver).saturating_add(1);
                let prev_id = active_head
                    .map(|(aid, _)| aid)
                    .unwrap_or_else(|| target.id.clone());
                let tags_json = serde_json::to_string(&target.tags)?;

                tx.execute(
                    "INSERT INTO memories (
                        id, chain_id, previous_version_id, track, layer, status,
                        version, user_locked, anchor_handle, title, summary_text,
                        detail_text, tags_json, source_chat_id, source_node_range,
                        confidence_bps, salience_bps, created_at_ms, updated_at_ms,
                        last_confirmed_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, 'active',
                        ?6, ?7, ?8, ?9, ?10,
                        ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18,
                        ?18
                     )",
                    params![
                        new_row_id,
                        target.chain_id,
                        prev_id,
                        target.track.as_str(),
                        target.layer.as_str(),
                        u64_to_i64(next_version),
                        i64::from(target.user_locked),
                        target.anchor_handle,
                        target.title,
                        target.summary_text,
                        target.detail_text,
                        tags_json,
                        target.source_chat_id,
                        target.source_node_range,
                        i64::from(target.confidence_bps),
                        i64::from(target.salience_bps),
                        u64_to_i64(target.created_at_ms),
                        u64_to_i64(now),
                    ],
                )?;

                let fts_body = combine_memory_fts_body(
                    &target.summary_text,
                    &target.detail_text,
                    &target.tags,
                );
                upsert_fts_document(
                    tx,
                    RecallEntityKind::Memory.as_str(),
                    &new_row_id,
                    target.source_chat_id.as_deref().unwrap_or("global"),
                    target.layer.as_str(),
                    &target.title,
                    &fts_body,
                )?;

                Ok(MemoryEntry {
                    id: new_row_id,
                    chain_id: target.chain_id,
                    previous_version_id: Some(prev_id),
                    track: target.track,
                    layer: target.layer,
                    status: MemoryStatus::Active,
                    version: next_version,
                    user_locked: target.user_locked,
                    anchor_handle: target.anchor_handle,
                    title: target.title,
                    summary_text: target.summary_text,
                    detail_text: target.detail_text,
                    tags: target.tags,
                    source_chat_id: target.source_chat_id,
                    source_node_range: target.source_node_range,
                    confidence_bps: target.confidence_bps,
                    salience_bps: target.salience_bps,
                    created_at_ms: target.created_at_ms,
                    updated_at_ms: now,
                    last_confirmed_at_ms: now,
                })
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Memory Mesh Edges (Causal Association Graph)
    // -----------------------------------------------------------------------

    pub async fn upsert_mesh_edge(
        &self,
        input: UpsertMemoryMeshEdge,
    ) -> StorageResult<MemoryMeshEdge> {
        let id = new_id("edge");
        let weight_bps = input.weight_bps.min(10_000);
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO memory_mesh_edges (
                        id, from_kind, from_id, to_kind, to_id, relation_type,
                        rationale, weight_bps, created_by, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(from_kind, from_id, to_kind, to_id, relation_type) DO UPDATE SET
                        rationale = excluded.rationale,
                        weight_bps = excluded.weight_bps",
                    params![
                        id,
                        input.from_kind,
                        input.from_id,
                        input.to_kind,
                        input.to_id,
                        input.relation_type,
                        input.rationale,
                        i64::from(weight_bps),
                        input.created_by,
                        u64_to_i64(now),
                    ],
                )?;
                tx.query_row(
                    "SELECT id, from_kind, from_id, to_kind, to_id, relation_type,
                            rationale, weight_bps, created_by, created_at_ms
                     FROM memory_mesh_edges
                     WHERE from_kind = ?1 AND from_id = ?2
                       AND to_kind = ?3 AND to_id = ?4
                       AND relation_type = ?5",
                    params![
                        input.from_kind,
                        input.from_id,
                        input.to_kind,
                        input.to_id,
                        input.relation_type,
                    ],
                    row_to_mesh_edge,
                )
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn list_mesh_edges(
        &self,
        node_id: Option<&str>,
        limit: usize,
    ) -> StorageResult<Vec<MemoryMeshEdge>> {
        let node_id = node_id.map(str::to_string);
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.db
            .read_interactive(move |conn| {
                let mut out = Vec::new();
                if let Some(nid) = node_id {
                    let mut stmt = conn.prepare(
                        "SELECT id, from_kind, from_id, to_kind, to_id, relation_type,
                                rationale, weight_bps, created_by, created_at_ms
                         FROM memory_mesh_edges
                         WHERE from_id = ?1 OR to_id = ?1
                         ORDER BY weight_bps DESC, created_at_ms DESC
                         LIMIT ?2",
                    )?;
                    let mut rows = stmt.query(params![nid, limit])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_mesh_edge(row)?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, from_kind, from_id, to_kind, to_id, relation_type,
                                rationale, weight_bps, created_by, created_at_ms
                         FROM memory_mesh_edges
                         ORDER BY created_at_ms DESC
                         LIMIT ?1",
                    )?;
                    let mut rows = stmt.query(params![limit])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_mesh_edge(row)?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn delete_mesh_edge(&self, id: &str) -> StorageResult<bool> {
        let id = id.to_string();
        self.db
            .write_tx(move |tx| {
                let changed =
                    tx.execute("DELETE FROM memory_mesh_edges WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Thinking Threads & Entries (Multi-Topic Viewpoint Evolution)
    // -----------------------------------------------------------------------

    pub async fn create_thinking_thread(
        &self,
        input: CreateThinkingThread,
    ) -> StorageResult<ThinkingThread> {
        let topic = input.topic.trim().to_string();
        if topic.is_empty() {
            return Err(StorageError::InvalidArgument(
                "thinking thread topic cannot be empty".to_string(),
            ));
        }
        let id = new_id("thd");
        let slug = input
            .slug
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| make_slug(&topic, &id));
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO thinking_threads (
                        id, topic, slug, summary_line, status, merged_into_thread_id,
                        version, user_locked, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, 'active', NULL, 1, ?5, ?6, ?6)",
                    params![
                        id,
                        topic,
                        slug,
                        input.summary_line,
                        i64::from(input.user_locked),
                        u64_to_i64(now),
                    ],
                )?;
                Ok(ThinkingThread {
                    id,
                    topic,
                    slug,
                    summary_line: input.summary_line,
                    status: ThinkingThreadStatus::Active,
                    merged_into_thread_id: None,
                    version: 1,
                    user_locked: input.user_locked,
                    created_at_ms: now,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn list_thinking_threads(
        &self,
        status: Option<ThinkingThreadStatus>,
    ) -> StorageResult<Vec<ThinkingThread>> {
        self.db
            .read_interactive(move |conn| {
                let mut out = Vec::new();
                if let Some(st) = status {
                    let mut stmt = conn.prepare(
                        "SELECT id, topic, slug, summary_line, status, merged_into_thread_id,
                                version, user_locked, created_at_ms, updated_at_ms
                         FROM thinking_threads
                         WHERE status = ?1
                         ORDER BY created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query(params![st.as_str()])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_thinking_thread(row)?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, topic, slug, summary_line, status, merged_into_thread_id,
                                version, user_locked, created_at_ms, updated_at_ms
                         FROM thinking_threads
                         ORDER BY updated_at_ms DESC, id ASC",
                    )?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_thinking_thread(row)?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn update_thinking_thread_cas(
        &self,
        id: &str,
        actor: WriteActor,
        patch: UpdateThinkingThread,
    ) -> StorageResult<ThinkingThread> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut thread = tx
                    .query_row(
                        "SELECT id, topic, slug, summary_line, status, merged_into_thread_id,
                                version, user_locked, created_at_ms, updated_at_ms
                         FROM thinking_threads WHERE id = ?1",
                        params![id],
                        row_to_thinking_thread,
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "thinking_thread",
                        id: id.clone(),
                    })?;

                if actor != WriteActor::User && thread.user_locked {
                    return Err(StorageError::Locked {
                        entity: "thinking_thread",
                        id,
                        reason: "thinking thread is user_locked".to_string(),
                    });
                }

                if let Some(topic) = patch.topic {
                    let t = topic.trim().to_string();
                    if !t.is_empty() {
                        thread.topic = t;
                    }
                }
                if let Some(summary) = patch.summary_line {
                    thread.summary_line = summary;
                }
                if let Some(status) = patch.status {
                    thread.status = status;
                }
                if actor == WriteActor::User
                    && let Some(locked) = patch.user_locked
                {
                    thread.user_locked = locked;
                }
                let next_ver = thread.version.saturating_add(1);
                thread.updated_at_ms = now;

                let changed = if actor == WriteActor::User {
                    tx.execute(
                        "UPDATE thinking_threads
                         SET topic = ?3, summary_line = ?4, status = ?5,
                             user_locked = ?6, version = ?7, updated_at_ms = ?8
                         WHERE id = ?1 AND version = ?2",
                        params![
                            thread.id,
                            u64_to_i64(patch.expected_version),
                            thread.topic,
                            thread.summary_line,
                            thread.status.as_str(),
                            i64::from(thread.user_locked),
                            u64_to_i64(next_ver),
                            u64_to_i64(now),
                        ],
                    )?
                } else {
                    tx.execute(
                        "UPDATE thinking_threads
                         SET topic = ?3, summary_line = ?4, status = ?5,
                             version = ?6, updated_at_ms = ?7
                         WHERE id = ?1 AND version = ?2 AND user_locked = 0",
                        params![
                            thread.id,
                            u64_to_i64(patch.expected_version),
                            thread.topic,
                            thread.summary_line,
                            thread.status.as_str(),
                            u64_to_i64(next_ver),
                            u64_to_i64(now),
                        ],
                    )?
                };
                if changed == 0 {
                    return Err(StorageError::Conflict {
                        entity: "thinking_thread",
                        id,
                        reason: format!(
                            "CAS version mismatch: expected {}, actual {}",
                            patch.expected_version, thread.version
                        ),
                    });
                }
                thread.version = next_ver;
                Ok(thread)
            })
            .await
    }

    pub async fn append_thinking_entry(
        &self,
        input: AppendThinkingEntry,
    ) -> StorageResult<ThinkingThreadEntry> {
        if input.viewpoint_delta.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "thinking thread entry viewpoint_delta cannot be empty".to_string(),
            ));
        }
        let id = new_id("tent");
        let now = now_epoch_ms();
        let occurred_at_ms = input.occurred_at_ms.unwrap_or(now);

        self.db
            .write_tx(move |tx| {
                let topic: String = tx
                    .query_row(
                        "SELECT topic FROM thinking_threads WHERE id = ?1",
                        params![input.thread_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "thinking_thread",
                        id: input.thread_id.clone(),
                    })?;

                let max_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM thinking_thread_entries WHERE thread_id = ?1",
                    params![input.thread_id],
                    |r| r.get(0),
                )?;
                let seq = i64_to_u64(max_seq).saturating_add(1);

                tx.execute(
                    "INSERT INTO thinking_thread_entries (
                        id, thread_id, seq, occurred_at_ms, viewpoint_delta,
                        source_chat_id, source_node_id, anchor_ref, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        id,
                        input.thread_id,
                        u64_to_i64(seq),
                        u64_to_i64(occurred_at_ms),
                        input.viewpoint_delta,
                        input.source_chat_id,
                        input.source_node_id,
                        input.anchor_ref,
                        u64_to_i64(now),
                    ],
                )?;

                tx.execute(
                    "UPDATE thinking_threads SET updated_at_ms = ?2 WHERE id = ?1",
                    params![input.thread_id, u64_to_i64(now)],
                )?;

                upsert_fts_document(
                    tx,
                    RecallEntityKind::ThinkingEntry.as_str(),
                    &id,
                    &input.thread_id,
                    "thinking",
                    &topic,
                    &input.viewpoint_delta,
                )?;

                Ok(ThinkingThreadEntry {
                    id,
                    thread_id: input.thread_id,
                    seq,
                    occurred_at_ms,
                    viewpoint_delta: input.viewpoint_delta,
                    source_chat_id: input.source_chat_id,
                    source_node_id: input.source_node_id,
                    anchor_ref: input.anchor_ref,
                    created_at_ms: now,
                })
            })
            .await
    }

    pub async fn list_thinking_entries(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> StorageResult<Vec<ThinkingThreadEntry>> {
        let thread_id = thread_id.to_string();
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, thread_id, seq, occurred_at_ms, viewpoint_delta,
                            source_chat_id, source_node_id, anchor_ref, created_at_ms
                     FROM thinking_thread_entries
                     WHERE thread_id = ?1
                     ORDER BY seq ASC
                     LIMIT ?2",
                )?;
                let mut rows = stmt.query(params![thread_id, limit])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_thinking_entry(row)?);
                }
                Ok(out)
            })
            .await
    }

    /// Merges `source_thread_id` into `target_thread_id`, re-sequencing moved entries cleanly.
    pub async fn merge_thinking_threads(
        &self,
        source_thread_id: &str,
        target_thread_id: &str,
    ) -> StorageResult<usize> {
        if source_thread_id == target_thread_id {
            return Err(StorageError::InvalidArgument(
                "cannot merge a thinking thread into itself".to_string(),
            ));
        }
        let source_id = source_thread_id.to_string();
        let target_id = target_thread_id.to_string();
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                let target_topic: String = tx
                    .query_row(
                        "SELECT topic FROM thinking_threads WHERE id = ?1",
                        params![target_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "thinking_thread",
                        id: target_id.clone(),
                    })?;

                let mut stmt = tx.prepare(
                    "SELECT id, viewpoint_delta FROM thinking_thread_entries
                     WHERE thread_id = ?1 ORDER BY seq ASC",
                )?;
                let entries: Vec<(String, String)> = stmt
                    .query_map(params![source_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                let max_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM thinking_thread_entries WHERE thread_id = ?1",
                    params![target_id],
                    |r| r.get(0),
                )?;
                let mut next_seq = i64_to_u64(max_seq);

                for (eid, delta) in &entries {
                    next_seq = next_seq.saturating_add(1);
                    tx.execute(
                        "UPDATE thinking_thread_entries
                         SET thread_id = ?2, seq = ?3
                         WHERE id = ?1",
                        params![eid, target_id, u64_to_i64(next_seq)],
                    )?;
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ThinkingEntry.as_str(),
                        eid,
                        &target_id,
                        "thinking",
                        &target_topic,
                        delta,
                    )?;
                }

                tx.execute(
                    "UPDATE thinking_threads
                     SET status = 'merged', merged_into_thread_id = ?2, updated_at_ms = ?3
                     WHERE id = ?1",
                    params![source_id, target_id, u64_to_i64(now)],
                )?;
                tx.execute(
                    "UPDATE thinking_threads SET updated_at_ms = ?2 WHERE id = ?1",
                    params![target_id, u64_to_i64(now)],
                )?;

                Ok(entries.len())
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Dream Config (B1 Defaults) & Dream Runs Ledger
    // -----------------------------------------------------------------------

    pub async fn get_dream_config(&self) -> StorageResult<DreamConfig> {
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT enabled, idle_auto_enabled, idle_minutes, min_pending_turns,
                            nightly_window_enabled, nightly_start_hour, nightly_end_hour,
                            daily_token_budget, image_captioning_enabled, updated_at_ms
                     FROM dream_config WHERE id = 1",
                    [],
                    row_to_dream_config,
                )
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn put_dream_config(&self, mut cfg: DreamConfig) -> StorageResult<DreamConfig> {
        if cfg.nightly_start_hour > 23 || cfg.nightly_end_hour > 23 {
            return Err(StorageError::InvalidArgument(
                "nightly_start_hour and nightly_end_hour must be in 0..=23".to_string(),
            ));
        }
        cfg.updated_at_ms = now_epoch_ms();
        let saved = cfg.clone();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE dream_config SET
                        enabled = ?1,
                        idle_auto_enabled = ?2,
                        idle_minutes = ?3,
                        min_pending_turns = ?4,
                        nightly_window_enabled = ?5,
                        nightly_start_hour = ?6,
                        nightly_end_hour = ?7,
                        daily_token_budget = ?8,
                        image_captioning_enabled = ?9,
                        updated_at_ms = ?10
                     WHERE id = 1",
                    params![
                        i64::from(cfg.enabled),
                        i64::from(cfg.idle_auto_enabled),
                        i64::from(cfg.idle_minutes),
                        i64::from(cfg.min_pending_turns),
                        i64::from(cfg.nightly_window_enabled),
                        i64::from(cfg.nightly_start_hour),
                        i64::from(cfg.nightly_end_hour),
                        u64_to_i64(cfg.daily_token_budget),
                        i64::from(cfg.image_captioning_enabled),
                        u64_to_i64(cfg.updated_at_ms),
                    ],
                )?;
                Ok(saved)
            })
            .await
    }

    /// Starts a new Dream run, enforcing machine-wide single-flight exclusivity at the SQL layer!
    pub async fn start_dream_run(&self, trigger: DreamTriggerKind) -> StorageResult<DreamRun> {
        let id = new_id("drm");
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let running_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM dream_runs WHERE status = 'running' LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(existing) = running_id {
                    return Err(StorageError::Conflict {
                        entity: "dream_run",
                        id: existing,
                        reason: "a Dream consolidation run is already in progress".to_string(),
                    });
                }

                tx.execute(
                    "INSERT INTO dream_runs (
                        id, trigger_kind, status, started_at_ms
                     ) VALUES (?1, ?2, 'running', ?3)",
                    params![id, trigger.as_str(), u64_to_i64(now)],
                )?;

                Ok(DreamRun {
                    id,
                    trigger_kind: trigger,
                    status: DreamRunStatus::Running,
                    started_at_ms: now,
                    finished_at_ms: None,
                    nodes_digested: 0,
                    memories_created: 0,
                    memories_updated: 0,
                    edges_created: 0,
                    threads_updated: 0,
                    titles_updated: 0,
                    images_captioned: 0,
                    tokens_used: 0,
                    changes: Vec::new(),
                    error_message: None,
                })
            })
            .await
    }

    pub async fn finish_dream_run(
        &self,
        run_id: &str,
        summary: FinishDreamRun,
    ) -> StorageResult<DreamRun> {
        let run_id = run_id.to_string();
        let now = now_epoch_ms();
        let status = summary.status.unwrap_or(DreamRunStatus::Completed);
        let changes_json = serde_json::to_string(&summary.changes)?;

        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE dream_runs SET
                        status = ?2,
                        finished_at_ms = ?3,
                        nodes_digested = ?4,
                        memories_created = ?5,
                        memories_updated = ?6,
                        edges_created = ?7,
                        threads_updated = ?8,
                        titles_updated = ?9,
                        images_captioned = ?10,
                        tokens_used = ?11,
                        changes_json = ?12,
                        error_message = ?13
                     WHERE id = ?1",
                    params![
                        run_id,
                        status.as_str(),
                        u64_to_i64(now),
                        u64_to_i64(summary.nodes_digested),
                        u64_to_i64(summary.memories_created),
                        u64_to_i64(summary.memories_updated),
                        u64_to_i64(summary.edges_created),
                        u64_to_i64(summary.threads_updated),
                        u64_to_i64(summary.titles_updated),
                        u64_to_i64(summary.images_captioned),
                        u64_to_i64(summary.tokens_used),
                        changes_json,
                        summary.error_message,
                    ],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "dream_run",
                        id: run_id,
                    });
                }
                tx.query_row(
                    "SELECT id, trigger_kind, status, started_at_ms, finished_at_ms,
                            nodes_digested, memories_created, memories_updated,
                            edges_created, threads_updated, titles_updated,
                            images_captioned, tokens_used, changes_json, error_message
                     FROM dream_runs WHERE id = ?1",
                    params![run_id],
                    row_to_dream_run_sql,
                )?
            })
            .await
    }

    pub async fn list_dream_runs(&self, limit: usize) -> StorageResult<Vec<DreamRun>> {
        let limit = i64::try_from(limit.clamp(1, 200)).unwrap_or(200);
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, trigger_kind, status, started_at_ms, finished_at_ms,
                            nodes_digested, memories_created, memories_updated,
                            edges_created, threads_updated, titles_updated,
                            images_captioned, tokens_used, changes_json, error_message
                     FROM dream_runs
                     ORDER BY started_at_ms DESC
                     LIMIT ?1",
                )?;
                let mut rows = stmt.query(params![limit])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_dream_run_sql(row)??);
                }
                Ok(out)
            })
            .await
    }

    /// Sums tokens consumed by Dream since `since_epoch_ms` for daily hard budget enforcement.
    pub async fn dream_tokens_used_since(&self, since_epoch_ms: u64) -> StorageResult<u64> {
        self.db
            .read_background(move |conn| {
                let sum: i64 = conn.query_row(
                    "SELECT COALESCE(SUM(tokens_used), 0) FROM dream_runs WHERE started_at_ms >= ?1",
                    params![u64_to_i64(since_epoch_ms)],
                    |r| r.get(0),
                )?;
                Ok(i64_to_u64(sum))
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Sub-Millisecond Parallel Hybrid Recall (`memory_recall`)
    // -----------------------------------------------------------------------

    /// Executes direct anchor/ID resolution + hybrid CJK/Code FTS5 search on the concurrent
    /// WAL read-only pool using the reserved **Interactive Chat priority lane**.
    pub async fn recall(&self, req: RecallRequest) -> StorageResult<Vec<RecallHit>> {
        self.recall_with_priority(req, ReadPriority::Interactive)
            .await
    }

    pub async fn recall_with_priority(
        &self,
        req: RecallRequest,
        priority: ReadPriority,
    ) -> StorageResult<Vec<RecallHit>> {
        let limit = req.limit.clamp(1, 100);
        self.db
            .read(priority, move |conn| execute_recall(conn, &req, limit))
            .await
    }
}

fn execute_recall(
    conn: &Connection,
    req: &RecallRequest,
    limit: usize,
) -> StorageResult<Vec<RecallHit>> {
    let mut hits: Vec<RecallHit> = Vec::with_capacity(limit);
    let mut seen: HashSet<(RecallEntityKind, String)> = HashSet::new();

    // Compute allowed entity kinds BEFORE resolving refs so Chat <-> Work memory isolation
    // (PRD §4.1) holds identically for both direct `refs` and FTS5 queries.
    let allowed_kinds: Vec<RecallEntityKind> = if req.entity_kinds.is_empty() {
        // Default Chat recall NEVER crosses into Work-only `ProjectMemory` (PRD §4.1).
        vec![
            RecallEntityKind::Memory,
            RecallEntityKind::ChatNode,
            RecallEntityKind::ThinkingEntry,
        ]
    } else {
        req.entity_kinds.clone()
    };

    // 1. Direct anchor handle / entity ID resolution (relevance = 10_000 bps).
    for raw_ref in &req.refs {
        let trimmed = raw_ref.trim().trim_matches(|c| c == '[' || c == ']');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(hit) = resolve_direct_ref(
            conn,
            trimmed,
            &allowed_kinds,
            req.scope_id.as_deref(),
            &req.layers,
        )? && seen.insert((hit.entity_kind, hit.entity_id.clone()))
        {
            hits.push(hit);
            if hits.len() >= limit {
                return Ok(hits);
            }
        }
    }

    // 2. Hybrid CJK + Code FTS5 query across the single `search_fts` table.
    let Some(raw_query) = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    else {
        return Ok(hits);
    };

    let remaining = limit.saturating_sub(hits.len());
    if remaining == 0 {
        return Ok(hits);
    }

    if let Some(strict_q) = compile_fts_query(raw_query, FtsMatchMode::StrictAnd) {
        let found = run_fts_search(
            conn,
            &strict_q,
            &allowed_kinds,
            req.scope_id.as_deref(),
            &req.layers,
            remaining,
            &mut seen,
        )?;
        hits.extend(found);
    }

    // Optional relaxed OR fallback if strict AND returned 0 FTS hits.
    if hits.len() < limit && req.fallback_relaxed_or {
        let fts_so_far = hits.iter().filter(|h| !h.matched_by_ref).count();
        if fts_so_far == 0
            && let Some(relaxed_q) = compile_fts_query(raw_query, FtsMatchMode::RelaxedOr)
        {
            let more = run_fts_search(
                conn,
                &relaxed_q,
                &allowed_kinds,
                req.scope_id.as_deref(),
                &req.layers,
                limit - hits.len(),
                &mut seen,
            )?;
            hits.extend(more);
        }
    }

    Ok(hits)
}

struct MemoryRecallRow {
    id: String,
    layer: String,
    anchor: String,
    title: String,
    summary: String,
    detail: String,
    scope: Option<String>,
    created: i64,
}

fn direct_hit_matches_filters(hit: &RecallHit, scope_id: Option<&str>, layers: &[String]) -> bool {
    if let Some(req_scope) = scope_id
        && hit.scope_id != req_scope
    {
        return false;
    }
    layers.is_empty() || layers.iter().any(|l| l == &hit.layer)
}

fn resolve_direct_ref(
    conn: &Connection,
    reference: &str,
    allowed_kinds: &[RecallEntityKind],
    scope_id: Option<&str>,
    layers: &[String],
) -> StorageResult<Option<RecallHit>> {
    // Memory anchor handle (`mem:a2_...`, `mem:p2_...`, etc.) or memory ID (`mem_...`).
    if allowed_kinds.contains(&RecallEntityKind::Memory)
        && (reference.starts_with("mem:") || reference.starts_with("mem_"))
    {
        let row: Option<MemoryRecallRow> = if reference.starts_with("mem:") {
            conn.query_row(
                "SELECT id, layer, anchor_handle, title, summary_text, detail_text,
                        source_chat_id, created_at_ms
                 FROM memories WHERE anchor_handle = ?1 AND status = 'active'",
                params![reference],
                |r| {
                    Ok(MemoryRecallRow {
                        id: r.get(0)?,
                        layer: r.get(1)?,
                        anchor: r.get(2)?,
                        title: r.get(3)?,
                        summary: r.get(4)?,
                        detail: r.get(5)?,
                        scope: r.get(6)?,
                        created: r.get(7)?,
                    })
                },
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT id, layer, anchor_handle, title, summary_text, detail_text,
                        source_chat_id, created_at_ms
                 FROM memories WHERE id = ?1 AND status = 'active'",
                params![reference],
                |r| {
                    Ok(MemoryRecallRow {
                        id: r.get(0)?,
                        layer: r.get(1)?,
                        anchor: r.get(2)?,
                        title: r.get(3)?,
                        summary: r.get(4)?,
                        detail: r.get(5)?,
                        scope: r.get(6)?,
                        created: r.get(7)?,
                    })
                },
            )
            .optional()?
        };

        if let Some(m) = row {
            let content = if m.detail.is_empty() {
                m.summary
            } else {
                format!("{}\n{}", m.summary, m.detail)
            };
            let hit = RecallHit {
                entity_kind: RecallEntityKind::Memory,
                entity_id: m.id,
                scope_id: m.scope.unwrap_or_else(|| "global".to_string()),
                layer: m.layer,
                anchor_handle: Some(m.anchor),
                title: m.title,
                content,
                relevance_bps: 10_000,
                matched_by_ref: true,
                created_at_ms: i64_to_u64(m.created),
            };
            if direct_hit_matches_filters(&hit, scope_id, layers) {
                return Ok(Some(hit));
            }
            return Ok(None);
        }
    }

    // Chat node direct reference (`node_...`).
    if allowed_kinds.contains(&RecallEntityKind::ChatNode)
        && let Some((id, chat_id, role, preview, content, created)) = conn
            .query_row(
                "SELECT id, chat_id, role, preview_text, content_text, created_at_ms
                 FROM chat_nodes
                 WHERE id = ?1 AND visibility = 'visible' AND branch_role = 'active'",
                params![reference],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?
    {
        let hit = RecallHit {
            entity_kind: RecallEntityKind::ChatNode,
            entity_id: id,
            scope_id: chat_id,
            layer: role,
            anchor_handle: None,
            title: preview,
            content,
            relevance_bps: 10_000,
            matched_by_ref: true,
            created_at_ms: i64_to_u64(created),
        };
        if direct_hit_matches_filters(&hit, scope_id, layers) {
            return Ok(Some(hit));
        }
        return Ok(None);
    }

    // Project memory direct reference (`pmem_...`) — ONLY when explicitly permitted.
    if allowed_kinds.contains(&RecallEntityKind::ProjectMemory)
        && let Some((id, project_id, category, title, content, created)) = conn
            .query_row(
                "SELECT id, project_id, category, title, content, created_at_ms
                 FROM project_memories WHERE id = ?1 AND status = 'active'",
                params![reference],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?
    {
        let hit = RecallHit {
            entity_kind: RecallEntityKind::ProjectMemory,
            entity_id: id,
            scope_id: project_id,
            layer: category,
            anchor_handle: None,
            title,
            content,
            relevance_bps: 10_000,
            matched_by_ref: true,
            created_at_ms: i64_to_u64(created),
        };
        if direct_hit_matches_filters(&hit, scope_id, layers) {
            return Ok(Some(hit));
        }
        return Ok(None);
    }

    // Thinking thread entry direct reference (`tent_...`).
    if allowed_kinds.contains(&RecallEntityKind::ThinkingEntry)
        && let Some((id, tid, topic, delta, anchor, occurred)) = conn
            .query_row(
                "SELECT e.id, e.thread_id, t.topic, e.viewpoint_delta, e.anchor_ref, e.occurred_at_ms
                 FROM thinking_thread_entries e
                 JOIN thinking_threads t ON t.id = e.thread_id
                 WHERE e.id = ?1",
                params![reference],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?
    {
        let hit = RecallHit {
            entity_kind: RecallEntityKind::ThinkingEntry,
            entity_id: id,
            scope_id: tid,
            layer: "thinking".to_string(),
            anchor_handle: anchor,
            title: topic,
            content: delta,
            relevance_bps: 10_000,
            matched_by_ref: true,
            created_at_ms: i64_to_u64(occurred),
        };
        if direct_hit_matches_filters(&hit, scope_id, layers) {
            return Ok(Some(hit));
        }
        return Ok(None);
    }

    Ok(None)
}

fn run_fts_search(
    conn: &Connection,
    fts_query: &str,
    allowed_kinds: &[RecallEntityKind],
    scope_id: Option<&str>,
    layers: &[String],
    limit: usize,
    seen: &mut HashSet<(RecallEntityKind, String)>,
) -> StorageResult<Vec<RecallHit>> {
    if allowed_kinds.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    // Memory is the most common single-kind recall query. Joining its payload in the same
    // candidate scan avoids allocating an intermediate candidate vector and issuing a second
    // `IN (...)` query. Other entity kinds keep the grouped batch hydrator below.
    if allowed_kinds == [RecallEntityKind::Memory] {
        return run_memory_fts_search_joined(conn, fts_query, scope_id, layers, limit, seen);
    }

    run_fts_search_batch(
        conn,
        fts_query,
        allowed_kinds,
        scope_id,
        layers,
        limit,
        seen,
    )
}

fn run_fts_search_batch(
    conn: &Connection,
    fts_query: &str,
    allowed_kinds: &[RecallEntityKind],
    scope_id: Option<&str>,
    layers: &[String],
    limit: usize,
    seen: &mut HashSet<(RecallEntityKind, String)>,
) -> StorageResult<Vec<RecallHit>> {
    if allowed_kinds.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    // Push `entity_kind`, `scope_id`, and `layer` filters into SQL BEFORE `ORDER BY ... LIMIT`
    // so high-volume kinds (e.g. `chat_node`) can never crowd out scoped or layer-filtered hits.
    let (filter, mut bound) = build_fts_search_filter(fts_query, allowed_kinds, scope_id, layers);
    let fetch_cap = fts_fetch_cap(limit, seen.len());
    bound.push(rusqlite::types::Value::Integer(fetch_cap));
    let mut sql = String::from(
        "SELECT search_fts.entity_kind, search_fts.entity_id,
                bm25(search_fts, 0.0, 0.0, 0.0, 0.0, 3.0, 1.0) AS rank_score
         FROM search_fts WHERE ",
    );
    sql.push_str(&filter);
    sql.push_str(" ORDER BY rank_score ASC LIMIT ?");
    sql.push_str(&bound.len().to_string());

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bound))?;
    let mut candidates = Vec::with_capacity(limit);

    while let Some(row) = rows.next()? {
        if candidates.len() >= limit {
            break;
        }
        let kind_str: String = row.get(0)?;
        let Some(kind) = RecallEntityKind::parse(&kind_str) else {
            continue;
        };
        let entity_id: String = row.get(1)?;
        let bm25_raw: f64 = row.get(2)?;

        if !seen.insert((kind, entity_id.clone())) {
            continue;
        }

        let relevance_bps = bm25_to_relevance_bps(bm25_raw);
        candidates.push((kind, entity_id, relevance_bps));
    }

    let hydrated = hydrate_recall_hits_batch(conn, &candidates)?;
    Ok(hydrated)
}

fn run_memory_fts_search_joined(
    conn: &Connection,
    fts_query: &str,
    scope_id: Option<&str>,
    layers: &[String],
    limit: usize,
    seen: &mut HashSet<(RecallEntityKind, String)>,
) -> StorageResult<Vec<RecallHit>> {
    let (filter, mut bound) =
        build_fts_search_filter(fts_query, &[RecallEntityKind::Memory], scope_id, layers);
    bound.push(rusqlite::types::Value::Integer(fts_fetch_cap(
        limit,
        seen.len(),
    )));

    let mut sql = String::from(
        "WITH candidates AS (
             SELECT search_fts.entity_id,
                    bm25(search_fts, 0.0, 0.0, 0.0, 0.0, 3.0, 1.0) AS rank_score
             FROM search_fts WHERE ",
    );
    sql.push_str(&filter);
    sql.push_str(" ORDER BY rank_score ASC LIMIT ?");
    sql.push_str(&bound.len().to_string());
    sql.push_str(
        ")
         SELECT candidates.entity_id, candidates.rank_score,
                m.id, m.layer, m.anchor_handle, m.title, m.summary_text, m.detail_text,
                m.source_chat_id, m.created_at_ms
         FROM candidates
         LEFT JOIN memories m ON m.id = candidates.entity_id AND m.status = 'active'
         ORDER BY candidates.rank_score ASC",
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bound))?;
    let mut candidate_count = 0;
    let mut hits = Vec::with_capacity(limit);

    while let Some(row) = rows.next()? {
        // Preserve the batch hydrator's candidate cap. Inactive or missing memories still
        // consume a candidate slot and remain in `seen`, matching the previous behavior.
        if candidate_count >= limit {
            break;
        }

        let id: String = row.get(0)?;
        if !seen.insert((RecallEntityKind::Memory, id.clone())) {
            continue;
        }
        candidate_count += 1;

        let Some(active_id) = row.get::<_, Option<String>>(2)? else {
            continue;
        };
        let layer: String = row.get(3)?;
        let anchor: String = row.get(4)?;
        let title: String = row.get(5)?;
        let summary: String = row.get(6)?;
        let detail: String = row.get(7)?;
        let scope: Option<String> = row.get(8)?;
        let created: i64 = row.get(9)?;
        let bm25_raw: f64 = row.get(1)?;
        hits.push(RecallHit {
            entity_kind: RecallEntityKind::Memory,
            entity_id: active_id,
            scope_id: scope.unwrap_or_else(|| "global".to_string()),
            layer,
            anchor_handle: Some(anchor),
            title,
            content: if detail.is_empty() {
                summary
            } else {
                format!("{summary}\n{detail}")
            },
            relevance_bps: bm25_to_relevance_bps(bm25_raw),
            matched_by_ref: false,
            created_at_ms: i64_to_u64(created),
        });
    }

    Ok(hits)
}

fn build_fts_search_filter(
    fts_query: &str,
    allowed_kinds: &[RecallEntityKind],
    scope_id: Option<&str>,
    layers: &[String],
) -> (String, Vec<Value>) {
    let mut filter = String::from("search_fts MATCH ?1 AND search_fts.entity_kind IN (");
    let mut bound = vec![Value::Text(fts_query.to_string())];
    for (idx, kind) in allowed_kinds.iter().enumerate() {
        if idx > 0 {
            filter.push_str(", ");
        }
        bound.push(Value::Text(kind.as_str().to_string()));
        filter.push('?');
        filter.push_str(&bound.len().to_string());
    }
    filter.push(')');

    if let Some(req_scope) = scope_id {
        bound.push(Value::Text(req_scope.to_string()));
        filter.push_str(" AND search_fts.scope_id = ?");
        filter.push_str(&bound.len().to_string());
    }

    if !layers.is_empty() {
        filter.push_str(" AND search_fts.layer IN (");
        for (idx, layer) in layers.iter().enumerate() {
            if idx > 0 {
                filter.push_str(", ");
            }
            bound.push(Value::Text(layer.clone()));
            filter.push('?');
            filter.push_str(&bound.len().to_string());
        }
        filter.push(')');
    }

    (filter, bound)
}

fn fts_fetch_cap(limit: usize, seen_count: usize) -> i64 {
    i64::try_from(limit.saturating_add(seen_count).clamp(16, 400)).unwrap_or(400)
}

/// Hydrates FTS candidates in one query per entity kind instead of one query
/// per candidate. The candidate order remains the FTS/BM25 order and the
/// caller still applies the same visibility/status filters in SQL.
fn hydrate_recall_hits_batch(
    conn: &Connection,
    candidates: &[(RecallEntityKind, String, u16)],
) -> StorageResult<Vec<RecallHit>> {
    let mut out = Vec::with_capacity(candidates.len());
    for kind in [
        RecallEntityKind::Memory,
        RecallEntityKind::ChatNode,
        RecallEntityKind::ProjectMemory,
        RecallEntityKind::ThinkingEntry,
    ] {
        let mut ids = Vec::new();
        let mut candidate_by_id = HashMap::new();
        for (candidate_idx, (candidate_kind, id, relevance)) in candidates.iter().enumerate() {
            if *candidate_kind == kind {
                ids.push(id.as_str());
                candidate_by_id.insert(id.as_str(), (candidate_idx, *relevance));
            }
        }
        if ids.is_empty() {
            continue;
        }

        let mut sql = String::new();
        let mut values = Vec::with_capacity(ids.len());
        match kind {
            RecallEntityKind::Memory => sql.push_str(
                "SELECT id, layer, anchor_handle, title, summary_text, detail_text,
                        source_chat_id, created_at_ms
                 FROM memories WHERE status = 'active' AND id IN (",
            ),
            RecallEntityKind::ChatNode => sql.push_str(
                "SELECT id, chat_id, role, preview_text, content_text, created_at_ms
                 FROM chat_nodes
                 WHERE visibility = 'visible' AND branch_role = 'active' AND id IN (",
            ),
            RecallEntityKind::ProjectMemory => sql.push_str(
                "SELECT id, project_id, category, title, content, created_at_ms
                 FROM project_memories WHERE status = 'active' AND id IN (",
            ),
            RecallEntityKind::ThinkingEntry => sql.push_str(
                "SELECT e.id, e.thread_id, t.topic, e.viewpoint_delta, e.anchor_ref,
                        e.occurred_at_ms
                 FROM thinking_thread_entries e
                 JOIN thinking_threads t ON t.id = e.thread_id
                 WHERE e.id IN (",
            ),
        }
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            sql.push('?');
            values.push(Value::Text((*id).to_string()));
        }
        sql.push(')');

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            let id: String = row.get(0)?;
            let (candidate_idx, relevance_bps) = candidate_by_id
                .get(id.as_str())
                .copied()
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let hit = match kind {
                RecallEntityKind::Memory => {
                    let layer: String = row.get(1)?;
                    let anchor: String = row.get(2)?;
                    let title: String = row.get(3)?;
                    let summary: String = row.get(4)?;
                    let detail: String = row.get(5)?;
                    let scope: Option<String> = row.get(6)?;
                    let created: i64 = row.get(7)?;
                    RecallHit {
                        entity_kind: kind,
                        entity_id: id,
                        scope_id: scope.unwrap_or_else(|| "global".to_string()),
                        layer,
                        anchor_handle: Some(anchor),
                        title,
                        content: if detail.is_empty() {
                            summary
                        } else {
                            format!("{}\n{}", summary, detail)
                        },
                        relevance_bps,
                        matched_by_ref: false,
                        created_at_ms: i64_to_u64(created),
                    }
                }
                RecallEntityKind::ChatNode => RecallHit {
                    entity_kind: kind,
                    entity_id: id,
                    scope_id: row.get(1)?,
                    layer: row.get(2)?,
                    anchor_handle: None,
                    title: row.get(3)?,
                    content: row.get(4)?,
                    relevance_bps,
                    matched_by_ref: false,
                    created_at_ms: i64_to_u64(row.get(5)?),
                },
                RecallEntityKind::ProjectMemory => RecallHit {
                    entity_kind: kind,
                    entity_id: id,
                    scope_id: row.get(1)?,
                    layer: row.get(2)?,
                    anchor_handle: None,
                    title: row.get(3)?,
                    content: row.get(4)?,
                    relevance_bps,
                    matched_by_ref: false,
                    created_at_ms: i64_to_u64(row.get(5)?),
                },
                RecallEntityKind::ThinkingEntry => RecallHit {
                    entity_kind: kind,
                    entity_id: id,
                    scope_id: row.get(1)?,
                    layer: "thinking".to_string(),
                    anchor_handle: row.get(4)?,
                    title: row.get(2)?,
                    content: row.get(3)?,
                    relevance_bps,
                    matched_by_ref: false,
                    created_at_ms: i64_to_u64(row.get(5)?),
                },
            };
            Ok((candidate_idx, hit))
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    out.sort_unstable_by_key(|(candidate_idx, _)| *candidate_idx);
    Ok(out.into_iter().map(|(_, hit)| hit).collect())
}

fn combine_memory_fts_body(summary: &str, detail: &str, tags: &[String]) -> String {
    let mut out = String::with_capacity(summary.len() + detail.len() + 32);
    out.push_str(summary);
    if !detail.is_empty() {
        out.push('\n');
        out.push_str(detail);
    }
    for tag in tags {
        if !tag.is_empty() {
            out.push(' ');
            out.push_str(tag);
        }
    }
    out
}

fn make_slug(topic: &str, fallback_id: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in topic.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        fallback_id.to_string()
    } else {
        format!("{trimmed}-{}", &fallback_id[4..10.min(fallback_id.len())])
    }
}

fn row_to_memory_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<MemoryEntry>> {
    let id: String = row.get(0)?;
    let chain_id: String = row.get(1)?;
    let previous_version_id: Option<String> = row.get(2)?;
    let track_str: String = row.get(3)?;
    let layer_str: String = row.get(4)?;
    let status_str: String = row.get(5)?;
    let version = i64_to_u64(row.get(6)?);
    let user_locked = row.get::<_, i64>(7)? != 0;
    let anchor_handle: String = row.get(8)?;
    let title: String = row.get(9)?;
    let summary_text: String = row.get(10)?;
    let detail_text: String = row.get(11)?;
    let tags_json: String = row.get(12)?;
    let source_chat_id: Option<String> = row.get(13)?;
    let source_node_range: Option<String> = row.get(14)?;
    let confidence_bps = u16::try_from(row.get::<_, i64>(15)?).unwrap_or(10_000);
    let salience_bps = u16::try_from(row.get::<_, i64>(16)?).unwrap_or(10_000);
    let created_at_ms = i64_to_u64(row.get(17)?);
    let updated_at_ms = i64_to_u64(row.get(18)?);
    let last_confirmed_at_ms = i64_to_u64(row.get(19)?);

    let layer = MemoryLayer::parse(&layer_str).unwrap_or(MemoryLayer::LP1);
    let track = MemoryTrack::parse(&track_str).unwrap_or_else(|| layer.track());
    let status = MemoryStatus::parse(&status_str).unwrap_or(MemoryStatus::Active);

    Ok(serde_json::from_str(&tags_json)
        .map(|tags| MemoryEntry {
            id,
            chain_id,
            previous_version_id,
            track,
            layer,
            status,
            version,
            user_locked,
            anchor_handle,
            title,
            summary_text,
            detail_text,
            tags,
            source_chat_id,
            source_node_range,
            confidence_bps,
            salience_bps,
            created_at_ms,
            updated_at_ms,
            last_confirmed_at_ms,
        })
        .map_err(StorageError::from))
}

fn row_to_mesh_edge(row: &Row<'_>) -> rusqlite::Result<MemoryMeshEdge> {
    Ok(MemoryMeshEdge {
        id: row.get(0)?,
        from_kind: row.get(1)?,
        from_id: row.get(2)?,
        to_kind: row.get(3)?,
        to_id: row.get(4)?,
        relation_type: row.get(5)?,
        rationale: row.get(6)?,
        weight_bps: u16::try_from(row.get::<_, i64>(7)?).unwrap_or(5_000),
        created_by: row.get(8)?,
        created_at_ms: i64_to_u64(row.get(9)?),
    })
}

fn row_to_thinking_thread(row: &Row<'_>) -> rusqlite::Result<ThinkingThread> {
    let status_str: String = row.get(4)?;
    Ok(ThinkingThread {
        id: row.get(0)?,
        topic: row.get(1)?,
        slug: row.get(2)?,
        summary_line: row.get(3)?,
        status: ThinkingThreadStatus::parse(&status_str),
        merged_into_thread_id: row.get(5)?,
        version: i64_to_u64(row.get(6)?),
        user_locked: row.get::<_, i64>(7)? != 0,
        created_at_ms: i64_to_u64(row.get(8)?),
        updated_at_ms: i64_to_u64(row.get(9)?),
    })
}

fn row_to_thinking_entry(row: &Row<'_>) -> rusqlite::Result<ThinkingThreadEntry> {
    Ok(ThinkingThreadEntry {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        seq: i64_to_u64(row.get(2)?),
        occurred_at_ms: i64_to_u64(row.get(3)?),
        viewpoint_delta: row.get(4)?,
        source_chat_id: row.get(5)?,
        source_node_id: row.get(6)?,
        anchor_ref: row.get(7)?,
        created_at_ms: i64_to_u64(row.get(8)?),
    })
}

fn row_to_dream_config(row: &Row<'_>) -> rusqlite::Result<DreamConfig> {
    Ok(DreamConfig {
        enabled: row.get::<_, i64>(0)? != 0,
        idle_auto_enabled: row.get::<_, i64>(1)? != 0,
        idle_minutes: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(10),
        min_pending_turns: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(4),
        nightly_window_enabled: row.get::<_, i64>(4)? != 0,
        nightly_start_hour: u8::try_from(row.get::<_, i64>(5)?).unwrap_or(2),
        nightly_end_hour: u8::try_from(row.get::<_, i64>(6)?).unwrap_or(5),
        daily_token_budget: i64_to_u64(row.get(7)?),
        image_captioning_enabled: row.get::<_, i64>(8)? != 0,
        updated_at_ms: i64_to_u64(row.get(9)?),
    })
}

fn row_to_dream_run_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<DreamRun>> {
    let id: String = row.get(0)?;
    let trigger_str: String = row.get(1)?;
    let status_str: String = row.get(2)?;
    let started_at_ms = i64_to_u64(row.get(3)?);
    let finished_at_ms: Option<i64> = row.get(4)?;
    let nodes_digested = i64_to_u64(row.get(5)?);
    let memories_created = i64_to_u64(row.get(6)?);
    let memories_updated = i64_to_u64(row.get(7)?);
    let edges_created = i64_to_u64(row.get(8)?);
    let threads_updated = i64_to_u64(row.get(9)?);
    let titles_updated = i64_to_u64(row.get(10)?);
    let images_captioned = i64_to_u64(row.get(11)?);
    let tokens_used = i64_to_u64(row.get(12)?);
    let changes_json: String = row.get(13)?;
    let error_message: Option<String> = row.get(14)?;

    Ok(serde_json::from_str(&changes_json)
        .map(|changes| DreamRun {
            id,
            trigger_kind: DreamTriggerKind::parse(&trigger_str),
            status: DreamRunStatus::parse(&status_str),
            started_at_ms,
            finished_at_ms: finished_at_ms.map(i64_to_u64),
            nodes_digested,
            memories_created,
            memories_updated,
            edges_created,
            threads_updated,
            titles_updated,
            images_captioned,
            tokens_used,
            changes,
            error_message,
        })
        .map_err(StorageError::from))
}

#[cfg(test)]
mod recall_tests {
    use super::*;
    use crate::Storage;

    #[tokio::test]
    async fn joined_memory_search_matches_batch_order_filters_and_seen_semantics() {
        let temp = tempfile::tempdir().expect("create temporary storage directory");
        let storage = Storage::open_in_dir(temp.path()).expect("open temporary storage");
        let mut ids = Vec::new();
        for index in 0..40 {
            let memory = storage
                .memory()
                .create_memory(
                    WriteActor::User,
                    CreateMemory {
                        layer: if index % 2 == 0 {
                            MemoryLayer::LP1
                        } else {
                            MemoryLayer::LP2
                        },
                        title: format!("Recall benchmark {index}"),
                        summary_text: format!("recallmarker shared record {index}"),
                        detail_text: format!("detail payload {index}"),
                        tags: Vec::new(),
                        user_locked: false,
                        source_chat_id: Some(if index % 2 == 0 {
                            "scope-a".to_string()
                        } else {
                            "scope-b".to_string()
                        }),
                        source_node_range: None,
                        confidence_bps: 10_000,
                        salience_bps: 10_000,
                    },
                )
                .await
                .expect("create benchmark memory");
            ids.push(memory.id);
        }

        // Simulate stale FTS metadata. Normal soft deletion removes its FTS row, but the search
        // path still has to preserve the old candidate cap if metadata is temporarily stale.
        let stale_ids = ids.iter().step_by(4).cloned().collect::<Vec<_>>();
        storage
            .db()
            .write_tx(move |tx| {
                for id in stale_ids {
                    tx.execute(
                        "UPDATE memories SET status = 'deleted' WHERE id = ?1",
                        params![id],
                    )?;
                }
                Ok(())
            })
            .await
            .expect("mark stale FTS records inactive");

        let query = compile_fts_query("recallmarker", FtsMatchMode::StrictAnd)
            .expect("compile benchmark query");
        let scope = Some("scope-a".to_string());
        let layers = vec![MemoryLayer::LP1.as_str().to_string()];
        let preseen_id = ids[10].clone();
        let (batch_hits, joined_hits, batch_seen, joined_seen) = storage
            .db()
            .read(ReadPriority::Interactive, move |conn| {
                let allowed_kinds = [RecallEntityKind::Memory];
                let mut batch_seen =
                    HashSet::from([(RecallEntityKind::Memory, preseen_id.clone())]);
                let batch_hits = run_fts_search_batch(
                    conn,
                    &query,
                    &allowed_kinds,
                    scope.as_deref(),
                    &layers,
                    12,
                    &mut batch_seen,
                )?;
                let mut joined_seen = HashSet::from([(RecallEntityKind::Memory, preseen_id)]);
                let joined_hits = run_memory_fts_search_joined(
                    conn,
                    &query,
                    scope.as_deref(),
                    &layers,
                    12,
                    &mut joined_seen,
                )?;
                Ok((batch_hits, joined_hits, batch_seen, joined_seen))
            })
            .await
            .expect("compare memory recall paths");

        assert_eq!(joined_hits, batch_hits);
        assert_eq!(joined_seen, batch_seen);
        assert!(batch_seen.len() > 1, "FTS candidates should update `seen`");
        assert!(
            batch_hits.len() < 12,
            "inactive candidates inside the limit should not be backfilled"
        );
        storage.shutdown().await.expect("shutdown test storage");
    }
}
