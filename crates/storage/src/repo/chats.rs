use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use openo1_protocol::ReasoningEffort;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use rusqlite::types::Value;

use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::fts::delete_fts_document;
use crate::fts::upsert_fts_document;
use crate::models::AppendChatNode;
use crate::models::BranchRole;
use crate::models::Chat;
use crate::models::ChatBranchHead;
use crate::models::ChatMutationSideEffects;
use crate::models::ChatNode;
use crate::models::ChatNodeMutationOutcome;
use crate::models::ChatNodeWindow;
use crate::models::ChatOutlineItem;
use crate::models::ChatRevertOutcome;
use crate::models::ChatRole;
use crate::models::ChatTreeNodeSummary;
use crate::models::ChatTreeView;
use crate::models::CreateChat;
use crate::models::DreamState;
use crate::models::NodeReaction;
use crate::models::NodeVisibility;
use crate::models::RecallEntityKind;
use crate::models::UpdateChat;
use crate::models::execution_tier_to_str;
use crate::models::make_preview_text;
use crate::models::parse_execution_tier;
use crate::models::parse_reasoning_effort;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

mod temporary;
mod titles;
pub(crate) use temporary::TemporaryChats;

/// Repository for L2 `chats` and tree-structured `chat_nodes`.
#[derive(Clone)]
pub struct ChatsRepo {
    db: DbEngine,
}

enum AppendMode {
    ResolveParent,
    AtHead {
        effort: Option<ReasoningEffort>,
        reports: Vec<String>,
        turn_id: Option<String>,
    },
}

impl ChatsRepo {
    /// Resolve the stored result through the active Chat head. Never accept
    /// an artifact ID from the model or accidentally inspect a sibling branch.
    pub async fn visible_tool_receipt(
        &self, chat_id: &str, branch_id: &str, project_id: Option<&str>, node_id: &str, index: usize,
    ) -> StorageResult<Option<serde_json::Value>> {
        let chat_id = chat_id.to_owned();
        let branch_id = branch_id.to_owned();
        let project_id = project_id.map(str::to_owned);
        let node_id = node_id.to_owned();
        let path = format!("$[{index}]");
        self.chat_db(&chat_id).read_interactive(move |conn| {
            let value: Option<String> = conn.query_row(
                "WITH RECURSIVE lineage(id,parent_id,depth) AS (
                    SELECT n.id,n.parent_id,n.depth FROM chats c JOIN chat_nodes n
                    ON n.id=c.active_leaf_node_id AND n.chat_id=c.id
                    WHERE c.id=?1 AND c.active_branch_id=?2 AND c.project_id IS ?5
                          AND n.visibility='visible'
                    UNION ALL
                    SELECT p.id,p.parent_id,p.depth FROM chat_nodes p JOIN lineage child
                    ON p.id=child.parent_id AND p.depth+1=child.depth
                    WHERE p.chat_id=?1 AND p.visibility='visible' AND child.id!=?3
                 )
                 SELECT json_extract(n.tool_calls_json,?4) FROM lineage l
                 JOIN chat_nodes n ON n.id=l.id
                 WHERE n.id=?3 AND n.role='assistant' AND n.branch_role='active'",
                params![chat_id, branch_id, node_id, path, project_id], |row| row.get(0)
            ).optional()?.flatten();
            Ok(value.map(|s| serde_json::from_str(&s)).transpose()?)
        }).await
    }

    /// Verifies that `ref_id` (`art_...` or `xref_...`) is attached to at least one
    /// visible ancestor `chat_node` along the active branch lineage.
    pub async fn visible_attachment_ref(
        &self,
        chat_id: &str,
        branch_id: &str,
        project_id: Option<&str>,
        ref_id: &str,
    ) -> StorageResult<bool> {
        let chat_id = chat_id.to_owned();
        let branch_id = branch_id.to_owned();
        let project_id = project_id.map(str::to_owned);
        let ref_id = ref_id.to_owned();
        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                let found: bool = conn.query_row(
                    "WITH RECURSIVE lineage(id, parent_id, depth) AS (
                        SELECT n.id, n.parent_id, n.depth FROM chats c JOIN chat_nodes n
                        ON n.id = c.active_leaf_node_id AND n.chat_id = c.id
                        WHERE c.id = ?1 AND c.active_branch_id = ?2 AND c.project_id IS ?3
                              AND n.visibility = 'visible'
                        UNION ALL
                        SELECT p.id, p.parent_id, p.depth FROM chat_nodes p JOIN lineage child
                        ON p.id = child.parent_id AND p.depth + 1 = child.depth
                        WHERE p.chat_id = ?1 AND p.visibility = 'visible'
                     )
                     SELECT EXISTS(
                         SELECT 1 FROM lineage l
                         JOIN chat_nodes n ON n.id = l.id
                         CROSS JOIN json_each(n.attachments_json) item
                         WHERE n.attachments_json <> '[]'
                           AND (
                               json_extract(item.value, '$.artifact_id') = ?4
                               OR json_extract(item.value, '$.external_ref_id') = ?4
                           )
                     )",
                    params![chat_id, branch_id, project_id, ref_id],
                    |row| row.get(0),
                )?;
                Ok(found)
            })
            .await
    }

    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    pub async fn create_chat(&self, input: CreateChat) -> StorageResult<Chat> {
        if input.temporary && input.project_id.is_some() {
            return Err(StorageError::InvalidArgument("临时聊天不能加入项目。".into()));
        }
        let reference_memory = input.reference_memory.unwrap_or(!input.temporary);
        let do_not_remember = input.temporary || input.do_not_remember;
        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id(if input.temporary { "chat_tmp" } else { "chat" }));
        let title = input
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| if input.temporary { "临时聊天" } else { titles::EMPTY }.to_owned());
        let active_branch_id = new_id("br");
        let now = now_epoch_ms();

        self.insert_chat(id.clone(), input.temporary, move |tx| {
            if let Some(ref pid) = input.project_id {
                let exists: bool = tx
                    .query_row("SELECT 1 FROM projects WHERE id = ?1 AND project_kind = 'chat'", params![pid], |_| {
                        Ok(true)
                    })
                    .optional()?
                    .unwrap_or(false);
                if !exists {
                    return Err(StorageError::NotFound {
                        entity: "project",
                        id: pid.clone(),
                    });
                }
            }

            let metadata_json = serde_json::to_string(&input.metadata)?;
            tx.execute(
                "INSERT INTO chats (
                    id, project_id, title, title_locked, pinned, archived,
                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                    memory_snapshot_json, reasoning_effort, execution_tier,
                    created_at_ms, updated_at_ms, last_message_at_ms,
                    starred, do_not_remember, external_source, external_id, metadata_json, temporary, reference_memory
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, 0,
                    ?6, NULL, 0,
                    NULL, ?7, ?8,
                    ?9, ?9, ?9,
                    ?10, ?11, ?12, ?13, ?14, ?15, ?16
                 )",
                params![
                    id,
                    input.project_id,
                    title,
                    i64::from(input.title_locked),
                    i64::from(input.pinned),
                    active_branch_id,
                    input.reasoning_effort.map(|e| e.as_str()),
                    execution_tier_to_str(input.execution_tier),
                    u64_to_i64(now),
                    i64::from(input.starred),
                    i64::from(do_not_remember),
                    input.external_source,
                    input.external_id,
                    metadata_json,
                    input.temporary,
                    reference_memory,
                ],
            )?;

            Ok(Chat {
                id,
                project_id: input.project_id,
                title,
                title_locked: input.title_locked,
                pinned: input.pinned,
                archived: false,
                starred: input.starred,
                do_not_remember,
                temporary: input.temporary,
                reference_memory,
                active_branch_id,
                active_leaf_node_id: None,
                memory_snapshot_version: 0,
                memory_snapshot_json: None,
                reasoning_effort: input.reasoning_effort,
                execution_tier: input.execution_tier,
                external_source: input.external_source,
                external_id: input.external_id,
                metadata: input.metadata,
                created_at_ms: now,
                updated_at_ms: now,
                last_message_at_ms: now,
            })
        })
        .await
    }

    pub async fn get_chat(&self, id: &str) -> StorageResult<Option<Chat>> {
        let id = id.to_string();
        let db = self.chat_db(&id);
        if matches!(db, temporary::ChatDb::Temporary(_, None)) {
            return Ok(None);
        }
        db.read_interactive(move |conn| {
            conn.query_row(
                "SELECT id, project_id, title, title_locked, pinned, archived,
                        active_branch_id, active_leaf_node_id, memory_snapshot_version,
                        memory_snapshot_json, reasoning_effort, execution_tier,
                        created_at_ms, updated_at_ms, last_message_at_ms,
                        starred, do_not_remember, external_source, external_id, metadata_json, temporary, reference_memory
                 FROM chats WHERE id = ?1",
                params![id],
                row_to_chat,
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn list_chats(
        &self,
        project_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> StorageResult<Vec<Chat>> {
        self.list_page(project_id, false, include_archived, None, limit, false).await
    }

    /// Seek by the complete sort key. Tree pages never load the (possibly very
    /// large) personal snapshot or external import payload into the sidebar.
    pub async fn list_page(
        &self, project_id: Option<&str>, unassigned: bool, include_archived: bool,
        after_id: Option<&str>, limit: usize, compact: bool,
    ) -> StorageResult<Vec<Chat>> {
        if project_id.is_some() && unassigned {
            return Err(StorageError::InvalidArgument("不能同时指定项目和未分组。".into()));
        }
        let project = project_id.map(str::to_owned);
        let cursor = after_id.map(str::to_owned);
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        self.db.read_interactive(move |conn| {
            let mut filters = String::from("temporary = 0");
            let mut args = Vec::<Value>::new();
            if let Some(pid) = project {
                filters.push_str(" AND project_id = ?");
                args.push(pid.into());
            } else if unassigned {
                filters.push_str(" AND project_id IS NULL");
            }
            if !include_archived {
                filters.push_str(" AND archived = 0");
            }
            let tx = conn.unchecked_transaction()?;
            if let Some(id) = cursor {
                let (archived, pinned, last): (i64, i64, i64) = tx.query_row(
                    &format!("SELECT archived,pinned,last_message_at_ms FROM chats WHERE {filters} AND id = ?"),
                    rusqlite::params_from_iter(args.iter().cloned().chain([Value::from(id.clone())])),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                ).optional()?.ok_or_else(|| StorageError::InvalidArgument("聊天列表已变化，请刷新。".into()))?;
                if include_archived {
                    filters.push_str(" AND (archived > ? OR (archived = ? AND (pinned,last_message_at_ms,id) < (?,?,?)))");
                    args.extend([Value::from(archived), Value::from(archived)]);
                } else {
                    filters.push_str(" AND (pinned,last_message_at_ms,id) < (?,?,?)");
                }
                args.extend([pinned.into(), last.into(), id.into()]);
            }
            args.push(limit.into());
            let (snapshot, metadata) = if compact { ("NULL", "'{}'") }
                else { ("memory_snapshot_json", "metadata_json") };
            let sql = format!("SELECT id, project_id, title, title_locked, pinned, archived,
                active_branch_id, active_leaf_node_id, memory_snapshot_version,
                {snapshot}, reasoning_effort, execution_tier, created_at_ms, updated_at_ms,
                last_message_at_ms, starred, do_not_remember, external_source, external_id,
                {metadata}, temporary, reference_memory FROM chats WHERE {filters}
                ORDER BY archived, pinned DESC, last_message_at_ms DESC, id DESC LIMIT ?");
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_chat)?;
            Ok(rows.collect::<Result<Vec<_>,_>>()?)
        }).await
    }

    pub async fn update_chat(&self, id: &str, patch: UpdateChat) -> StorageResult<Chat> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.chat_db(&id)
            .write_tx(move |tx| {
                let mut chat = fetch_chat_tx(tx, &id)?;
                if chat.temporary && (patch.do_not_remember == Some(false)
                    || patch.project_id.as_ref().is_some_and(Option::is_some))
                {
                    return Err(StorageError::InvalidArgument("临时聊天不能加入项目或参与记忆整理。".into()));
                }
                if let Some(enabled) = patch.reference_memory {
                    if enabled != chat.reference_memory
                        && (chat.active_leaf_node_id.is_some()
                            || tx.prepare("SELECT 1 FROM chat_nodes WHERE chat_id = ?1")?.exists([&id])?)
                    {
                        return Err(StorageError::InvalidArgument("请在首条消息前选择是否参考记忆。".into()));
                    }
                    if !enabled {
                        chat.memory_snapshot_json = None;
                        chat.memory_snapshot_version = 0;
                    }
                    chat.reference_memory = enabled;
                }
                if let Some(proj) = patch.project_id {
                    if let Some(ref pid) = proj
                        && !tx.prepare("SELECT 1 FROM projects WHERE id = ?1 AND project_kind = 'chat'")?.exists([pid])?
                    {
                        return Err(StorageError::NotFound { entity: "chat_project", id: pid.clone() });
                    }
                    chat.project_id = proj;
                }
                if let Some(title) = patch.title {
                    let trimmed = title.trim().to_string();
                    if !trimmed.is_empty() {
                        chat.title = trimmed;
                    }
                }
                if let Some(locked) = patch.title_locked {
                    chat.title_locked = locked;
                }
                if let Some(pinned) = patch.pinned {
                    chat.pinned = pinned;
                }
                if let Some(archived) = patch.archived {
                    chat.archived = archived;
                }
                if let Some(starred) = patch.starred {
                    chat.starred = starred;
                }
                if let Some(dnr) = patch.do_not_remember {
                    chat.do_not_remember = dnr;
                }
                if let Some(effort) = patch.reasoning_effort {
                    chat.reasoning_effort = effort;
                }
                if let Some(metadata) = patch.metadata {
                    chat.metadata = metadata;
                }
                chat.updated_at_ms = now;
                let metadata_json = serde_json::to_string(&chat.metadata)?;

                tx.execute(
                    "UPDATE chats SET
                        project_id = ?2,
                        title = ?3,
                        title_locked = ?4,
                        pinned = ?5,
                        archived = ?6,
                        reasoning_effort = ?7,
                        updated_at_ms = ?8,
                        starred = ?9,
                        do_not_remember = ?10,
                        metadata_json = ?11,
                        reference_memory = ?12,
                        memory_snapshot_json = CASE WHEN ?12 THEN memory_snapshot_json ELSE NULL END,
                        memory_snapshot_version = CASE WHEN ?12 THEN memory_snapshot_version ELSE 0 END
                     WHERE id = ?1",
                    params![
                        chat.id,
                        chat.project_id,
                        chat.title,
                        i64::from(chat.title_locked),
                        i64::from(chat.pinned),
                        i64::from(chat.archived),
                        chat.reasoning_effort.map(|e| e.as_str()),
                        u64_to_i64(chat.updated_at_ms),
                        i64::from(chat.starred),
                        i64::from(chat.do_not_remember),
                        metadata_json,
                        chat.reference_memory,
                    ],
                )?;
                Ok(chat)
            })
            .await
    }

    /// Dream background title evolution helper — atomically enforces `title_locked = 0` so Dream
    /// NEVER overwrites a user-locked chat title (PRD §3.2, §4.3).
    pub async fn update_chat_title_by_dream(
        &self,
        id: &str,
        new_title: &str,
    ) -> StorageResult<bool> {
        let id = id.to_string();
        let title = new_title.trim().to_string();
        if title.is_empty() {
            return Ok(false);
        }
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE chats
                     SET title = ?2, updated_at_ms = ?3
                     WHERE id = ?1 AND title_locked = 0 AND temporary = 0",
                    params![id, title, u64_to_i64(now)],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Persists a locked Zone-1 memory snapshot for Prefix-Cache stability (PRD §4.2).
    pub async fn set_chat_memory_snapshot(
        &self,
        chat_id: &str,
        snapshot_version: u64,
        snapshot_json: String,
    ) -> StorageResult<()> {
        let chat_id = chat_id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE chats
                     SET memory_snapshot_version = ?2,
                         memory_snapshot_json = ?3,
                         updated_at_ms = ?4
                     WHERE id = ?1 AND reference_memory = 1 AND temporary = 0",
                    params![
                        chat_id,
                        u64_to_i64(snapshot_version),
                        snapshot_json,
                        u64_to_i64(now),
                    ],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "chat",
                        id: chat_id,
                    });
                }
                Ok(())
            })
            .await
    }

    /// Legacy, disk-backed temporary rows only. New sessions never enter these tables.
    /// Only the daemon owning the data directory calls this at startup.
    pub async fn purge_temporary_chats(&self) -> StorageResult<()> {
        self.db.write_tx(move |tx| {
            tx.execute_batch(
                "DELETE FROM artifact_refs
                 WHERE owner_kind = 'openui_document'
                   AND owner_id IN (SELECT doc_id FROM openui_documents WHERE chat_id IN (SELECT id FROM chats WHERE temporary = 1));
                 DELETE FROM openui_documents WHERE chat_id IN (SELECT id FROM chats WHERE temporary = 1);
                 DELETE FROM event_log WHERE chat_id IN (SELECT id FROM chats WHERE temporary = 1);
                 DELETE FROM approvals WHERE chat_id IN (SELECT id FROM chats WHERE temporary = 1);
                 UPDATE chat_nodes SET parent_id = NULL WHERE chat_id IN (SELECT id FROM chats WHERE temporary = 1);
                 DELETE FROM chats WHERE temporary = 1;"
            )?;
            Ok(())
        }).await
    }

    pub async fn delete_chat(&self, id: &str) -> StorageResult<bool> {
        if self.is_temporary_id(id) {
            return Ok(self.delete_temporary(id).await);
        }
        let id = id.to_string();
        self.db
            .write_tx(move |tx| {
                if tx.prepare("SELECT 1 FROM chats WHERE id = ?1 AND temporary = 1")?.exists([&id])? {
                    tx.execute("DELETE FROM event_log WHERE chat_id = ?1", [&id])?;
                    tx.execute("DELETE FROM approvals WHERE chat_id = ?1", [&id])?;
                }
                let mut stmt = tx.prepare("SELECT id FROM chat_nodes WHERE chat_id = ?1")?;
                let node_ids: Vec<String> = stmt
                    .query_map(params![id], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                for nid in node_ids {
                    delete_fts_document(tx, RecallEntityKind::ChatNode.as_str(), &nid)?;
                }
                tx.execute(
                    "DELETE FROM artifact_refs
                     WHERE owner_kind = 'openui_document'
                       AND owner_id IN (SELECT doc_id FROM openui_documents WHERE chat_id = ?1)",
                    params![id],
                )?;
                tx.execute(
                    "DELETE FROM openui_documents WHERE chat_id = ?1",
                    params![id],
                )?;
                // SQLite checks parent_id RESTRICT as each node is cascaded,
                // even when its children are due to be deleted too. Detach only
                // this chat's nodes, including reverted and inactive branches.
                tx.execute(
                    "UPDATE chat_nodes SET parent_id = NULL
                     WHERE chat_id = ?1 AND parent_id IS NOT NULL",
                    params![id],
                )?;
                let changed = tx.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Forks a chat from its active branch leaf into a new independent chat.
    ///
    /// Persistent chats fork atomically inside `openo1.db` (cloning lineage nodes,
    /// `search_fts`, `artifact_refs`, and matching `openui_documents`), skipping
    /// `chat_turns`, clearing `external_source`/`external_id`, and marking copied
    /// nodes `dream_state = 'skipped'`. Temporary chats fork into a brand-new
    /// private in-memory SQLite DB with zero writes to `openo1.db`.
    pub async fn fork_chat(&self, source_chat_id: &str) -> StorageResult<Chat> {
        let now = now_epoch_ms();
        let source_id = source_chat_id.to_owned();
        if self.is_temporary_id(&source_id) {
            let src_id = source_id.clone();
            let snapshot = self
                .chat_db(&src_id)
                .read_interactive(move |conn| load_fork_snapshot_tx(conn, &src_id, true))
                .await?;
            let new_chat_id = new_id("chat_tmp");
            let new_branch_id = new_id("br");
            let doc_ids: Vec<String> = snapshot.docs.iter().map(|_| new_id("ouid")).collect();
            let doc_ids_for_tx = doc_ids.clone();
            let fork_chat = self
                .insert_chat(new_chat_id.clone(), true, move |tx| {
                    write_fork_snapshot_tx(
                        tx,
                        snapshot,
                        new_chat_id,
                        new_branch_id,
                        doc_ids_for_tx,
                        now,
                        true,
                    )
                })
                .await?;
            for doc_id in doc_ids {
                self.register_openui_doc(doc_id, fork_chat.id.clone());
            }
            return Ok(fork_chat);
        }

        let new_chat_id = new_id("chat");
        let new_branch_id = new_id("br");
        let repo = self.clone();
        self.db
            .write_tx(move |tx| {
                repo.ensure_persistent_id(&new_chat_id)?;
                let snapshot = load_fork_snapshot_tx(tx, &source_id, false)?;
                if snapshot.source.temporary {
                    return Err(StorageError::InvalidArgument(
                        "旧版磁盘临时聊天不支持直接分叉，请先新建临时聊天。".into(),
                    ));
                }
                let doc_ids: Vec<String> = snapshot.docs.iter().map(|_| new_id("ouid")).collect();
                write_fork_snapshot_tx(tx, snapshot, new_chat_id, new_branch_id, doc_ids, now, false)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Tree-Structured Chat Nodes (Append, Edit, Branch, Revert, Undo, Reactions)
    // -----------------------------------------------------------------------

    pub async fn append_node(&self, input: AppendChatNode) -> StorageResult<ChatNode> {
        self.append_node_inner(input, AppendMode::ResolveParent).await.map(|(node, _)| node)
    }

    /// Compare the caller's branch and leaf with the live head in the write
    /// transaction. None for the parent means the branch must still be empty.
    /// A rejected turn must not change the defaults of a different branch.
    pub async fn append_at_head(
        &self,
        input: AppendChatNode,
        effort: Option<ReasoningEffort>,
    ) -> StorageResult<ChatNode> {
        self.append_at_head_with_title(input, effort).await.map(|(node, _)| node)
    }

    /// Return the new title only when the same transaction actually assigned it.
    /// Looking it up after commit could race a rename or another branch.
    pub async fn append_at_head_with_title(
        &self,
        input: AppendChatNode,
        effort: Option<ReasoningEffort>,
    ) -> StorageResult<(ChatNode, Option<String>)> {
        self.append_node_inner(
            input,
            AppendMode::AtHead {
                effort,
                reports: Vec::new(),
                turn_id: None,
            },
        )
        .await
    }

    /// Same-transaction write of `user_node` and `chat_turns` row for crash recovery.
    /// Automatically skips `chat_turns` insertion for temporary chats.
    pub async fn append_at_head_with_title_and_turn(
        &self,
        input: AppendChatNode,
        effort: Option<ReasoningEffort>,
        turn_id: String,
    ) -> StorageResult<(ChatNode, Option<String>)> {
        self.append_node_inner(
            input,
            AppendMode::AtHead {
                effort,
                reports: Vec::new(),
                turn_id: Some(turn_id),
            },
        )
        .await
    }

    /// The report and its inbox acknowledgements must either both commit or
    /// both roll back, including when the daemon exits mid-synthesis.
    pub async fn append_work_report_at_head(
        &self, input: AppendChatNode, reports: Vec<String>,
    ) -> StorageResult<ChatNode> {
        if reports.is_empty() || input.role != ChatRole::Assistant {
            return Err(StorageError::InvalidArgument("Expected an assistant report and its source IDs".into()));
        }
        self.append_node_inner(
            input,
            AppendMode::AtHead {
                effort: None,
                reports,
                turn_id: None,
            },
        )
        .await
        .map(|(node, _)| node)
    }

    async fn append_node_inner(
        &self,
        input: AppendChatNode,
        mode: AppendMode,
    ) -> StorageResult<(ChatNode, Option<String>)> {
        let now = now_epoch_ms();
        self.chat_db(&input.chat_id)
            .write_tx(move |tx| {
                let chat = fetch_chat_tx(tx, &input.chat_id)?;
                let (effort, pending_turn_id) = match mode {
                    AppendMode::ResolveParent => (None, None),
                    AppendMode::AtHead {
                        effort,
                        reports,
                        turn_id,
                    } => {
                        if input.branch_id.as_ref() != Some(&chat.active_branch_id)
                            || input.parent_id != chat.active_leaf_node_id
                        {
                            return Err(StorageError::Conflict {
                                entity: "chat_branch",
                                id: input.chat_id,
                                reason: "active branch or leaf changed before append".into(),
                            });
                        }
                        if !reports.is_empty() {
                            super::works::notifications::acknowledge_at_head(tx, &chat, &reports, now)?;
                        }
                        (effort, turn_id)
                    }
                };
                let parent_id = match input.parent_id {
                    Some(pid) => Some(pid),
                    None => chat.active_leaf_node_id.clone(),
                };
                let branch_id = input
                    .branch_id
                    .unwrap_or_else(|| chat.active_branch_id.clone());

                let depth = if let Some(ref pid) = parent_id {
                    let parent_depth: Option<i64> = tx
                        .query_row(
                            "SELECT depth FROM chat_nodes
                             WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'",
                            params![pid, input.chat_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let pd = parent_depth.ok_or_else(|| StorageError::NotFound {
                        entity: "chat_node",
                        id: pid.clone(),
                    })?;
                    u32::try_from(pd.saturating_add(1)).unwrap_or(u32::MAX)
                } else {
                    0
                };

                let seq = next_chat_seq(tx, &input.chat_id)?;
                let node_id = input
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| new_id("node"));
                let content_without_notes =
                    openo1_protocol::strip_timeline_notes(&input.content_text, &input.metadata);
                let clean_text = openo1_openui::strip_protocol_markers(&content_without_notes);
                let preview = make_preview_text(&clean_text);
                let title = (input.role == ChatRole::User && titles::eligible(&chat))
                    .then(|| titles::initial(&clean_text, &input.attachments, &input.annotations));

                let attachments_json = serde_json::to_string(&input.attachments)?;
                let annotations_json = serde_json::to_string(&input.annotations)?;
                let tool_calls_json = serde_json::to_string(&input.tool_calls)?;
                let usage_json = input
                    .usage
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                let metadata_json = serde_json::to_string(&input.metadata)?;

                let reasoning_text = if chat.temporary {
                    None
                } else {
                    input.reasoning_text.and_then(|text| {
                        let cap = openo1_protocol::event::REASONING_DISPLAY_BYTES;
                        let end = text.floor_char_boundary(text.len().min(cap));
                        let clipped = &text[..end];
                        (!clipped.trim().is_empty()).then(|| clipped.to_owned())
                    })
                };
                tx.execute(
                    "INSERT INTO chat_nodes (
                        id, chat_id, parent_id, branch_id, branch_role, visibility,
                        revert_group_id, dream_state, depth, seq, role,
                        content_text, preview_text, reasoning_text,
                        attachments_json, annotations_json, reactions_json,
                        tool_calls_json, usage_json, metadata_json, created_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, 'active', 'visible',
                        NULL, ?5, ?6, ?7, ?8,
                        ?9, ?10, ?17,
                        ?11, ?12, '[]',
                        ?13, ?14, ?15, ?16
                     )",
                    params![
                        node_id,
                        input.chat_id,
                        parent_id,
                        branch_id,
                        input.dream_state.as_str(),
                        i64::from(depth),
                        u64_to_i64(seq),
                        input.role.as_str(),
                        input.content_text,
                        preview,
                        attachments_json,
                        annotations_json,
                        tool_calls_json,
                        usage_json,
                        metadata_json,
                        u64_to_i64(now),
                        reasoning_text,
                    ],
                )?;

                tx.execute(
                    "UPDATE chats
                     SET active_branch_id = ?2,
                         active_leaf_node_id = ?3,
                         updated_at_ms = ?4,
                         last_message_at_ms = ?4,
                         reasoning_effort = COALESCE(?5, reasoning_effort),
                         title = COALESCE(?6, title)
                     WHERE id = ?1",
                    params![
                        input.chat_id, branch_id, node_id, u64_to_i64(now),
                        effort.map(|value| value.as_str()),
                        title,
                    ],
                )?;

                if !chat.temporary && matches!(input.role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &node_id,
                        &input.chat_id,
                        input.role.as_str(),
                        &preview,
                        &clean_text,
                    )?;
                }

                if !chat.temporary
                    && input.role == ChatRole::User
                    && let Some(tid) = pending_turn_id.as_deref()
                {
                    super::recovery::insert_chat_turn_tx(
                        tx,
                        tid,
                        &input.chat_id,
                        &branch_id,
                        &node_id,
                        now,
                    )?;
                }

                if !chat.temporary && !input.attachments.is_empty() {
                    for item in &input.attachments {
                        if let Some(aid) = item.artifact_id()
                            && aid.starts_with("art_")
                        {
                            super::library::upsert_artifact_ref_tx(
                                tx,
                                aid,
                                "chat_node",
                                &node_id,
                                now,
                            )?;
                        }
                    }
                    super::library::backfill_library_source_from_attachments_tx(
                        tx,
                        &input.attachments,
                        &input.chat_id,
                        &node_id,
                    )?;
                }

                Ok((ChatNode {
                    id: node_id,
                    chat_id: input.chat_id,
                    parent_id,
                    branch_id,
                    branch_role: BranchRole::Active,
                    visibility: NodeVisibility::Visible,
                    revert_group_id: None,
                    dream_state: input.dream_state,
                    depth,
                    seq,
                    role: input.role,
                    content_text: input.content_text,
                    preview_text: preview,
                    reasoning_text,
                    attachments: input.attachments,
                    annotations: input.annotations,
                    reactions: Vec::new(),
                    tool_calls: input.tool_calls,
                    usage: input.usage,
                    metadata: input.metadata,
                    created_at_ms: now,
                }, title))
            })
            .await
    }

    /// Unscoped lookups deliberately cannot enumerate temporary trees.
    pub async fn get_node(&self, node_id: &str) -> StorageResult<Option<ChatNode>> {
        self.read_node(None, node_id).await
    }

    pub async fn get_chat_node(&self, chat_id: &str, node_id: &str) -> StorageResult<Option<ChatNode>> {
        self.read_node(Some(chat_id), node_id).await
    }

    async fn read_node(&self, chat_id: Option<&str>, node_id: &str) -> StorageResult<Option<ChatNode>> {
        let db = chat_id.map_or(temporary::ChatDb::Persistent(&self.db), |id| self.chat_db(id));
        let chat_id = chat_id.map(str::to_owned);
        let node_id = node_id.to_string();
        db.read_interactive(move |conn| {
            conn.query_row(
                "SELECT id, chat_id, parent_id, branch_id, branch_role, visibility,
                        revert_group_id, dream_state, depth, seq, role,
                        content_text, preview_text, reasoning_text,
                        attachments_json, annotations_json, reactions_json,
                        tool_calls_json, usage_json, metadata_json, created_at_ms
                 FROM chat_nodes WHERE id = ?1 AND (?2 IS NULL OR chat_id = ?2)",
                params![node_id, chat_id],
                row_to_chat_node_sql,
            )
            .optional()?
            .transpose()
        })
        .await
    }

    /// Non-destructively edits a node (PRD §4.1):
    /// - Marks `target_node_id` and its descendants as `branch_role = 'superseded'` (never deleted).
    /// - Creates a sibling node on a new active branch with the same `parent_id`.
    /// - Returns explicit `side_effects` (linked Works & L-A2 memories) without cancelling/deleting them.
    pub async fn edit_node(
        &self,
        chat_id: &str,
        target_node_id: &str,
        new_content_text: String,
        attachments: Option<Vec<openo1_protocol::ContentItem>>,
        annotations: Option<Vec<crate::models::InlineAnnotation>>,
    ) -> StorageResult<ChatNodeMutationOutcome> {
        let chat_id = chat_id.to_string();
        let target_node_id = target_node_id.to_string();
        let now = now_epoch_ms();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let target = fetch_visible_node_tx(tx, &chat_id, &target_node_id)?;
                let subtree_ids = collect_descendant_ids_tx(tx, &chat_id, &target_node_id, false)?;

                for nid in &subtree_ids {
                    tx.execute(
                        "UPDATE chat_nodes SET branch_role = 'superseded' WHERE id = ?1",
                        params![nid],
                    )?;
                    delete_fts_document(tx, RecallEntityKind::ChatNode.as_str(), nid)?;
                }

                let side_effects = collect_side_effects_tx(tx, &chat_id, &subtree_ids)?;

                let new_branch_id = new_id("br");
                let new_node_id = new_id("node");
                let seq = next_chat_seq(tx, &chat_id)?;
                let mut new_metadata = target.metadata;
                if let Some(obj) = new_metadata.as_object_mut() {
                    obj.remove("timeline");
                }
                let edit_without_notes =
                    openo1_protocol::strip_timeline_notes(&new_content_text, &new_metadata);
                let clean_edit_text = openo1_openui::strip_protocol_markers(&edit_without_notes);
                let preview = make_preview_text(&clean_edit_text);
                let final_attachments = attachments.unwrap_or(target.attachments);
                let final_annotations = annotations.unwrap_or(target.annotations);

                let attachments_json = serde_json::to_string(&final_attachments)?;
                let annotations_json = serde_json::to_string(&final_annotations)?;
                let metadata_json = serde_json::to_string(&new_metadata)?;

                tx.execute(
                    "INSERT INTO chat_nodes (
                        id, chat_id, parent_id, branch_id, branch_role, visibility,
                        revert_group_id, dream_state, depth, seq, role,
                        content_text, preview_text, reasoning_text,
                        attachments_json, annotations_json, reactions_json,
                        tool_calls_json, usage_json, metadata_json, created_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, 'active', 'visible',
                        NULL, 'pending', ?5, ?6, ?7,
                        ?8, ?9, NULL,
                        ?10, ?11, '[]',
                        '[]', NULL, ?12, ?13
                     )",
                    params![
                        new_node_id,
                        chat_id,
                        target.parent_id,
                        new_branch_id,
                        i64::from(target.depth),
                        u64_to_i64(seq),
                        target.role.as_str(),
                        new_content_text,
                        preview,
                        attachments_json,
                        annotations_json,
                        metadata_json,
                        u64_to_i64(now),
                    ],
                )?;

                tx.execute(
                    "UPDATE chats
                     SET active_branch_id = ?2,
                         active_leaf_node_id = ?3,
                         updated_at_ms = ?4,
                         last_message_at_ms = ?4
                     WHERE id = ?1",
                    params![chat_id, new_branch_id, new_node_id, u64_to_i64(now)],
                )?;

                let temp_chat = is_temporary(tx, &chat_id)?;
                if !temp_chat && matches!(target.role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &new_node_id,
                        &chat_id,
                        target.role.as_str(),
                        &preview,
                        &clean_edit_text,
                    )?;
                }
                if !temp_chat && !final_attachments.is_empty() {
                    for item in &final_attachments {
                        if let Some(aid) = item.artifact_id()
                            && aid.starts_with("art_")
                        {
                            super::library::upsert_artifact_ref_tx(
                                tx,
                                aid,
                                "chat_node",
                                &new_node_id,
                                now,
                            )?;
                        }
                    }
                    super::library::backfill_library_source_from_attachments_tx(
                        tx,
                        &final_attachments,
                        &chat_id,
                        &new_node_id,
                    )?;
                }

                let node = ChatNode {
                    id: new_node_id,
                    chat_id,
                    parent_id: target.parent_id,
                    branch_id: new_branch_id.clone(),
                    branch_role: BranchRole::Active,
                    visibility: NodeVisibility::Visible,
                    revert_group_id: None,
                    dream_state: DreamState::Pending,
                    depth: target.depth,
                    seq,
                    role: target.role,
                    content_text: new_content_text,
                    preview_text: preview,
                    reasoning_text: None,
                    attachments: final_attachments,
                    annotations: final_annotations,
                    reactions: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                    metadata: new_metadata,
                    created_at_ms: now,
                };

                Ok(ChatNodeMutationOutcome {
                    node,
                    new_branch_id,
                    side_effects,
                })
            })
            .await
    }

    /// Forks a parallel `active` branch under `parent_node_id` (PRD §4.1), leaving sibling
    /// branches active and untouched.
    pub async fn branch_from_node(
        &self,
        chat_id: &str,
        parent_node_id: &str,
        role: ChatRole,
        content_text: String,
        attachments: Vec<openo1_protocol::ContentItem>,
        annotations: Vec<crate::models::InlineAnnotation>,
    ) -> StorageResult<ChatNodeMutationOutcome> {
        let chat_id = chat_id.to_string();
        let parent_node_id = parent_node_id.to_string();
        let now = now_epoch_ms();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let parent = fetch_visible_node_tx(tx, &chat_id, &parent_node_id)?;
                let new_branch_id = new_id("br");
                let new_node_id = new_id("node");
                let seq = next_chat_seq(tx, &chat_id)?;
                let depth = parent.depth.saturating_add(1);
                let clean_branch_text = openo1_openui::strip_protocol_markers(&content_text);
                let preview = make_preview_text(&clean_branch_text);
                let attachments_json = serde_json::to_string(&attachments)?;
                let annotations_json = serde_json::to_string(&annotations)?;

                tx.execute(
                    "INSERT INTO chat_nodes (
                        id, chat_id, parent_id, branch_id, branch_role, visibility,
                        revert_group_id, dream_state, depth, seq, role,
                        content_text, preview_text, reasoning_text,
                        attachments_json, annotations_json, reactions_json,
                        tool_calls_json, usage_json, metadata_json, created_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, 'active', 'visible',
                        NULL, 'pending', ?5, ?6, ?7,
                        ?8, ?9, NULL,
                        ?10, ?11, '[]',
                        '[]', NULL, '{}', ?12
                     )",
                    params![
                        new_node_id,
                        chat_id,
                        parent.id,
                        new_branch_id,
                        i64::from(depth),
                        u64_to_i64(seq),
                        role.as_str(),
                        content_text,
                        preview,
                        attachments_json,
                        annotations_json,
                        u64_to_i64(now),
                    ],
                )?;

                tx.execute(
                    "UPDATE chats
                     SET active_branch_id = ?2,
                         active_leaf_node_id = ?3,
                         updated_at_ms = ?4,
                         last_message_at_ms = ?4
                     WHERE id = ?1",
                    params![chat_id, new_branch_id, new_node_id, u64_to_i64(now)],
                )?;

                let temp_chat = is_temporary(tx, &chat_id)?;
                if !temp_chat && matches!(role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &new_node_id,
                        &chat_id,
                        role.as_str(),
                        &preview,
                        &clean_branch_text,
                    )?;
                }
                if !temp_chat && !attachments.is_empty() {
                    for item in &attachments {
                        if let Some(aid) = item.artifact_id()
                            && aid.starts_with("art_")
                        {
                            super::library::upsert_artifact_ref_tx(
                                tx,
                                aid,
                                "chat_node",
                                &new_node_id,
                                now,
                            )?;
                        }
                    }
                    super::library::backfill_library_source_from_attachments_tx(
                        tx,
                        &attachments,
                        &chat_id,
                        &new_node_id,
                    )?;
                }

                let node = ChatNode {
                    id: new_node_id,
                    chat_id,
                    parent_id: Some(parent.id),
                    branch_id: new_branch_id.clone(),
                    branch_role: BranchRole::Active,
                    visibility: NodeVisibility::Visible,
                    revert_group_id: None,
                    dream_state: DreamState::Pending,
                    depth,
                    seq,
                    role,
                    content_text,
                    preview_text: preview,
                    reasoning_text: None,
                    attachments,
                    annotations,
                    reactions: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                    metadata: serde_json::json!({}),
                    created_at_ms: now,
                };

                Ok(ChatNodeMutationOutcome {
                    node,
                    new_branch_id,
                    side_effects: ChatMutationSideEffects::default(),
                })
            })
            .await
    }

    /// Soft-reverts `target_node_id` and all its visible descendants with a shared `revert_group_id`
    /// (PRD §4.1), returning explicit `side_effects` without touching disk or background Works.
    pub async fn revert_node(
        &self,
        chat_id: &str,
        target_node_id: &str,
    ) -> StorageResult<ChatRevertOutcome> {
        let chat_id = chat_id.to_string();
        let target_node_id = target_node_id.to_string();
        let now = now_epoch_ms();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let target = fetch_visible_node_tx(tx, &chat_id, &target_node_id)?;
                let visible_subtree =
                    collect_descendant_ids_tx(tx, &chat_id, &target_node_id, true)?;
                debug_assert!(!visible_subtree.is_empty());

                let revert_group_id = new_id("rev");
                for nid in &visible_subtree {
                    tx.execute(
                        "UPDATE chat_nodes
                         SET visibility = 'reverted', revert_group_id = ?2
                         WHERE id = ?1",
                        params![nid, revert_group_id],
                    )?;
                    delete_fts_document(tx, RecallEntityKind::ChatNode.as_str(), nid)?;
                }

                let side_effects = collect_side_effects_tx(tx, &chat_id, &visible_subtree)?;

                let new_leaf = target.parent_id.clone();
                let new_branch: Option<String> = match &new_leaf {
                    Some(pid) => tx
                        .query_row(
                            "SELECT branch_id FROM chat_nodes WHERE id = ?1",
                            params![pid],
                            |row| row.get(0),
                        )
                        .optional()?,
                    None => None,
                };

                if let Some(br) = new_branch {
                    tx.execute(
                        "UPDATE chats
                         SET active_branch_id = ?2,
                             active_leaf_node_id = ?3,
                             updated_at_ms = ?4
                         WHERE id = ?1",
                        params![chat_id, br, new_leaf, u64_to_i64(now)],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE chats
                         SET active_leaf_node_id = ?2,
                             updated_at_ms = ?3
                         WHERE id = ?1",
                        params![chat_id, new_leaf, u64_to_i64(now)],
                    )?;
                }

                Ok(ChatRevertOutcome {
                    revert_group_id,
                    reverted_count: visible_subtree.len(),
                    new_active_leaf_node_id: new_leaf,
                    side_effects,
                })
            })
            .await
    }

    /// One-click undo for a previous `revert_node` operation by `revert_group_id`.
    pub async fn undo_revert(&self, chat_id: &str, revert_group_id: &str) -> StorageResult<usize> {
        let chat_id = chat_id.to_string();
        let revert_group_id = revert_group_id.to_string();
        let now = now_epoch_ms();

        struct RestoredNodeRow {
            id: String,
            branch_id: String,
            branch_role: String,
            role: String,
            _preview: String,
            content: String,
            metadata_json: String,
            depth: i64,
            seq: i64,
        }

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let mut stmt = tx.prepare(
                    "SELECT id, branch_id, branch_role, role, preview_text, content_text, metadata_json, depth, seq
                     FROM chat_nodes
                     WHERE chat_id = ?1 AND revert_group_id = ?2 AND visibility = 'reverted'
                     ORDER BY depth ASC, seq ASC",
                )?;
                let restored: Vec<RestoredNodeRow> = stmt
                    .query_map(params![chat_id, revert_group_id], |row| {
                        Ok(RestoredNodeRow {
                            id: row.get(0)?,
                            branch_id: row.get(1)?,
                            branch_role: row.get(2)?,
                            role: row.get(3)?,
                            _preview: row.get(4)?,
                            content: row.get(5)?,
                            metadata_json: row.get(6)?,
                            depth: row.get(7)?,
                            seq: row.get(8)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                if restored.is_empty() {
                    return Err(StorageError::NotFound {
                        entity: "revert_group",
                        id: revert_group_id,
                    });
                }

                // A later revert can hide the parent of an older group.
                // Restoring the child first would create a disconnected path.
                let blocked: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM chat_nodes child
                        JOIN chat_nodes parent ON parent.id = child.parent_id
                        WHERE child.chat_id = ?1 AND child.revert_group_id = ?2
                          AND parent.visibility = 'reverted' AND parent.revert_group_id IS NOT ?2
                    )",
                    params![chat_id, revert_group_id],
                    |row| row.get(0),
                )?;
                if blocked {
                    return Err(StorageError::Conflict {
                        entity: "revert_group",
                        id: revert_group_id,
                        reason: "restore the parent group first".into(),
                    });
                }

                tx.execute(
                    "UPDATE chat_nodes
                     SET visibility = 'visible', revert_group_id = NULL
                     WHERE chat_id = ?1 AND revert_group_id = ?2",
                    params![chat_id, revert_group_id],
                )?;

                let mut best_leaf: Option<(i64, i64, String, String)> = None;
                let temporary = is_temporary(tx, &chat_id)?;
                for item in &restored {
                    if !temporary && item.branch_role == "active"
                        && (item.role == "user" || item.role == "assistant")
                    {
                        let restored_without_notes = openo1_protocol::strip_timeline_notes_json(
                            &item.content,
                            &item.metadata_json,
                        );
                        let clean_restored =
                            openo1_openui::strip_protocol_markers(&restored_without_notes);
                        let clean_preview = make_preview_text(&clean_restored);
                        upsert_fts_document(
                            tx,
                            RecallEntityKind::ChatNode.as_str(),
                            &item.id,
                            &chat_id,
                            &item.role,
                            &clean_preview,
                            &clean_restored,
                        )?;
                    }
                    if item.branch_role == "active"
                        && best_leaf
                            .as_ref()
                            .is_none_or(|(bd, bseq, _, _)| (item.depth, item.seq) >= (*bd, *bseq))
                    {
                        best_leaf = Some((
                            item.depth,
                            item.seq,
                            item.branch_id.clone(),
                            item.id.clone(),
                        ));
                    }
                }

                if let Some((_, _, bid, nid)) = best_leaf {
                    tx.execute(
                        "UPDATE chats
                         SET active_branch_id = ?2,
                             active_leaf_node_id = ?3,
                             updated_at_ms = ?4
                         WHERE id = ?1",
                        params![chat_id, bid, nid, u64_to_i64(now)],
                    )?;
                }

                Ok(restored.len())
            })
            .await
    }

    /// Switches the chat's active branch to `branch_id` and moves `active_leaf_node_id` to the
    /// deepest visible node on that branch.
    pub async fn activate_branch(&self, chat_id: &str, branch_id: &str) -> StorageResult<Chat> {
        let chat_id = chat_id.to_string();
        let branch_id = branch_id.to_string();
        let now = now_epoch_ms();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let mut chat = fetch_chat_tx(tx, &chat_id)?;
                let leaf: Option<String> = tx
                    .query_row(
                        "SELECT id FROM chat_nodes
                         WHERE chat_id = ?1 AND branch_id = ?2 AND visibility = 'visible'
                         ORDER BY depth DESC, seq DESC
                         LIMIT 1",
                        params![chat_id, branch_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let leaf_id = leaf.ok_or_else(|| StorageError::NotFound {
                    entity: "chat_branch",
                    id: branch_id.clone(),
                })?;

                tx.execute(
                    "UPDATE chats
                     SET active_branch_id = ?2,
                         active_leaf_node_id = ?3,
                         updated_at_ms = ?4
                     WHERE id = ?1",
                    params![chat_id, branch_id, leaf_id, u64_to_i64(now)],
                )?;

                chat.active_branch_id = branch_id;
                chat.active_leaf_node_id = Some(leaf_id);
                chat.updated_at_ms = now;
                Ok(chat)
            })
            .await
    }

    pub async fn add_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: String,
        actor: String,
    ) -> StorageResult<Vec<NodeReaction>> {
        let chat_id = chat_id.to_string();
        let node_id = node_id.to_string();
        let emoji = emoji.trim().to_string();
        if emoji.is_empty() {
            return Err(StorageError::InvalidArgument(
                "reaction emoji cannot be empty".to_string(),
            ));
        }
        let now = now_epoch_ms();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let raw: String = tx
                    .query_row(
                        "SELECT reactions_json FROM chat_nodes WHERE id = ?1 AND chat_id = ?2",
                        params![node_id, chat_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "chat_node",
                        id: node_id.clone(),
                    })?;

                let mut reactions: Vec<NodeReaction> = serde_json::from_str(&raw)?;
                if !reactions
                    .iter()
                    .any(|r| r.emoji == emoji && r.actor == actor)
                {
                    reactions.push(NodeReaction {
                        emoji,
                        actor,
                        created_at_ms: now,
                    });
                    let updated = serde_json::to_string(&reactions)?;
                    tx.execute(
                        "UPDATE chat_nodes SET reactions_json = ?2 WHERE id = ?1",
                        params![node_id, updated],
                    )?;
                }
                Ok(reactions)
            })
            .await
    }

    pub async fn remove_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: &str,
        actor: &str,
    ) -> StorageResult<Vec<NodeReaction>> {
        let chat_id = chat_id.to_string();
        let node_id = node_id.to_string();
        let emoji = emoji.to_string();
        let actor = actor.to_string();

        self.chat_db(&chat_id)
            .write_tx(move |tx| {
                let raw: String = tx
                    .query_row(
                        "SELECT reactions_json FROM chat_nodes WHERE id = ?1 AND chat_id = ?2",
                        params![node_id, chat_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "chat_node",
                        id: node_id.clone(),
                    })?;

                let mut reactions: Vec<NodeReaction> = serde_json::from_str(&raw)?;
                reactions.retain(|r| !(r.emoji == emoji && r.actor == actor));
                let updated = serde_json::to_string(&reactions)?;
                tx.execute(
                    "UPDATE chat_nodes SET reactions_json = ?2 WHERE id = ?1",
                    params![node_id, updated],
                )?;
                Ok(reactions)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Read Queries: Lightweight Outline, Cursor-Paginated Window & Full Tree
    // -----------------------------------------------------------------------

    /// Returns a lightweight outline of the active (or specified) branch lineage without loading
    /// large `content_text`, `reasoning_text`, or `tool_calls_json` blobs (PRD §3.3).
    pub async fn get_chat_outline(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> StorageResult<Vec<ChatOutlineItem>> {
        let chat_id = chat_id.to_string();
        let branch_id = branch_id.map(str::to_string);
        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                let Some(leaf_id) = resolve_lineage_leaf(conn, &chat_id, branch_id.as_deref())?
                else {
                    return Ok(Vec::new());
                };

                let mut stmt = conn.prepare(
                    "WITH RECURSIVE lineage AS (
                        SELECT id, parent_id, branch_id, depth, seq, role, preview_text,
                               attachments_json, annotations_json, reactions_json, created_at_ms
                        FROM chat_nodes
                        WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'
                        UNION ALL
                        SELECT p.id, p.parent_id, p.branch_id, p.depth, p.seq, p.role, p.preview_text,
                               p.attachments_json, p.annotations_json, p.reactions_json, p.created_at_ms
                        FROM chat_nodes p
                        JOIN lineage c ON c.parent_id = p.id
                        WHERE p.visibility = 'visible'
                     )
                     SELECT id, parent_id, branch_id, depth, seq, role, preview_text,
                            attachments_json, annotations_json, reactions_json, created_at_ms
                     FROM lineage
                     ORDER BY depth ASC, seq ASC",
                )?;
                let mut rows = stmt.query(params![leaf_id, chat_id])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let role_str: String = row.get(5)?;
                    let att_json: String = row.get(7)?;
                    let ann_json: String = row.get(8)?;
                    let rea_json: String = row.get(9)?;
                    let att_count = json_array_len(&att_json);
                    let ann_count = json_array_len(&ann_json);
                    let rea_count = json_array_len(&rea_json);
                    out.push(ChatOutlineItem {
                        id: row.get(0)?,
                        parent_id: row.get(1)?,
                        branch_id: row.get(2)?,
                        depth: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                        seq: i64_to_u64(row.get(4)?),
                        role: ChatRole::parse(&role_str).unwrap_or(ChatRole::User),
                        preview_text: row.get(6)?,
                        has_attachments: att_count > 0,
                        annotation_count: ann_count,
                        reaction_count: rea_count,
                        created_at_ms: i64_to_u64(row.get(10)?),
                    });
                }
                Ok(out)
            })
            .await
    }

    /// Map the visible ancestry of an exact active head to prompt items, oldest first.
    /// The mapper runs leaf first, once per node. Preview, reactions, usage and
    /// metadata are omitted from the projection. Tool receipts stay available.
    pub async fn map_active_prompt_lineage<T, F>(
        &self,
        chat_id: &str,
        branch_id: &str,
        expected_leaf: Option<&str>,
        mut map: F,
    ) -> StorageResult<Vec<T>>
    where
        T: Send + 'static,
        F: FnMut(ChatNode) -> Option<T> + Send + 'static,
    {
        let chat_id = chat_id.to_owned();
        let branch_id = branch_id.to_owned();
        let mut next = expected_leaf.map(str::to_owned);
        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                // Keep the head check and every parent lookup in one WAL snapshot.
                let tx = conn.unchecked_transaction()?;
                let changed = || StorageError::Conflict {
                    entity: "chat_branch",
                    id: chat_id.clone(),
                    reason: "chat lineage changed while preparing history".into(),
                };
                let current: bool = tx
                    .query_row(
                        "SELECT active_branch_id = ?2 AND active_leaf_node_id IS ?3
                         FROM chats WHERE id = ?1",
                        params![chat_id, branch_id, next],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "chat",
                        id: chat_id.clone(),
                    })?;
                if !current {
                    return Err(changed());
                }

                // One indexed lookup per edge, without page rescans or a second
                // in-memory copy of all nodes. Parents may belong to older branches.
                let mut node_query = tx.prepare_cached(
                    "SELECT id, chat_id, parent_id, branch_id, branch_role, visibility,
                            revert_group_id, dream_state, depth, seq, role,
                            content_text, '', NULL, attachments_json, annotations_json, '[]',
                            tool_calls_json, NULL, '{}', created_at_ms
                     FROM chat_nodes WHERE id = ?1 AND chat_id = ?2",
                )?;
                let mut items = Vec::new();
                // (chat_id, seq) is unique. Avoid retaining every variable-length
                // node ID or relying on depth values for cycle detection.
                let mut visited = HashSet::new();
                while let Some(id) = next {
                    let mut rows = node_query.query(params![id, chat_id])?;
                    let row = rows.next()?.ok_or_else(changed)?;
                    if row.get_ref(5)? == rusqlite::types::ValueRef::Text(b"reverted") {
                        if visited.is_empty() {
                            return Err(changed());
                        }
                        break;
                    }
                    if !visited.insert(row.get::<_, i64>(9)?) {
                        return Err(changed());
                    }
                    let node = row_to_chat_node_sql(row)??;
                    next = node.parent_id.clone();
                    if let Some(item) = map(node) {
                        items.push(item);
                    }
                }
                items.reverse();
                Ok(items)
            })
            .await
    }

    /// Sums reported `TokenUsage` across every visible assistant node along the
    /// active branch lineage (indexed parent walk inside one WAL snapshot).
    /// Returns `None` when the branch has no reported token counters yet.
    pub async fn active_branch_usage(
        &self,
        chat_id: &str,
        branch_id: &str,
        expected_leaf: Option<&str>,
    ) -> StorageResult<Option<openo1_protocol::TokenUsage>> {
        let Some(leaf) = expected_leaf.map(str::to_owned) else {
            return Ok(None);
        };
        let chat_id = chat_id.to_owned();
        let branch_id = branch_id.to_owned();
        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let current: bool = tx
                    .query_row(
                        "SELECT active_branch_id = ?2 AND active_leaf_node_id IS ?3
                         FROM chats WHERE id = ?1",
                        params![chat_id, branch_id, leaf],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !current {
                    return Ok(None);
                }

                let mut node_query = tx.prepare_cached(
                    "SELECT parent_id, visibility, seq, role, usage_json, metadata_json
                     FROM chat_nodes WHERE id = ?1 AND chat_id = ?2",
                )?;
                let mut total = openo1_protocol::TokenUsage::default();
                let mut any_reported = false;
                let mut visited = HashSet::new();
                let mut next = Some(leaf);
                while let Some(id) = next {
                    let mut rows = node_query.query(params![id, chat_id])?;
                    let Some(row) = rows.next()? else {
                        break;
                    };
                    let visibility = row.get::<_, String>(1)?;
                    if visibility == "reverted" {
                        break;
                    }
                    if !visited.insert(row.get::<_, i64>(2)?) {
                        break;
                    }
                    let role = row.get::<_, String>(3)?;
                    if role == "assistant" {
                        let usage_json: Option<String> = row.get(4)?;
                        let metadata_json: String = row.get(5)?;
                        let mut u = usage_json
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<openo1_protocol::TokenUsage>(raw).ok())
                            .unwrap_or_default();
                        if u.cached_input_tokens.is_none()
                            && let Ok(meta) = serde_json::from_str::<serde_json::Value>(&metadata_json)
                            && let Some(hit) = meta
                                .get("prompt_cache_hit_tokens")
                                .and_then(serde_json::Value::as_u64)
                        {
                            u.cached_input_tokens = Some(hit);
                            u.cache_reported_input_tokens = u.input_tokens;
                        }
                        if u.input_tokens > 0
                            || u.output_tokens > 0
                            || u.total_tokens > 0
                            || u.cached_input_tokens.is_some()
                        {
                            total += u;
                            any_reported = true;
                        }
                    }
                    next = row.get::<_, Option<String>>(0)?;
                }
                Ok(any_reported.then_some(total))
            })
            .await
    }

    /// Cursor-paginated virtualized window query over the active (or specified) branch lineage.
    ///
    /// - `before_depth`: fetch up to `limit` nodes strictly older than `before_depth` (scrolling up).
    /// - `after_depth`: fetch up to `limit` nodes strictly newer than `after_depth` (scrolling down).
    /// - Neither: fetch the most recent `limit` nodes at the tail of the conversation.
    pub async fn get_chat_nodes_window(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
        before_depth: Option<u32>,
        after_depth: Option<u32>,
        limit: usize,
    ) -> StorageResult<ChatNodeWindow> {
        if before_depth.is_some() && after_depth.is_some() {
            return Err(StorageError::InvalidArgument(
                "before_depth and after_depth are mutually exclusive".into(),
            ));
        }
        let chat_id = chat_id.to_string();
        let branch_id = branch_id.map(str::to_string);
        let limit = limit.clamp(1, 200);

        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                let chat = fetch_chat_tx(conn, &chat_id)?;
                let target_branch = branch_id.unwrap_or_else(|| chat.active_branch_id.clone());
                let Some(leaf_id) = resolve_lineage_leaf(conn, &chat_id, Some(&target_branch))?
                else {
                    return Ok(ChatNodeWindow {
                        chat_id,
                        branch_id: target_branch,
                        nodes: Vec::new(),
                        total_in_lineage: 0,
                        has_more_before: false,
                        has_more_after: false,
                    });
                };

                // Walk the full lineage to preserve the exact total and pagination flags, while
                // retaining only the requested page's IDs. Depth increases by one on every
                // parent-child edge and (chat_id, seq) is unique, so a bounded ordered map can
                // select the requested page without sorting or retaining the complete spine.
                let mut spine_stmt = conn.prepare(
                    "WITH RECURSIVE lineage AS (
                        SELECT id, parent_id, depth, seq
                        FROM chat_nodes
                        WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'
                        UNION ALL
                        SELECT p.id, p.parent_id, p.depth, p.seq
                        FROM chat_nodes p
                        JOIN lineage c ON c.parent_id = p.id
                        WHERE p.visibility = 'visible'
                     )
                     SELECT id, depth, seq FROM lineage",
                )?;
                let mut rows = spine_stmt.query(params![leaf_id, chat_id])?;
                let mut selected_ids = BTreeMap::new();
                let mut total = 0usize;
                let mut eligible = 0usize;
                while let Some(row) = rows.next()? {
                    let node_id_value = row.get_ref(0)?;
                    let node_id = node_id_value.as_str().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            node_id_value.data_type(),
                            Box::new(error),
                        )
                    })?;
                    let depth = row.get::<_, i64>(1)?;
                    let seq = row.get::<_, i64>(2)?;
                    let key = (depth, seq);
                    total = total.saturating_add(1);

                    if let Some(before) = before_depth {
                        if depth < i64::from(before) {
                            eligible = eligible.saturating_add(1);
                            if selected_ids.len() < limit {
                                selected_ids.insert(key, node_id.to_string());
                            } else if selected_ids
                                .first_key_value()
                                .is_some_and(|(smallest, _)| key > *smallest)
                            {
                                selected_ids.pop_first();
                                selected_ids.insert(key, node_id.to_string());
                            }
                        }
                    } else if let Some(after) = after_depth {
                        if depth > i64::from(after) {
                            eligible = eligible.saturating_add(1);
                            if selected_ids.len() < limit {
                                selected_ids.insert(key, node_id.to_string());
                            } else if selected_ids
                                .last_key_value()
                                .is_some_and(|(largest, _)| key < *largest)
                            {
                                selected_ids.pop_last();
                                selected_ids.insert(key, node_id.to_string());
                            }
                        }
                    } else {
                        if selected_ids.len() < limit {
                            selected_ids.insert(key, node_id.to_string());
                        } else if selected_ids
                            .first_key_value()
                            .is_some_and(|(smallest, _)| key > *smallest)
                        {
                            selected_ids.pop_first();
                            selected_ids.insert(key, node_id.to_string());
                        }
                    }
                }
                drop(rows);
                drop(spine_stmt);

                let has_more_before = if before_depth.is_some() {
                    eligible > selected_ids.len()
                } else if after_depth.is_some() {
                    total > eligible
                } else {
                    total > selected_ids.len()
                };
                let has_more_after = if before_depth.is_some() {
                    total > eligible
                } else if after_depth.is_some() {
                    eligible > selected_ids.len()
                } else {
                    false
                };
                let window_ids: Vec<String> = selected_ids.into_values().collect();
                let mut nodes_by_id = HashMap::with_capacity(window_ids.len());
                if !window_ids.is_empty() {
                    let mut sql = String::from(
                        "SELECT id, chat_id, parent_id, branch_id, branch_role, visibility,
                                revert_group_id, dream_state, depth, seq, role,
                                content_text, preview_text, reasoning_text,
                                attachments_json, annotations_json, reactions_json,
                                tool_calls_json, usage_json, metadata_json, created_at_ms
                         FROM chat_nodes WHERE id IN (",
                    );
                    let mut values = Vec::with_capacity(window_ids.len());
                    for (idx, _) in window_ids.iter().enumerate() {
                        if idx > 0 {
                            sql.push_str(", ");
                        }
                        sql.push('?');
                        values.push(Value::Text(window_ids[idx].clone()));
                    }
                    sql.push(')');
                    let mut stmt = conn.prepare(&sql)?;
                    let rows =
                        stmt.query_map(rusqlite::params_from_iter(values), row_to_chat_node_sql)?;
                    for row in rows {
                        let node = row??;
                        nodes_by_id.insert(node.id.clone(), node);
                    }
                }
                let nodes = window_ids
                    .iter()
                    .filter_map(|nid| nodes_by_id.remove(nid))
                    .collect::<Vec<_>>();

                Ok(ChatNodeWindow {
                    chat_id,
                    branch_id: target_branch,
                    nodes,
                    total_in_lineage: u32::try_from(total).unwrap_or(u32::MAX),
                    has_more_before,
                    has_more_after,
                })
            })
            .await
    }

    /// Returns the full lightweight conversation branch tree topology for the Branch Switcher UI.
    pub async fn get_chat_tree(
        &self,
        chat_id: &str,
        include_reverted: bool,
    ) -> StorageResult<ChatTreeView> {
        let chat_id = chat_id.to_string();
        self.chat_db(&chat_id)
            .read_interactive(move |conn| {
                let chat = fetch_chat_tx(conn, &chat_id)?;
                let sql = if include_reverted {
                    "SELECT id, parent_id, branch_id, branch_role, visibility, depth, seq, role,
                            preview_text, created_at_ms
                     FROM chat_nodes
                     WHERE chat_id = ?1
                     ORDER BY depth ASC, seq ASC"
                } else {
                    "SELECT id, parent_id, branch_id, branch_role, visibility, depth, seq, role,
                            preview_text, created_at_ms
                     FROM chat_nodes
                     WHERE chat_id = ?1 AND visibility = 'visible'
                     ORDER BY depth ASC, seq ASC"
                };

                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query(params![chat_id])?;
                let mut nodes = Vec::new();
                let mut branch_heads: BTreeMap<String, ChatBranchHead> = BTreeMap::new();

                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    let parent_id: Option<String> = row.get(1)?;
                    let branch_id: String = row.get(2)?;
                    let branch_role = BranchRole::parse(&row.get::<_, String>(3)?);
                    let visibility = NodeVisibility::parse(&row.get::<_, String>(4)?);
                    let depth = u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
                    let seq = i64_to_u64(row.get(6)?);
                    let role = ChatRole::parse(&row.get::<_, String>(7)?).unwrap_or(ChatRole::User);
                    let preview_text: String = row.get(8)?;
                    let created_at_ms = i64_to_u64(row.get(9)?);

                    if visibility == NodeVisibility::Visible {
                        branch_heads
                            .entry(branch_id.clone())
                            .and_modify(|h| {
                                if depth >= h.leaf_depth {
                                    h.leaf_node_id = id.clone();
                                    h.leaf_depth = depth;
                                    h.branch_role = branch_role;
                                    h.updated_at_ms = h.updated_at_ms.max(created_at_ms);
                                }
                            })
                            .or_insert(ChatBranchHead {
                                branch_id: branch_id.clone(),
                                branch_role,
                                leaf_node_id: id.clone(),
                                leaf_depth: depth,
                                updated_at_ms: created_at_ms,
                            });
                    }

                    nodes.push(ChatTreeNodeSummary {
                        id,
                        parent_id,
                        branch_id,
                        branch_role,
                        visibility,
                        depth,
                        seq,
                        role,
                        preview_text,
                        created_at_ms,
                    });
                }

                Ok(ChatTreeView {
                    chat_id,
                    active_branch_id: chat.active_branch_id,
                    active_leaf_node_id: chat.active_leaf_node_id,
                    branches: branch_heads.into_values().collect(),
                    nodes,
                })
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Dream Per-Node Consumption Queries (PRD §4.3)
    // -----------------------------------------------------------------------

    /// Fetches undigested, visible, active-branch nodes using the partial index
    /// `idx_chat_nodes_dream_pending` (O(pending) regardless of total historical messages!).
    pub async fn list_pending_dream_nodes(&self, limit: usize) -> StorageResult<Vec<ChatNode>> {
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.db
            .read_background(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT n.id, n.chat_id, n.parent_id, n.branch_id, n.branch_role, n.visibility,
                            n.revert_group_id, n.dream_state, n.depth, n.seq, n.role,
                            n.content_text, n.preview_text, n.reasoning_text,
                            n.attachments_json, n.annotations_json, n.reactions_json,
                            n.tool_calls_json, n.usage_json, n.metadata_json, n.created_at_ms
                     FROM chat_nodes n
                     INNER JOIN chats c ON c.id = n.chat_id
                     WHERE n.dream_state = 'pending'
                       AND n.branch_role = 'active'
                       AND n.visibility = 'visible'
                       AND c.do_not_remember = 0
                     ORDER BY n.created_at_ms ASC, n.seq ASC
                     LIMIT ?1",
                )?;
                let mut rows = stmt.query(params![limit])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_chat_node_sql(row)??);
                }
                Ok(out)
            })
            .await
    }

    /// Count a turn once across both queues. A previously digested personal
    /// turn can still be pending after attaching its chat to a project.
    pub async fn count_pending_dream_turns(&self) -> StorageResult<u64> {
        self.db
            .read_background(move |conn| {
                let count: i64 = conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM chat_nodes n
                     INNER JOIN chats c ON c.id = n.chat_id
                     WHERE n.dream_state = 'pending'
                       AND n.branch_role = 'active'
                       AND n.visibility = 'visible'
                       AND n.role = 'user'
                       AND c.do_not_remember = 0 AND c.temporary = 0)
                     + (SELECT COUNT(*) FROM chat_project_dream_progress q
                         INDEXED BY idx_chat_project_dream_pending
                         CROSS JOIN chat_project_dream_sources s
                         WHERE q.complete = 0 AND q.node_id = s.node_id
                           AND q.project_id = s.project_id AND s.role = 'user'
                           AND s.dream_state = 'digested')",
                    [],
                    |row| row.get(0),
                )?;
                Ok(i64_to_u64(count))
            })
            .await
    }

    /// Atomically marks a batch of chat nodes as `digested` or `skipped` in one transaction.
    pub async fn mark_nodes_dream_state(
        &self,
        node_ids: Vec<String>,
        state: DreamState,
    ) -> StorageResult<usize> {
        if node_ids.is_empty() {
            return Ok(0);
        }
        self.db
            .write_tx(move |tx| {
                let mut stmt =
                    tx.prepare("UPDATE chat_nodes SET dream_state = ?2 WHERE id = ?1")?;
                let mut total = 0usize;
                for nid in node_ids {
                    total += stmt.execute(params![nid, state.as_str()])?;
                }
                Ok(total)
            })
            .await
    }
}

// ---------------------------------------------------------------------------
// Internal SQLite Helpers
// ---------------------------------------------------------------------------

fn is_temporary(conn: &Connection, chat_id: &str) -> StorageResult<bool> {
    Ok(conn.query_row("SELECT temporary FROM chats WHERE id = ?1", [chat_id], |row| row.get(0))?)
}

fn fetch_chat_tx(conn: &Connection, chat_id: &str) -> StorageResult<Chat> {
    conn.query_row(
        "SELECT id, project_id, title, title_locked, pinned, archived,
                active_branch_id, active_leaf_node_id, memory_snapshot_version,
                memory_snapshot_json, reasoning_effort, execution_tier,
                created_at_ms, updated_at_ms, last_message_at_ms,
                starred, do_not_remember, external_source, external_id, metadata_json, temporary, reference_memory
         FROM chats WHERE id = ?1",
        params![chat_id],
        row_to_chat,
    )
    .optional()?
    .ok_or_else(|| StorageError::NotFound {
        entity: "chat",
        id: chat_id.to_string(),
    })
}

fn fetch_visible_node_tx(
    conn: &Connection,
    chat_id: &str,
    node_id: &str,
) -> StorageResult<ChatNode> {
    let node = conn.query_row(
        "SELECT id, chat_id, parent_id, branch_id, branch_role, visibility,
                revert_group_id, dream_state, depth, seq, role,
                content_text, preview_text, reasoning_text,
                attachments_json, annotations_json, reactions_json,
                tool_calls_json, usage_json, metadata_json, created_at_ms
         FROM chat_nodes WHERE id = ?1 AND chat_id = ?2",
        params![node_id, chat_id],
        row_to_chat_node_sql,
    )
    .optional()?
    .transpose()?
    .ok_or_else(|| StorageError::NotFound {
        entity: "chat_node",
        id: node_id.to_string(),
    })?;
    if node.visibility != NodeVisibility::Visible {
        return Err(StorageError::Conflict {
            entity: "chat_node",
            id: node_id.to_owned(),
            reason: "node is already reverted".into(),
        });
    }
    Ok(node)
}

fn next_chat_seq(conn: &Connection, chat_id: &str) -> StorageResult<u64> {
    let max_seq: Option<i64> = conn
        .query_row(
            "SELECT MAX(seq) FROM chat_nodes WHERE chat_id = ?1",
            params![chat_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(max_seq.map(i64_to_u64).unwrap_or(0).saturating_add(1))
}

struct ForkNode {
    old_id: String,
    old_parent_id: Option<String>,
    depth: u32,
    role: ChatRole,
    content_text: String,
    preview_text: String,
    reasoning_text: Option<String>,
    attachments_json: String,
    annotations_json: String,
    reactions_json: String,
    tool_calls_json: String,
    usage_json: Option<String>,
    metadata_json: String,
    created_at_ms: i64,
}

struct ForkOpenUiDoc {
    old_doc_id: String,
    owner_kind: String,
    old_node_id: Option<String>,
    title: String,
    surface: String,
    library_id: String,
    library_version: String,
    source_text: String,
    state_json: String,
    saved_queries_json: String,
}

struct ForkSnapshot {
    source: Chat,
    nodes: Vec<ForkNode>,
    docs: Vec<ForkOpenUiDoc>,
}

fn fork_title(source: &Chat) -> String {
    let base = source.title.trim();
    if base.is_empty() {
        if source.temporary {
            "临时聊天（分叉）".to_owned()
        } else {
            format!("{}（分叉）", titles::EMPTY)
        }
    } else {
        format!("{base}（分叉）")
    }
}

fn load_fork_snapshot_tx(
    conn: &Connection,
    source_chat_id: &str,
    temporary: bool,
) -> StorageResult<ForkSnapshot> {
    let source = fetch_chat_tx(conn, source_chat_id)?;
    let mut nodes = Vec::new();
    let mut lineage_ids = HashSet::new();
    if let Some(ref leaf_id) = source.active_leaf_node_id {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE lineage(id, parent_id, depth) AS (
                SELECT n.id, n.parent_id, n.depth
                FROM chat_nodes n
                WHERE n.id = ?1 AND n.chat_id = ?2 AND n.visibility = 'visible'
                UNION ALL
                SELECT p.id, p.parent_id, p.depth
                FROM chat_nodes p
                JOIN lineage c ON p.id = c.parent_id AND p.depth + 1 = c.depth
                WHERE p.chat_id = ?2 AND p.visibility = 'visible'
             )
             SELECT n.id, n.parent_id, n.depth, n.role,
                    n.content_text, n.preview_text, n.reasoning_text,
                    n.attachments_json, n.annotations_json, n.reactions_json,
                    n.tool_calls_json, n.usage_json, n.metadata_json, n.created_at_ms
             FROM lineage l
             JOIN chat_nodes n ON n.id = l.id
             ORDER BY n.depth ASC, n.seq ASC",
        )?;
        let rows = stmt.query_map(params![leaf_id, source.id], |row| {
            let role_str: String = row.get(3)?;
            Ok(ForkNode {
                old_id: row.get(0)?,
                old_parent_id: row.get(1)?,
                depth: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                role: ChatRole::parse(&role_str).unwrap_or(ChatRole::User),
                content_text: row.get(4)?,
                preview_text: row.get(5)?,
                reasoning_text: if temporary { None } else { row.get(6)? },
                attachments_json: row.get(7)?,
                annotations_json: row.get(8)?,
                reactions_json: row.get(9)?,
                tool_calls_json: row.get(10)?,
                usage_json: row.get(11)?,
                metadata_json: row.get(12)?,
                created_at_ms: row.get(13)?,
            })
        })?;
        for row in rows {
            let node = row?;
            lineage_ids.insert(node.old_id.clone());
            nodes.push(node);
        }
    }

    let mut docs = Vec::new();
    let mut doc_stmt = conn.prepare(
        "SELECT doc_id, owner_kind, node_id, branch_id, title, surface,
                library_id, library_version, source_text, state_json, saved_queries_json
         FROM openui_documents
         WHERE chat_id = ?1
           AND archived = 0
         ORDER BY created_at_ms ASC, doc_id ASC",
    )?;
    let doc_rows = doc_stmt.query_map(params![source.id], |row| {
        Ok((
            ForkOpenUiDoc {
                old_doc_id: row.get(0)?,
                owner_kind: row.get(1)?,
                old_node_id: row.get(2)?,
                title: row.get(4)?,
                surface: row.get(5)?,
                library_id: row.get(6)?,
                library_version: row.get(7)?,
                source_text: row.get(8)?,
                state_json: row.get(9)?,
                saved_queries_json: row.get(10)?,
            },
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in doc_rows {
        let (doc, doc_branch_id) = row?;
        let keep = match doc.old_node_id.as_deref() {
            // Inline node docs belong to the active lineage even if created on an ancestor branch.
            Some(nid) => lineage_ids.contains(nid),
            None => {
                doc_branch_id.is_none()
                    || doc_branch_id.as_deref() == Some(source.active_branch_id.as_str())
            }
        };
        if keep {
            docs.push(doc);
        }
    }

    Ok(ForkSnapshot {
        source,
        nodes,
        docs,
    })
}

fn write_fork_snapshot_tx(
    tx: &rusqlite::Transaction<'_>,
    snapshot: ForkSnapshot,
    new_chat_id: String,
    new_branch_id: String,
    new_doc_ids: Vec<String>,
    now: u64,
    temporary: bool,
) -> StorageResult<Chat> {
    let source = snapshot.source;
    let project_id = if temporary {
        None
    } else {
        source.project_id.clone()
    };
    let do_not_remember = temporary || source.do_not_remember;
    let (memory_snapshot_version, memory_snapshot_json) =
        if !temporary && source.reference_memory && !source.do_not_remember {
            (
                source.memory_snapshot_version,
                source.memory_snapshot_json.clone(),
            )
        } else {
            (0, None)
        };
    let title = fork_title(&source);
    let metadata_json = serde_json::to_string(&source.metadata)?;
    let now_i64 = u64_to_i64(now);

    let mut id_map = HashMap::with_capacity(snapshot.nodes.len());
    for node in &snapshot.nodes {
        id_map.insert(node.old_id.clone(), new_id("node"));
    }
    let active_leaf_node_id = source
        .active_leaf_node_id
        .as_deref()
        .and_then(|old| id_map.get(old))
        .cloned();

    // Insert chat row first (clearing external_source/external_id to avoid idx_chats_external_ref).
    tx.execute(
        "INSERT INTO chats (
            id, project_id, title, title_locked, pinned, archived,
            active_branch_id, active_leaf_node_id, memory_snapshot_version,
            memory_snapshot_json, reasoning_effort, execution_tier,
            created_at_ms, updated_at_ms, last_message_at_ms,
            starred, do_not_remember, external_source, external_id, metadata_json, temporary, reference_memory
         ) VALUES (
            ?1, ?2, ?3, ?4, 0, 0,
            ?5, NULL, ?6,
            ?7, ?8, ?9,
            ?10, ?10, ?10,
            0, ?11, NULL, NULL, ?12, ?13, ?14
         )",
        params![
            new_chat_id,
            project_id,
            title,
            i64::from(source.title_locked),
            new_branch_id,
            u64_to_i64(memory_snapshot_version),
            memory_snapshot_json,
            source.reasoning_effort.map(|e| e.as_str()),
            execution_tier_to_str(source.execution_tier),
            now_i64,
            i64::from(do_not_remember),
            metadata_json,
            temporary,
            source.reference_memory,
        ],
    )?;

    // Copy lineage nodes with dream_state='skipped', external_id=NULL, skipping chat_turns.
    for (idx, node) in snapshot.nodes.iter().enumerate() {
        let new_node_id = id_map
            .get(&node.old_id)
            .cloned()
            .ok_or_else(|| StorageError::InvalidArgument("fork node remap missing".into()))?;
        let new_parent_id = node
            .old_parent_id
            .as_deref()
            .and_then(|old| id_map.get(old))
            .map(String::as_str);
        let seq = u64_to_i64((idx as u64).saturating_add(1));
        tx.execute(
            "INSERT INTO chat_nodes (
                id, chat_id, parent_id, branch_id, branch_role, visibility,
                revert_group_id, dream_state, depth, seq, role,
                content_text, preview_text, reasoning_text,
                attachments_json, annotations_json, reactions_json,
                tool_calls_json, usage_json, metadata_json, created_at_ms, external_id
             ) VALUES (
                ?1, ?2, ?3, ?4, 'active', 'visible',
                NULL, 'skipped', ?5, ?6, ?7,
                ?8, ?9, ?10,
                ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, NULL
             )",
            params![
                new_node_id,
                new_chat_id,
                new_parent_id,
                new_branch_id,
                i64::from(node.depth),
                seq,
                node.role.as_str(),
                node.content_text,
                node.preview_text,
                node.reasoning_text,
                node.attachments_json,
                node.annotations_json,
                node.reactions_json,
                node.tool_calls_json,
                node.usage_json,
                node.metadata_json,
                node.created_at_ms,
            ],
        )?;

        if !temporary {
            if matches!(node.role, ChatRole::User | ChatRole::Assistant) {
                let metadata: serde_json::Value =
                    serde_json::from_str(&node.metadata_json).unwrap_or_default();
                let stripped = openo1_protocol::strip_timeline_notes(&node.content_text, &metadata);
                let clean_text = openo1_openui::strip_protocol_markers(&stripped);
                upsert_fts_document(
                    tx,
                    RecallEntityKind::ChatNode.as_str(),
                    &new_node_id,
                    &new_chat_id,
                    node.role.as_str(),
                    &node.preview_text,
                    &clean_text,
                )?;
            }
            if node.attachments_json.trim() != "[]"
                && let Ok(attachments) = serde_json::from_str::<Vec<openo1_protocol::ContentItem>>(
                    &node.attachments_json,
                )
            {
                for item in &attachments {
                    if let Some(aid) = item.artifact_id()
                        && aid.starts_with("art_")
                    {
                        super::library::upsert_artifact_ref_tx(
                            tx,
                            aid,
                            "chat_node",
                            &new_node_id,
                            now,
                        )?;
                    }
                }
            }
        }
    }

    if active_leaf_node_id.is_some() {
        tx.execute(
            "UPDATE chats SET active_leaf_node_id = ?2 WHERE id = ?1",
            params![new_chat_id, active_leaf_node_id],
        )?;
    }

    // Clone matching OpenUI documents (and persistent `artifact_refs` with owner_kind='openui_document').
    for (doc, new_doc_id) in snapshot.docs.into_iter().zip(new_doc_ids) {
        let new_node_id = doc
            .old_node_id
            .as_deref()
            .and_then(|old| id_map.get(old))
            .map(String::as_str);
        tx.execute(
            "INSERT INTO openui_documents (
                doc_id, owner_kind, chat_id, branch_id, node_id, work_id,
                title, surface, library_id, library_version,
                source_text, state_json, saved_queries_json,
                revision, source_revision, state_revision, archived, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, 1, 1, 0, ?13, ?13)",
            params![
                new_doc_id,
                doc.owner_kind,
                new_chat_id,
                new_branch_id,
                new_node_id,
                doc.title,
                doc.surface,
                doc.library_id,
                doc.library_version,
                doc.source_text,
                doc.state_json,
                doc.saved_queries_json,
                now_i64,
            ],
        )?;
        if !temporary {
            tx.execute(
                "INSERT OR IGNORE INTO artifact_refs (artifact_id, owner_kind, owner_id, created_at_ms)
                 SELECT artifact_id, 'openui_document', ?2, ?3
                 FROM artifact_refs
                 WHERE owner_kind = 'openui_document' AND owner_id = ?1",
                params![doc.old_doc_id, new_doc_id, now_i64],
            )?;
        }
    }

    let chat = Chat {
        id: new_chat_id,
        project_id,
        title,
        title_locked: source.title_locked,
        pinned: false,
        archived: false,
        starred: false,
        do_not_remember,
        temporary,
        reference_memory: source.reference_memory,
        active_branch_id: new_branch_id,
        active_leaf_node_id,
        memory_snapshot_version,
        memory_snapshot_json,
        reasoning_effort: source.reasoning_effort,
        execution_tier: source.execution_tier,
        external_source: None,
        external_id: None,
        metadata: source.metadata,
        created_at_ms: now,
        updated_at_ms: now,
        last_message_at_ms: now,
    };
    Ok(chat)
}

pub(super) fn resolve_lineage_leaf(
    conn: &Connection,
    chat_id: &str,
    branch_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let chat = fetch_chat_tx(conn, chat_id)?;
    let requested_branch = branch_id.unwrap_or(&chat.active_branch_id);

    if requested_branch == chat.active_branch_id
        && let Some(ref leaf) = chat.active_leaf_node_id
    {
        let visible: bool = conn
            .query_row(
                "SELECT 1 FROM chat_nodes WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'",
                params![leaf, chat_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if visible {
            return Ok(Some(leaf.clone()));
        }
    }

    let leaf: Option<String> = conn
        .query_row(
            "SELECT id FROM chat_nodes
             WHERE chat_id = ?1 AND branch_id = ?2 AND visibility = 'visible'
             ORDER BY depth DESC, seq DESC
             LIMIT 1",
            params![chat_id, requested_branch],
            |row| row.get(0),
        )
        .optional()?;
    Ok(leaf)
}

fn collect_descendant_ids_tx(
    conn: &Connection,
    chat_id: &str,
    root_node_id: &str,
    visible_only: bool,
) -> StorageResult<Vec<String>> {
    let sql = if visible_only {
        "WITH RECURSIVE sub AS (
            SELECT id FROM chat_nodes
            WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'
            UNION ALL
            SELECT c.id FROM chat_nodes c
            JOIN sub s ON c.parent_id = s.id
            WHERE c.chat_id = ?2 AND c.visibility = 'visible'
         )
         SELECT id FROM sub"
    } else {
        "WITH RECURSIVE sub AS (
            SELECT id FROM chat_nodes
            WHERE id = ?1 AND chat_id = ?2
            UNION ALL
            SELECT c.id FROM chat_nodes c
            JOIN sub s ON c.parent_id = s.id
            WHERE c.chat_id = ?2
         )
         SELECT id FROM sub"
    };
    let mut stmt = conn.prepare(sql)?;
    let ids = stmt
        .query_map(params![root_node_id, chat_id], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(ids)
}

fn collect_side_effects_tx(
    conn: &Connection,
    chat_id: &str,
    affected_ids: &[String],
) -> StorageResult<ChatMutationSideEffects> {
    let affected_set: HashSet<&str> = affected_ids.iter().map(String::as_str).collect();
    let mut linked_work_ids = Vec::new();
    let mut linked_active_work_ids = Vec::new();

    {
        let mut stmt = conn.prepare(
            "SELECT id, parent_node_id, status
             FROM works
             WHERE parent_chat_id = ?1 AND parent_node_id IS NOT NULL",
        )?;
        let mut rows = stmt.query(params![chat_id])?;
        while let Some(row) = rows.next()? {
            let wid: String = row.get(0)?;
            let pnode: String = row.get(1)?;
            let status: String = row.get(2)?;
            if affected_set.contains(pnode.as_str()) {
                linked_work_ids.push(wid.clone());
                if matches!(
                    status.as_str(),
                    "queued" | "running" | "paused" | "waiting_approval"
                ) {
                    linked_active_work_ids.push(wid);
                }
            }
        }
    }

    let mut linked_la2_memory_ids = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, source_node_range
             FROM memories
             WHERE status = 'active' AND layer = 'L-A2' AND source_chat_id = ?1",
        )?;
        let mut rows = stmt.query(params![chat_id])?;
        while let Some(row) = rows.next()? {
            let mid: String = row.get(0)?;
            let range_opt: Option<String> = row.get(1)?;
            if let Some(range) = range_opt
                && affected_ids.iter().any(|nid| range.contains(nid.as_str()))
            {
                linked_la2_memory_ids.push(mid);
            }
        }
    }

    Ok(ChatMutationSideEffects {
        affected_node_ids: affected_ids.to_vec(),
        linked_work_ids,
        linked_active_work_ids,
        linked_la2_memory_ids,
    })
}

fn json_array_len(json_str: &str) -> u32 {
    if json_str.trim() == "[]" {
        return 0;
    }
    serde_json::from_str::<Vec<serde_json::Value>>(json_str)
        .map(|v| u32::try_from(v.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

fn row_to_chat(row: &Row<'_>) -> rusqlite::Result<Chat> {
    let effort_str: Option<String> = row.get(10)?;
    let tier_str: String = row.get(11)?;
    let metadata_json: String = row.get(19)?;
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_json).unwrap_or_else(|_| serde_json::json!({}));
    Ok(Chat {
        id: row.get(0)?,
        project_id: row.get(1)?,
        title: row.get(2)?,
        title_locked: row.get::<_, i64>(3)? != 0,
        pinned: row.get::<_, i64>(4)? != 0,
        archived: row.get::<_, i64>(5)? != 0,
        starred: row.get::<_, i64>(15)? != 0,
        do_not_remember: row.get::<_, i64>(16)? != 0,
        temporary: row.get(20)?,
        reference_memory: row.get(21)?,
        active_branch_id: row.get(6)?,
        active_leaf_node_id: row.get(7)?,
        memory_snapshot_version: i64_to_u64(row.get(8)?),
        memory_snapshot_json: row.get(9)?,
        reasoning_effort: parse_reasoning_effort(effort_str),
        execution_tier: parse_execution_tier(&tier_str),
        external_source: row.get(17)?,
        external_id: row.get(18)?,
        metadata,
        created_at_ms: i64_to_u64(row.get(12)?),
        updated_at_ms: i64_to_u64(row.get(13)?),
        last_message_at_ms: i64_to_u64(row.get(14)?),
    })
}

pub(crate) fn row_to_chat_node_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<ChatNode>> {
    let id: String = row.get(0)?;
    let chat_id: String = row.get(1)?;
    let parent_id: Option<String> = row.get(2)?;
    let branch_id: String = row.get(3)?;
    let branch_role = BranchRole::parse(&row.get::<_, String>(4)?);
    let visibility = NodeVisibility::parse(&row.get::<_, String>(5)?);
    let revert_group_id: Option<String> = row.get(6)?;
    let dream_state = DreamState::parse(&row.get::<_, String>(7)?);
    let depth = u32::try_from(row.get::<_, i64>(8)?).unwrap_or(0);
    let seq = i64_to_u64(row.get(9)?);
    let role = ChatRole::parse(&row.get::<_, String>(10)?).unwrap_or(ChatRole::User);
    let content_text: String = row.get(11)?;
    let preview_text: String = row.get(12)?;
    let reasoning_text: Option<String> = row.get(13)?;
    let attachments_json: String = row.get(14)?;
    let annotations_json: String = row.get(15)?;
    let reactions_json: String = row.get(16)?;
    let tool_calls_json: String = row.get(17)?;
    let usage_json: Option<String> = row.get(18)?;
    let metadata_json: String = row.get(19)?;
    let created_at_ms = i64_to_u64(row.get(20)?);

    let parse = (|| -> StorageResult<ChatNode> {
        let attachments = serde_json::from_str(&attachments_json)?;
        let annotations = serde_json::from_str(&annotations_json)?;
        let reactions = serde_json::from_str(&reactions_json)?;
        let tool_calls = serde_json::from_str(&tool_calls_json)?;
        let usage = usage_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let metadata = serde_json::from_str(&metadata_json)?;
        Ok(ChatNode {
            id,
            chat_id,
            parent_id,
            branch_id,
            branch_role,
            visibility,
            revert_group_id,
            dream_state,
            depth,
            seq,
            role,
            content_text,
            preview_text,
            reasoning_text: reasoning_text.filter(|text| !text.trim().is_empty()),
            attachments,
            annotations,
            reactions,
            tool_calls,
            usage,
            metadata,
            created_at_ms,
        })
    })();

    Ok(parse)
}

#[cfg(test)]
mod chat_window_tests {
    use super::*;
    use crate::Storage;

    async fn make_chat_with_nodes(
        count: usize,
    ) -> (tempfile::TempDir, Storage, String, Vec<String>) {
        let temp = tempfile::tempdir().expect("create temporary storage directory");
        let storage = Storage::open_in_dir(temp.path()).expect("open temporary storage");
        let chat = storage
            .chats()
            .create_chat(CreateChat {
                id: Some("window-test-chat".to_string()),
                ..CreateChat::default()
            })
            .await
            .expect("create test chat");

        let mut ids = Vec::with_capacity(count);
        for index in 0..count {
            let node = storage
                .chats()
                .append_node(AppendChatNode {
                    id: Some(format!("window-node-{index}")),
                    chat_id: chat.id.clone(),
                    parent_id: None,
                    branch_id: None,
                    role: ChatRole::User,
                    content_text: format!("message {index}"),
                    reasoning_text: None,
                    attachments: Vec::new(),
                    annotations: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                    metadata: serde_json::json!({}),
                    dream_state: DreamState::Pending,
                })
                .await
                .expect("append test node");
            ids.push(node.id);
        }
        (temp, storage, chat.id, ids)
    }

    #[tokio::test]
    async fn chat_reasoning_persists_for_normal_chats_and_stays_null_for_temporary_chats() -> StorageResult<()> {
        let (_temp, storage, chat_id, _) = make_chat_with_nodes(0).await;
        let node = storage.chats().append_node(AppendChatNode {
            id: None, chat_id, parent_id: None, branch_id: None, role: ChatRole::Assistant,
            content_text: "answer".into(), reasoning_text: Some("public reasoning".into()),
            attachments: vec![], annotations: vec![], tool_calls: vec![], usage: None,
            metadata: serde_json::json!({}), dream_state: DreamState::Pending,
        }).await?;
        assert_eq!(node.reasoning_text.as_deref(), Some("public reasoning"));
        let loaded = storage.chats().get_node(&node.id).await?.unwrap();
        assert_eq!(loaded, node);
        assert!(serde_json::to_string(&loaded)?.contains("public reasoning"));

        let temp_chat = storage.chats().create_chat(CreateChat {
            temporary: true,
            ..Default::default()
        }).await?;
        let temp_node = storage.chats().append_node(AppendChatNode {
            id: None, chat_id: temp_chat.id, parent_id: None, branch_id: None, role: ChatRole::Assistant,
            content_text: "answer".into(), reasoning_text: Some("ephemeral".into()),
            attachments: vec![], annotations: vec![], tool_calls: vec![], usage: None,
            metadata: serde_json::json!({}), dream_state: DreamState::Skipped,
        }).await?;
        assert!(temp_node.reasoning_text.is_none());
        assert!(storage.chats().get_node(&temp_node.id).await?.is_none());
        let loaded_temp = storage.chats().get_chat_node(&temp_node.chat_id, &temp_node.id).await?.unwrap();
        assert!(loaded_temp.reasoning_text.is_none());
        storage.shutdown().await
    }

    #[tokio::test]
    async fn append_rechecks_branch_and_leaf_before_committing_defaults() -> StorageResult<()> {
        let (_temp, storage, chat_id, _) = make_chat_with_nodes(0).await;
        let repo = storage.chats();
        let chat = repo.get_chat(&chat_id).await?.unwrap();
        let mut input = AppendChatNode {
            id: None, chat_id: chat_id.clone(), parent_id: None,
            branch_id: Some(chat.active_branch_id.clone()), role: ChatRole::User,
            content_text: "first".into(), reasoning_text: None, attachments: vec![],
            annotations: vec![], tool_calls: vec![], usage: None,
            metadata: serde_json::json!({}), dream_state: DreamState::Pending,
        };
        let first = repo.append_at_head(input.clone(), Some(ReasoningEffort::Low)).await?;
        let committed = repo.get_chat(&chat_id).await?.unwrap();
        assert_eq!(committed.active_leaf_node_id.as_ref(), Some(&first.id));
        assert_eq!(committed.execution_tier, chat.execution_tier);
        assert_eq!(committed.reasoning_effort, Some(ReasoningEffort::Low));
        for wrong_branch in [false, true] {
            if wrong_branch {
                input.parent_id = Some(first.id.clone());
                input.branch_id = Some("stale".into());
            }
            assert!(matches!(
                repo.append_at_head(input.clone(), Some(ReasoningEffort::High)).await,
                Err(StorageError::Conflict { entity: "chat_branch", .. })
            ));
            assert_eq!(repo.get_chat(&chat_id).await?.unwrap(), committed);
            assert_eq!(repo.get_chat_outline(&chat_id, None).await?.len(), 1);
        }
        input.branch_id = Some(first.branch_id);
        input.role = ChatRole::Assistant;
        let reply = repo.append_at_head(input, None).await?;
        assert_eq!(reply.parent_id.as_ref(), Some(&first.id));
        assert_eq!(repo.get_chat(&chat_id).await?.unwrap().execution_tier, committed.execution_tier);
        storage.shutdown().await
    }

    #[tokio::test]
    async fn reverted_ancestors_stay_hidden_until_restored_in_order() -> StorageResult<()> {
        let (_temp, storage, chat_id, ids) = make_chat_with_nodes(3).await;
        let repo = storage.chats();
        let child = repo.revert_node(&chat_id, &ids[1]).await?;
        let root = repo.revert_node(&chat_id, &ids[0]).await?;
        assert!(matches!(repo.branch_from_node(&chat_id, &ids[1], ChatRole::User,
            "bad".into(), vec![], vec![]).await, Err(StorageError::Conflict { .. })));
        assert!(matches!(repo.edit_node(&chat_id, &ids[2], "bad".into(), None, None).await,
            Err(StorageError::Conflict { .. })));
        assert!(matches!(repo.undo_revert(&chat_id, &child.revert_group_id).await,
            Err(StorageError::Conflict { .. })));
        assert!(repo.get_chat_tree(&chat_id, true).await?.active_leaf_node_id.is_none());
        assert!(repo.get_chat_outline(&chat_id, None).await?.is_empty());
        assert_eq!(repo.undo_revert(&chat_id, &root.revert_group_id).await?, 1);
        assert_eq!(repo.undo_revert(&chat_id, &child.revert_group_id).await?, 2);
        let nodes = repo.get_chat_nodes_window(&chat_id, None, None, None, 30).await?;
        assert_eq!(nodes.nodes.into_iter().map(|n| n.id).collect::<Vec<_>>(), ids);
        storage.shutdown().await
    }

    #[tokio::test]
    async fn bounded_chat_window_selection_preserves_cursor_and_visibility_semantics() {
        let (_temp, storage, chat_id, ids) = make_chat_with_nodes(7).await;
        assert!(matches!(storage.chats()
            .get_chat_nodes_window(&chat_id, None, Some(1), Some(0), 30).await,
            Err(StorageError::InvalidArgument(_))));

        let tail = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, None, None, 3)
            .await
            .expect("fetch tail window");
        assert_eq!(
            tail.nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ids[4..].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(tail.total_in_lineage, 7);
        assert!(tail.has_more_before);
        assert!(!tail.has_more_after);

        let before = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, Some(5), None, 2)
            .await
            .expect("fetch window before cursor");
        assert_eq!(
            before
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ids[3..5].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(before.total_in_lineage, 7);
        assert!(before.has_more_before);
        assert!(before.has_more_after);

        let after = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, None, Some(2), 2)
            .await
            .expect("fetch window after cursor");
        assert_eq!(
            after
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ids[3..5].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(after.total_in_lineage, 7);
        assert!(after.has_more_before);
        assert!(after.has_more_after);

        let no_before = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, Some(0), None, 2)
            .await
            .expect("fetch empty before window");
        assert!(no_before.nodes.is_empty());
        assert!(!no_before.has_more_before);
        assert!(no_before.has_more_after);

        let no_after = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, None, Some(10), 2)
            .await
            .expect("fetch empty after window");
        assert!(no_after.nodes.is_empty());
        assert!(no_after.has_more_before);
        assert!(!no_after.has_more_after);

        // Equal-depth entries are not produced by normal writes, but the previous SQL ordering
        // also used seq as a tiebreaker. Keep that ordering stable if imported data has ties.
        let tied_ids = ids.clone();
        storage
            .db()
            .write_tx(move |tx| {
                for id in &tied_ids[3..6] {
                    tx.execute("UPDATE chat_nodes SET depth = 2 WHERE id = ?1", params![id])?;
                }
                Ok(())
            })
            .await
            .expect("create equal-depth lineage entries");

        let tied_before = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, Some(4), None, 2)
            .await
            .expect("fetch equal-depth window before cursor");
        assert_eq!(
            tied_before
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ids[4..6].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(tied_before.has_more_before);
        assert!(tied_before.has_more_after);

        let tied_after = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, None, Some(1), 2)
            .await
            .expect("fetch equal-depth window after cursor");
        assert_eq!(
            tied_after
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ids[2..4].iter().map(String::as_str).collect::<Vec<_>>()
        );

        let hidden_id = ids[3].clone();
        storage
            .db()
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE chat_nodes SET visibility = 'reverted' WHERE id = ?1",
                    params![hidden_id],
                )?;
                Ok(())
            })
            .await
            .expect("hide lineage ancestor");

        let visible_segment = storage
            .chats()
            .get_chat_nodes_window(&chat_id, None, None, None, 10)
            .await
            .expect("fetch visible lineage segment");
        assert_eq!(
            visible_segment
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ids[4..].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(visible_segment.total_in_lineage, 3);
        assert!(!visible_segment.has_more_before);
        assert!(!visible_segment.has_more_after);

        storage.shutdown().await.expect("shutdown test storage");
    }

    #[tokio::test]
    async fn persistent_fork_clones_lineage_openui_and_refs_without_turns_or_dream() {
        use crate::repo::openui::{OpenUiOwnerKind, OpenUiSurface, UpsertOpenUiDocument};

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = Storage::open(crate::StorageConfig::in_dir(temp.path())).expect("open");
        let project = storage
            .projects()
            .create_project(crate::CreateProject {
                id: None,
                name: "Fork Project".into(),
                project_kind: Some(crate::ProjectKind::Chat),
                instructions: String::new(),
                description: String::new(),
                workspace_mode: crate::WorkspaceMode::None,
                workspace_path: None,
                permission_tier: Some(openo1_protocol::PermissionTier::Restricted),
                capability_policy: None,
                pinned: false,
            })
            .await
            .expect("project");
        let source = storage
            .chats()
            .create_chat(CreateChat {
                project_id: Some(project.id.clone()),
                title: Some("Original Chat".into()),
                external_source: Some("openai".into()),
                external_id: Some("ext-123".into()),
                ..Default::default()
            })
            .await
            .expect("chat");

        let (blob, _) = storage
            .settings()
            .put_artifact_bytes(
                b"hello fork".to_vec(),
                crate::PutArtifactMeta {
                    kind: "text".into(),
                    mime_type: "text/plain".into(),
                    original_name: Some("note.txt".into()),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await
            .expect("artifact");

        let (n1, _) = storage
            .chats()
            .append_at_head_with_title_and_turn(
                AppendChatNode {
                    id: None,
                    chat_id: source.id.clone(),
                    parent_id: None,
                    branch_id: Some(source.active_branch_id.clone()),
                    role: ChatRole::User,
                    content_text: "unique-fork-token question".into(),
                    reasoning_text: None,
                    attachments: vec![openo1_protocol::ContentItem::FileArtifact {
                        artifact_id: blob.artifact_id.clone(),
                        mime_type: "text/plain".into(),
                        name: Some("note.txt".into()),
                        byte_len: Some(10),
                    }],
                    annotations: Vec::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                    metadata: serde_json::json!({}),
                    dream_state: DreamState::Pending,
                },
                None,
                "turn_src_1".into(),
            )
            .await
            .expect("append n1");
        let n2 = storage
            .chats()
            .append_node(AppendChatNode {
                id: None,
                chat_id: source.id.clone(),
                parent_id: Some(n1.id.clone()),
                branch_id: Some(source.active_branch_id.clone()),
                role: ChatRole::Assistant,
                content_text: "unique-fork-token answer".into(),
                reasoning_text: Some("private thought".into()),
                attachments: Vec::new(),
                annotations: Vec::new(),
                tool_calls: Vec::new(),
                usage: None,
                metadata: serde_json::json!({}),
                dream_state: DreamState::Pending,
            })
            .await
            .expect("append n2");

        // Active-branch inline doc + ancestor-branch inline doc on active lineage
        // + canvas doc (referencing blob) + inactive-branch doc (must NOT copy).
        let ancestor_doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: None,
                owner_kind: OpenUiOwnerKind::ChatNode,
                chat_id: Some(source.id.clone()),
                branch_id: Some("br_ancestor".into()),
                node_id: Some(n1.id.clone()),
                work_id: None,
                title: "Ancestor Inline".into(),
                surface: OpenUiSurface::Inline,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"ancestor\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await
            .expect("ancestor inline doc");
        let inline_doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: None,
                owner_kind: OpenUiOwnerKind::ChatNode,
                chat_id: Some(source.id.clone()),
                branch_id: Some(source.active_branch_id.clone()),
                node_id: Some(n2.id.clone()),
                work_id: None,
                title: "Inline Card".into(),
                surface: OpenUiSurface::Inline,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: format!("root = Text(\"{}\")", blob.artifact_id),
                state_json: Some(r#"{"k":1}"#.into()),
                saved_queries_json: None,
            })
            .await
            .expect("inline doc");
        let canvas_doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: None,
                owner_kind: OpenUiOwnerKind::ChatCanvas,
                chat_id: Some(source.id.clone()),
                branch_id: Some(source.active_branch_id.clone()),
                node_id: None,
                work_id: None,
                title: "Canvas Doc".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: format!("root = Text(\"{}\")", blob.artifact_id),
                state_json: None,
                saved_queries_json: None,
            })
            .await
            .expect("canvas doc");
        let _other_branch_doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: None,
                owner_kind: OpenUiOwnerKind::ChatNode,
                chat_id: Some(source.id.clone()),
                branch_id: Some("br_other".into()),
                node_id: Some("node_other".into()),
                work_id: None,
                title: "Other Branch".into(),
                surface: OpenUiSurface::Inline,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"skip\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await
            .expect("other doc");

        let forked = storage.chats().fork_chat(&source.id).await.expect("fork");
        assert_ne!(forked.id, source.id);
        assert_ne!(forked.active_branch_id, source.active_branch_id);
        assert_eq!(forked.project_id.as_deref(), Some(project.id.as_str()));
        assert!(forked.external_source.is_none());
        assert!(forked.external_id.is_none());
        assert!(!forked.temporary);
        assert!(forked.active_leaf_node_id.is_some());

        let forked_win = storage
            .chats()
            .get_chat_nodes_window(&forked.id, None, None, None, 10)
            .await
            .expect("forked nodes");
        assert_eq!(forked_win.nodes.len(), 2);
        let fn1 = &forked_win.nodes[0];
        let fn2 = &forked_win.nodes[1];
        assert_ne!(fn1.id, n1.id);
        assert_ne!(fn2.id, n2.id);
        assert_eq!(fn1.parent_id, None);
        assert_eq!(fn2.parent_id.as_deref(), Some(fn1.id.as_str()));
        assert_eq!(fn1.branch_id, forked.active_branch_id);
        assert_eq!(fn2.branch_id, forked.active_branch_id);
        assert_eq!(forked.active_leaf_node_id.as_deref(), Some(fn2.id.as_str()));
        assert_eq!(fn1.dream_state, DreamState::Skipped);
        assert_eq!(fn2.dream_state, DreamState::Skipped);
        assert_eq!(fn2.reasoning_text.as_deref(), Some("private thought"));

        let forked_docs = storage
            .openui()
            .list_for_chat(&forked.id, None)
            .await
            .expect("forked docs");
        assert_eq!(forked_docs.len(), 3);
        let cloned_ancestor = forked_docs
            .iter()
            .find(|d| d.title == "Ancestor Inline")
            .expect("cloned ancestor inline");
        assert_ne!(cloned_ancestor.doc_id, ancestor_doc.doc_id);
        assert_eq!(cloned_ancestor.branch_id.as_deref(), Some(forked.active_branch_id.as_str()));
        assert_eq!(cloned_ancestor.node_id.as_deref(), Some(fn1.id.as_str()));
        let cloned_inline = forked_docs
            .iter()
            .find(|d| d.title == "Inline Card")
            .expect("cloned inline");
        let cloned_canvas = forked_docs
            .iter()
            .find(|d| d.title == "Canvas Doc")
            .expect("cloned canvas");
        assert_ne!(cloned_inline.doc_id, inline_doc.doc_id);
        assert_ne!(cloned_canvas.doc_id, canvas_doc.doc_id);
        assert_eq!(cloned_inline.branch_id.as_deref(), Some(forked.active_branch_id.as_str()));
        assert_eq!(cloned_inline.node_id.as_deref(), Some(fn2.id.as_str()));
        assert_eq!(cloned_inline.state_json, r#"{"k":1}"#);
        assert_eq!(cloned_canvas.branch_id.as_deref(), Some(forked.active_branch_id.as_str()));
        assert_eq!(cloned_canvas.node_id, None);

        let fid = forked.id.clone();
        let fn1_id = fn1.id.clone();
        let fn2_id = fn2.id.clone();
        let ci_id = cloned_inline.doc_id.clone();
        let cc_id = cloned_canvas.doc_id.clone();
        let aid = blob.artifact_id.clone();
        storage
            .db()
            .read_interactive(move |conn| {
                let turns: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chat_turns WHERE chat_id = ?1",
                    [&fid],
                    |r| r.get(0),
                )?;
                assert_eq!(turns, 0, "fork must skip chat_turns");
                let dream_q: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chat_project_dream_progress WHERE node_id IN (?1, ?2)",
                    params![fn1_id, fn2_id],
                    |r| r.get(0),
                )?;
                assert_eq!(dream_q, 0, "fork must not enqueue project dream progress");
                let fts_hits: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM search_fts WHERE scope_id = ?1 AND entity_kind = 'chat_node'",
                    [&fid],
                    |r| r.get(0),
                )?;
                assert_eq!(fts_hits, 2, "fork must populate search_fts for copied nodes");
                let node_refs: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM artifact_refs WHERE artifact_id = ?1 AND owner_kind = 'chat_node' AND owner_id = ?2",
                    params![aid, fn1_id],
                    |r| r.get(0),
                )?;
                assert_eq!(node_refs, 1, "fork must retain chat_node artifact_refs");
                let doc_refs: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM artifact_refs WHERE artifact_id = ?1 AND owner_kind = 'openui_document' AND owner_id IN (?2, ?3)",
                    params![aid, ci_id, cc_id],
                    |r| r.get(0),
                )?;
                assert_eq!(doc_refs, 2, "fork must clone openui_document artifact_refs");
                Ok(())
            })
            .await
            .expect("verify persistent fork invariants");

        storage.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn temporary_fork_stays_isolated_in_memory_with_openui_docs() {
        use crate::repo::openui::{OpenUiOwnerKind, OpenUiSurface, UpsertOpenUiDocument};

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = Storage::open(crate::StorageConfig::in_dir(temp.path())).expect("open");
        let source = storage
            .chats()
            .create_chat(CreateChat {
                temporary: true,
                title: Some("Tmp".into()),
                ..Default::default()
            })
            .await
            .expect("temp chat");
        let n1 = storage
            .chats()
            .append_node(AppendChatNode {
                id: None,
                chat_id: source.id.clone(),
                parent_id: None,
                branch_id: Some(source.active_branch_id.clone()),
                role: ChatRole::User,
                content_text: "ephemeral secret".into(),
                reasoning_text: Some("never persisted".into()),
                attachments: Vec::new(),
                annotations: Vec::new(),
                tool_calls: Vec::new(),
                usage: None,
                metadata: serde_json::json!({}),
                dream_state: DreamState::Pending,
            })
            .await
            .expect("append");
        let src_doc = storage
            .openui()
            .upsert_document(UpsertOpenUiDocument {
                doc_id: None,
                owner_kind: OpenUiOwnerKind::ChatCanvas,
                chat_id: Some(source.id.clone()),
                branch_id: Some(source.active_branch_id.clone()),
                node_id: None,
                work_id: None,
                title: "Temp Canvas".into(),
                surface: OpenUiSurface::Canvas,
                library_id: "openo1-core".into(),
                library_version: "1.0.0".into(),
                source_text: "root = Text(\"temp\")".into(),
                state_json: None,
                saved_queries_json: None,
            })
            .await
            .expect("temp doc");

        let forked = storage.chats().fork_chat(&source.id).await.expect("temp fork");
        assert!(forked.temporary);
        assert!(forked.id.starts_with("chat_tmp_"));
        assert_ne!(forked.id, source.id);
        assert!(forked.project_id.is_none());
        assert!(forked.do_not_remember);

        let win = storage
            .chats()
            .get_chat_nodes_window(&forked.id, None, None, None, 10)
            .await
            .expect("temp fork nodes");
        assert_eq!(win.nodes.len(), 1);
        assert_ne!(win.nodes[0].id, n1.id);
        assert_eq!(win.nodes[0].content_text, "ephemeral secret");
        assert_eq!(win.nodes[0].dream_state, DreamState::Skipped);
        assert!(win.nodes[0].reasoning_text.is_none());

        let docs = storage
            .openui()
            .list_for_chat(&forked.id, None)
            .await
            .expect("temp fork docs");
        assert_eq!(docs.len(), 1);
        assert_ne!(docs[0].doc_id, src_doc.doc_id);
        let fetched = storage
            .openui()
            .get_document(&docs[0].doc_id, None)
            .await
            .expect("lookup temp doc by id")
            .expect("must resolve in memory");
        assert_eq!(fetched.chat_id.as_deref(), Some(forked.id.as_str()));

        // Verify zero leakage into persistent openo1.db.
        storage
            .db()
            .read_interactive(move |conn| {
                for table in ["chats", "chat_nodes", "openui_documents"] {
                    let count: i64 =
                        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
                    assert_eq!(count, 0, "temporary fork leaked into disk table {table}");
                }
                Ok(())
            })
            .await
            .expect("verify zero disk leakage");

        storage.shutdown().await.expect("shutdown");
    }
}
