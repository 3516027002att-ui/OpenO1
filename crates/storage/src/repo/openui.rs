//! Repository for dual-track `openui_documents` storage (`v14`).
//!
//! Temporary chats route seamlessly through [`ChatsRepo::chat_db`] so their
//! OpenUI documents reside strictly inside the session's private in-memory
//! SQLite connection and never touch disk or shared `artifact_refs`.

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::db::DbEngine;
use crate::error::{StorageError, StorageResult};
use crate::repo::chats::ChatsRepo;
use crate::time::{i64_to_u64, new_id, now_epoch_ms, u64_to_i64};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenUiOwnerKind {
    ChatNode,
    ChatCanvas,
    Work,
}

impl OpenUiOwnerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatNode => "chat_node",
            Self::ChatCanvas => "chat_canvas",
            Self::Work => "work",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "chat_canvas" => Self::ChatCanvas,
            "work" => Self::Work,
            _ => Self::ChatNode,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenUiSurface {
    Inline,
    Canvas,
}

impl OpenUiSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Canvas => "canvas",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "canvas" => Self::Canvas,
            _ => Self::Inline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenUiDocument {
    pub doc_id: String,
    pub owner_kind: OpenUiOwnerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    pub title: String,
    pub surface: OpenUiSurface,
    pub library_id: String,
    pub library_version: String,
    pub source_text: String,
    pub state_json: String,
    pub saved_queries_json: String,
    pub revision: u64,
    #[serde(default)]
    pub source_revision: u64,
    #[serde(default)]
    pub state_revision: u64,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct UpsertOpenUiDocument {
    pub doc_id: Option<String>,
    pub owner_kind: OpenUiOwnerKind,
    pub chat_id: Option<String>,
    pub branch_id: Option<String>,
    pub node_id: Option<String>,
    pub work_id: Option<String>,
    pub title: String,
    pub surface: OpenUiSurface,
    pub library_id: String,
    pub library_version: String,
    pub source_text: String,
    pub state_json: Option<String>,
    pub saved_queries_json: Option<String>,
}

#[derive(Clone)]
pub struct OpenUiRepo {
    db: DbEngine,
    chats: ChatsRepo,
}

impl OpenUiRepo {
    pub fn new(db: DbEngine, chats: ChatsRepo) -> Self {
        Self { db, chats }
    }

    fn resolve_target_chat<'a>(
        &self,
        doc_id: &str,
        chat_id_hint: Option<&'a str>,
    ) -> Option<String> {
        if let Some(cid) = chat_id_hint {
            if self.chats.is_temporary_id(cid) {
                return Some(cid.to_owned());
            }
            return None;
        }
        self.chats.lookup_openui_temp_chat(doc_id)
    }

    /// Inserts a new OpenUI document or replaces an existing one (incrementing `revision`).
    /// Temporary chats are written strictly into their isolated in-memory SQLite DB.
    pub async fn upsert_document(
        &self,
        input: UpsertOpenUiDocument,
    ) -> StorageResult<OpenUiDocument> {
        let doc_id = input
            .doc_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("ouid"));
        let now = u64_to_i64(now_epoch_ms());
        let is_temp = input
            .chat_id
            .as_deref()
            .is_some_and(|cid| self.chats.is_temporary_id(cid));
        let target_chat_id = input.chat_id.clone();

        let doc_id_clone = doc_id.clone();
        let owner_kind_str = input.owner_kind.as_str().to_owned();
        let surface_str = input.surface.as_str().to_owned();
        let state_json = input.state_json.unwrap_or_else(|| "{}".into());
        let saved_queries_json = input.saved_queries_json.unwrap_or_else(|| "{}".into());
        let source_text = input.source_text;
        let title = input.title;
        let library_id = input.library_id;
        let library_version = input.library_version;
        let branch_id = input.branch_id;
        let node_id = input.node_id;
        let work_id = input.work_id;
        let chat_id_col = input.chat_id;

        let write_op = move |tx: &rusqlite::Transaction<'_>| -> StorageResult<OpenUiDocument> {
            // Prevent cross-owner doc_id overwrite (`chat_id`/`work_id`/`owner_kind` mismatch).
            if let Some((ex_kind, ex_chat, ex_work)) = tx
                .query_row(
                    "SELECT owner_kind, chat_id, work_id FROM openui_documents WHERE doc_id = ?1",
                    params![doc_id_clone],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?
                && (ex_kind != owner_kind_str || ex_chat != chat_id_col || ex_work != work_id)
            {
                return Err(StorageError::Conflict {
                    entity: "openui_document",
                    id: doc_id_clone,
                    reason: "doc_id already belongs to a different owner".into(),
                });
            }

            tx.execute(
                "INSERT INTO openui_documents (
                    doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                    title, surface, library_id, library_version,
                    source_text, state_json, saved_queries_json,
                    revision, source_revision, state_revision, archived, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 1, 1, 1, 0, ?14, ?14)
                 ON CONFLICT(doc_id) DO UPDATE SET
                    title = excluded.title,
                    surface = excluded.surface,
                    library_id = excluded.library_id,
                    library_version = excluded.library_version,
                    source_text = excluded.source_text,
                    state_json = excluded.state_json,
                    saved_queries_json = excluded.saved_queries_json,
                    revision = openui_documents.revision + 1,
                    source_revision = openui_documents.source_revision + 1,
                    state_revision = openui_documents.state_revision + 1,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    doc_id_clone,
                    owner_kind_str,
                    chat_id_col,
                    branch_id,
                    node_id,
                    work_id,
                    title,
                    surface_str,
                    library_id,
                    library_version,
                    source_text,
                    state_json,
                    saved_queries_json,
                    now,
                ],
            )?;

            let doc = tx.query_row(
                "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                        title, surface, library_id, library_version,
                        source_text, state_json, saved_queries_json,
                        revision, archived, created_at_ms, updated_at_ms,
                        source_revision, state_revision
                 FROM openui_documents WHERE doc_id = ?1",
                params![doc_id_clone],
                row_to_doc,
            )?;

            // Persistent Canvas/Chat/Work documents retain `art_*` GC refs atomically.
            if !is_temp {
                sync_artifact_refs(
                    tx,
                    &doc.doc_id,
                    &doc.source_text,
                    &doc.state_json,
                    &doc.saved_queries_json,
                    now,
                )?;
            }
            Ok(doc)
        };

        let doc = if let Some(cid) = target_chat_id.as_deref()
            && is_temp
        {
            let doc = self.chats.chat_db(cid).write_tx(write_op).await?;
            self.chats.register_openui_doc(doc.doc_id.clone(), cid.to_owned());
            doc
        } else {
            self.db.write_tx(write_op).await?
        };

        Ok(doc)
    }

    pub async fn get_document(
        &self,
        doc_id: &str,
        chat_id_hint: Option<&str>,
    ) -> StorageResult<Option<OpenUiDocument>> {
        let doc_id_owned = doc_id.to_owned();
        let read_op = move |conn: &rusqlite::Connection| -> StorageResult<Option<OpenUiDocument>> {
            conn.query_row(
                "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                        title, surface, library_id, library_version,
                        source_text, state_json, saved_queries_json,
                        revision, archived, created_at_ms, updated_at_ms,
                        source_revision, state_revision
                 FROM openui_documents WHERE doc_id = ?1",
                params![doc_id_owned],
                row_to_doc,
            )
            .optional()
            .map_err(Into::into)
        };

        if let Some(temp_chat_id) = self.resolve_target_chat(doc_id, chat_id_hint) {
            return self.chats.chat_db(&temp_chat_id).read_interactive(read_op).await;
        }
        self.db.read_interactive(read_op).await
    }

    pub async fn list_for_chat(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> StorageResult<Vec<OpenUiDocument>> {
        let chat_id_owned = chat_id.to_owned();
        let branch_owned = branch_id.map(str::to_owned);
        self.chats
            .chat_db(chat_id)
            .read_interactive(move |conn| {
                let sql = if branch_owned.is_some() {
                    "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                            title, surface, library_id, library_version,
                            source_text, state_json, saved_queries_json,
                            revision, archived, created_at_ms, updated_at_ms
                     FROM openui_documents
                     WHERE chat_id = ?1 AND (branch_id IS NULL OR branch_id = ?2) AND archived = 0
                     ORDER BY updated_at_ms DESC"
                } else {
                    "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                            title, surface, library_id, library_version,
                            source_text, state_json, saved_queries_json,
                            revision, archived, created_at_ms, updated_at_ms
                     FROM openui_documents
                     WHERE chat_id = ?1 AND archived = 0
                     ORDER BY updated_at_ms DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                let rows = if let Some(br) = branch_owned {
                    stmt.query_map(params![chat_id_owned, br], row_to_doc)?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                } else {
                    stmt.query_map(params![chat_id_owned], row_to_doc)?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                Ok(rows)
            })
            .await
    }

    pub async fn list_for_work(&self, work_id: &str) -> StorageResult<Vec<OpenUiDocument>> {
        let work_id_owned = work_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                            title, surface, library_id, library_version,
                            source_text, state_json, saved_queries_json,
                            revision, archived, created_at_ms, updated_at_ms
                     FROM openui_documents
                     WHERE work_id = ?1 AND archived = 0
                     ORDER BY updated_at_ms DESC",
                )?;
                let rows = stmt
                    .query_map(params![work_id_owned], row_to_doc)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// CAS update of `state_json` guarded by `expected_state_revision`.
    /// Increments `state_revision` and `revision` without bumping `source_revision`.
    pub async fn patch_state_cas(
        &self,
        doc_id: &str,
        chat_id_hint: Option<&str>,
        expected_state_revision: u64,
        state_json: String,
    ) -> StorageResult<OpenUiDocument> {
        let doc_id_owned = doc_id.to_owned();
        let now = u64_to_i64(now_epoch_ms());
        let expected_i64 = u64_to_i64(expected_state_revision);
        let temp_chat = self.resolve_target_chat(doc_id, chat_id_hint);
        let is_temp = temp_chat.is_some();
        let op = move |tx: &rusqlite::Transaction<'_>| -> StorageResult<OpenUiDocument> {
            let changed = tx.execute(
                "UPDATE openui_documents
                 SET state_json = ?1, state_revision = state_revision + 1, revision = revision + 1, updated_at_ms = ?2
                 WHERE doc_id = ?3 AND state_revision = ?4",
                params![state_json, now, doc_id_owned, expected_i64],
            )?;
            if changed == 0 {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT state_revision FROM openui_documents WHERE doc_id = ?1",
                        params![doc_id_owned],
                        |r| r.get(0),
                    )
                    .optional()?;
                return match exists {
                    None => Err(StorageError::NotFound {
                        entity: "openui_document",
                        id: doc_id_owned,
                    }),
                    Some(actual) => Err(StorageError::Conflict {
                        entity: "openui_document",
                        id: doc_id_owned,
                        reason: format!(
                            "state_revision mismatch: expected {expected_state_revision}, actual {actual}"
                        ),
                    }),
                };
            }
            let doc = tx.query_row(
                "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                        title, surface, library_id, library_version,
                        source_text, state_json, saved_queries_json,
                        revision, archived, created_at_ms, updated_at_ms,
                        source_revision, state_revision
                 FROM openui_documents WHERE doc_id = ?1",
                params![doc_id_owned],
                row_to_doc,
            )?;
            if !is_temp {
                let has_refs = doc.state_json.contains("art_")
                    || tx
                        .query_row(
                            "SELECT 1 FROM artifact_refs WHERE owner_kind = 'openui_document' AND owner_id = ?1 LIMIT 1",
                            params![doc.doc_id],
                            |_| Ok(true),
                        )
                        .optional()?
                        .unwrap_or(false);
                if has_refs {
                    sync_artifact_refs(
                        tx,
                        &doc.doc_id,
                        &doc.source_text,
                        &doc.state_json,
                        &doc.saved_queries_json,
                        now,
                    )?;
                }
            }
            Ok(doc)
        };

        if let Some(temp_chat_id) = temp_chat {
            return self.chats.chat_db(&temp_chat_id).write_tx(op).await;
        }
        self.db.write_tx(op).await
    }

    /// CAS update of `source_text` (and optional title) guarded by `expected_source_revision`.
    /// Increments `source_revision` and `revision` without colliding with `$state` updates.
    pub async fn patch_source_cas(
        &self,
        doc_id: &str,
        chat_id_hint: Option<&str>,
        expected_source_revision: u64,
        new_source_text: String,
        new_title: Option<String>,
    ) -> StorageResult<OpenUiDocument> {
        let doc_id_owned = doc_id.to_owned();
        let now = u64_to_i64(now_epoch_ms());
        let expected_i64 = u64_to_i64(expected_source_revision);
        let temp_chat = self.resolve_target_chat(doc_id, chat_id_hint);
        let is_temp = temp_chat.is_some();

        let op = move |tx: &rusqlite::Transaction<'_>| -> StorageResult<OpenUiDocument> {
            let changed = if let Some(title) = new_title {
                tx.execute(
                    "UPDATE openui_documents
                     SET source_text = ?1, title = ?2, source_revision = source_revision + 1, revision = revision + 1, updated_at_ms = ?3
                     WHERE doc_id = ?4 AND source_revision = ?5",
                    params![new_source_text, title, now, doc_id_owned, expected_i64],
                )?
            } else {
                tx.execute(
                    "UPDATE openui_documents
                     SET source_text = ?1, source_revision = source_revision + 1, revision = revision + 1, updated_at_ms = ?2
                     WHERE doc_id = ?3 AND source_revision = ?4",
                    params![new_source_text, now, doc_id_owned, expected_i64],
                )?
            };
            if changed == 0 {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT source_revision FROM openui_documents WHERE doc_id = ?1",
                        params![doc_id_owned],
                        |r| r.get(0),
                    )
                    .optional()?;
                return match exists {
                    None => Err(StorageError::NotFound {
                        entity: "openui_document",
                        id: doc_id_owned,
                    }),
                    Some(actual) => Err(StorageError::Conflict {
                        entity: "openui_document",
                        id: doc_id_owned,
                        reason: format!(
                            "source_revision mismatch: expected {expected_source_revision}, actual {actual}"
                        ),
                    }),
                };
            }
            let doc = tx.query_row(
                "SELECT doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                        title, surface, library_id, library_version,
                        source_text, state_json, saved_queries_json,
                        revision, archived, created_at_ms, updated_at_ms,
                        source_revision, state_revision
                 FROM openui_documents WHERE doc_id = ?1",
                params![doc_id_owned],
                row_to_doc,
            )?;
            if !is_temp {
                sync_artifact_refs(
                    tx,
                    &doc.doc_id,
                    &doc.source_text,
                    &doc.state_json,
                    &doc.saved_queries_json,
                    now,
                )?;
            }
            Ok(doc)
        };

        if let Some(temp_chat_id) = temp_chat {
            return self.chats.chat_db(&temp_chat_id).write_tx(op).await;
        }
        self.db.write_tx(op).await
    }

    /// Verifies that `(chat_id, branch_id, node_id)` still lies on the active visible
    /// ancestor lineage so stale/reverted UI nodes cannot trigger `@ToAssistant` turns.
    pub async fn verify_node_in_visible_lineage(
        &self,
        chat_id: &str,
        branch_id: &str,
        node_id: &str,
    ) -> StorageResult<bool> {
        let chat_id_owned = chat_id.to_owned();
        let branch_owned = branch_id.to_owned();
        let node_owned = node_id.to_owned();
        self.chats
            .chat_db(chat_id)
            .read_interactive(move |conn| {
                let found: bool = conn
                    .query_row(
                        "WITH RECURSIVE lineage(id, parent_id, depth) AS (
                            SELECT n.id, n.parent_id, n.depth FROM chats c
                            JOIN chat_nodes n ON n.id = c.active_leaf_node_id AND n.chat_id = c.id
                            WHERE c.id = ?1 AND c.active_branch_id = ?2 AND n.visibility = 'visible'
                            UNION ALL
                            SELECT p.id, p.parent_id, p.depth FROM chat_nodes p
                            JOIN lineage child ON p.id = child.parent_id AND p.depth + 1 = child.depth
                            WHERE p.chat_id = ?1 AND p.visibility = 'visible'
                        )
                        SELECT 1 FROM lineage WHERE id = ?3 LIMIT 1",
                        params![chat_id_owned, branch_owned, node_owned],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                Ok(found)
            })
            .await
    }
}

fn row_to_doc(row: &Row<'_>) -> rusqlite::Result<OpenUiDocument> {
    let owner_kind: String = row.get(1)?;
    let surface: String = row.get(7)?;
    let revision: i64 = row.get(13)?;
    let archived: i64 = row.get(14)?;
    let created: i64 = row.get(15)?;
    let updated: i64 = row.get(16)?;
    let source_revision: i64 = row.get(17)?;
    let state_revision: i64 = row.get(18)?;
    Ok(OpenUiDocument {
        doc_id: row.get(0)?,
        owner_kind: OpenUiOwnerKind::parse(&owner_kind),
        chat_id: row.get(2)?,
        branch_id: row.get(3)?,
        node_id: row.get(4)?,
        work_id: row.get(5)?,
        title: row.get(6)?,
        surface: OpenUiSurface::parse(&surface),
        library_id: row.get(8)?,
        library_version: row.get(9)?,
        source_text: row.get(10)?,
        state_json: row.get(11)?,
        saved_queries_json: row.get(12)?,
        revision: i64_to_u64(revision),
        source_revision: i64_to_u64(source_revision),
        state_revision: i64_to_u64(state_revision),
        archived: archived != 0,
        created_at_ms: i64_to_u64(created),
        updated_at_ms: i64_to_u64(updated),
    })
}

/// Extracts deduplicated `art_<hex>` artifact IDs referenced inside OpenUI source text.
/// Shared by both `openui.rs` incremental sync and `library.rs` mark-and-sweep GC.
pub(crate) fn extract_openui_artifact_ids(source_text: &str) -> Vec<String> {
    if !source_text.contains("art_") {
        return Vec::new();
    }
    let bytes = source_text.as_bytes();
    let mut seen = std::collections::BTreeSet::new();
    let mut offset = 0usize;
    while let Some(rel) = source_text[offset..].find("art_") {
        let pos = offset + rel;
        let left_ok = pos == 0
            || (!bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_');
        let rest = &bytes[pos + 4..];
        let hex_len = rest
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let end = pos + 4 + hex_len;
        let right_ok = end == bytes.len()
            || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_');
        if left_ok && right_ok && hex_len >= 8 {
            seen.insert(source_text[pos..end].to_owned());
            offset = end;
        } else {
            // Advance only past `art_` so sequences like `art_1234_art_<real>` still match `<real>`.
            offset = pos + 4;
        }
    }
    seen.into_iter().collect()
}

/// Scans `source_text`, `state_json`, and `saved_queries_json` for `art_<hex>`
/// references and keeps `artifact_refs` rows with `owner_kind = 'openui_document'`
/// strictly in sync (persistent DB only).
fn sync_artifact_refs(
    tx: &rusqlite::Transaction<'_>,
    doc_id: &str,
    source_text: &str,
    state_json: &str,
    saved_queries_json: &str,
    now_ms: i64,
) -> StorageResult<()> {
    tx.execute(
        "DELETE FROM artifact_refs WHERE owner_kind = 'openui_document' AND owner_id = ?1",
        params![doc_id],
    )?;
    let mut ids = std::collections::BTreeSet::new();
    ids.extend(extract_openui_artifact_ids(source_text));
    ids.extend(extract_openui_artifact_ids(state_json));
    ids.extend(extract_openui_artifact_ids(saved_queries_json));
    for candidate in ids {
        // Only insert when the referenced artifact actually exists to satisfy FK.
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM artifacts WHERE artifact_id = ?1",
                params![candidate],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            tx.execute(
                "INSERT OR IGNORE INTO artifact_refs (artifact_id, owner_kind, owner_id, created_at_ms)
                 VALUES (?1, 'openui_document', ?2, ?3)",
                params![candidate, doc_id, now_ms],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Storage, StorageConfig};

    #[tokio::test]
    async fn dual_revisions_prevent_state_updates_from_conflicting_source_patch() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(StorageConfig::in_dir(dir.path())).unwrap();
        let doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: Some("doc_dual".into()),
                owner_kind: OpenUiOwnerKind::ChatCanvas,
                chat_id: None,
                branch_id: None,
                node_id: None,
                work_id: Some("w1".into()),
                title: "t".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"v1\")".into(),
                state_json: Some("{}".into()),
                saved_queries_json: None,
            })
            .await
            .unwrap();
        assert_eq!(doc.source_revision, 1);
        assert_eq!(doc.state_revision, 1);

        let mut s_rev = doc.state_revision;
        for i in 1..=5 {
            let updated = storage
                .openui()
                .patch_state_cas("doc_dual", None, s_rev, format!(r#"{{"n":{i}}}"#))
                .await
                .unwrap();
            s_rev = updated.state_revision;
            assert_eq!(updated.source_revision, 1);
            assert_eq!(updated.state_revision, 1 + i);
        }

        // Edit Mode source patch using original source_revision = 1 succeeds cleanly.
        let patched = storage
            .openui()
            .patch_source_cas("doc_dual", None, 1, "root = Text(\"v2\")".into(), None)
            .await
            .unwrap();
        assert_eq!(patched.source_revision, 2);
        assert_eq!(patched.state_revision, 6);
        assert_eq!(patched.revision, 7);
    }
}
