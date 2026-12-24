use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use openo1_protocol::OrchestrationProfileKind;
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

/// Repository for L2 `chats` and tree-structured `chat_nodes`.
#[derive(Clone)]
pub struct ChatsRepo {
    db: DbEngine,
}

enum AppendMode {
    ResolveParent,
    AtHead {
        effort: Option<ReasoningEffort>,
        tier: Option<OrchestrationProfileKind>,
    },
}

impl ChatsRepo {
    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    pub async fn create_chat(&self, input: CreateChat) -> StorageResult<Chat> {
        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("chat"));
        let title = input
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "New Chat".to_string());
        let active_branch_id = new_id("br");
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                if let Some(ref pid) = input.project_id {
                    let exists: bool = tx
                        .query_row("SELECT 1 FROM projects WHERE id = ?1", params![pid], |_| {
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
                        starred, do_not_remember, external_source, external_id, metadata_json
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, 0,
                        ?6, NULL, 0,
                        NULL, ?7, ?8,
                        ?9, ?9, ?9,
                        ?10, ?11, ?12, ?13, ?14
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
                        i64::from(input.do_not_remember),
                        input.external_source,
                        input.external_id,
                        metadata_json,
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
                    do_not_remember: input.do_not_remember,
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
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, project_id, title, title_locked, pinned, archived,
                            active_branch_id, active_leaf_node_id, memory_snapshot_version,
                            memory_snapshot_json, reasoning_effort, execution_tier,
                            created_at_ms, updated_at_ms, last_message_at_ms,
                            starred, do_not_remember, external_source, external_id, metadata_json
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
        let project_id = project_id.map(str::to_string);
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.db
            .read_interactive(move |conn| {
                let mut out = Vec::new();
                match (project_id, include_archived) {
                    (Some(pid), true) => {
                        let mut stmt = conn.prepare(
                            "SELECT id, project_id, title, title_locked, pinned, archived,
                                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                                    memory_snapshot_json, reasoning_effort, execution_tier,
                                    created_at_ms, updated_at_ms, last_message_at_ms,
                                    starred, do_not_remember, external_source, external_id, metadata_json
                             FROM chats
                             WHERE project_id = ?1
                             ORDER BY archived ASC, pinned DESC, last_message_at_ms DESC
                             LIMIT ?2",
                        )?;
                        let mut rows = stmt.query(params![pid, limit])?;
                        while let Some(row) = rows.next()? {
                            out.push(row_to_chat(row)?);
                        }
                    }
                    (Some(pid), false) => {
                        let mut stmt = conn.prepare(
                            "SELECT id, project_id, title, title_locked, pinned, archived,
                                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                                    memory_snapshot_json, reasoning_effort, execution_tier,
                                    created_at_ms, updated_at_ms, last_message_at_ms,
                                    starred, do_not_remember, external_source, external_id, metadata_json
                             FROM chats
                             WHERE project_id = ?1 AND archived = 0
                             ORDER BY pinned DESC, last_message_at_ms DESC
                             LIMIT ?2",
                        )?;
                        let mut rows = stmt.query(params![pid, limit])?;
                        while let Some(row) = rows.next()? {
                            out.push(row_to_chat(row)?);
                        }
                    }
                    (None, true) => {
                        let mut stmt = conn.prepare(
                            "SELECT id, project_id, title, title_locked, pinned, archived,
                                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                                    memory_snapshot_json, reasoning_effort, execution_tier,
                                    created_at_ms, updated_at_ms, last_message_at_ms,
                                    starred, do_not_remember, external_source, external_id, metadata_json
                             FROM chats
                             ORDER BY archived ASC, pinned DESC, last_message_at_ms DESC
                             LIMIT ?1",
                        )?;
                        let mut rows = stmt.query(params![limit])?;
                        while let Some(row) = rows.next()? {
                            out.push(row_to_chat(row)?);
                        }
                    }
                    (None, false) => {
                        let mut stmt = conn.prepare(
                            "SELECT id, project_id, title, title_locked, pinned, archived,
                                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                                    memory_snapshot_json, reasoning_effort, execution_tier,
                                    created_at_ms, updated_at_ms, last_message_at_ms,
                                    starred, do_not_remember, external_source, external_id, metadata_json
                             FROM chats
                             WHERE archived = 0
                             ORDER BY pinned DESC, last_message_at_ms DESC
                             LIMIT ?1",
                        )?;
                        let mut rows = stmt.query(params![limit])?;
                        while let Some(row) = rows.next()? {
                            out.push(row_to_chat(row)?);
                        }
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn update_chat(&self, id: &str, patch: UpdateChat) -> StorageResult<Chat> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut chat = fetch_chat_tx(tx, &id)?;
                if let Some(proj) = patch.project_id {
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
                if let Some(tier) = patch.execution_tier {
                    chat.execution_tier = tier;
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
                        execution_tier = ?8,
                        updated_at_ms = ?9,
                        starred = ?10,
                        do_not_remember = ?11,
                        metadata_json = ?12
                     WHERE id = ?1",
                    params![
                        chat.id,
                        chat.project_id,
                        chat.title,
                        i64::from(chat.title_locked),
                        i64::from(chat.pinned),
                        i64::from(chat.archived),
                        chat.reasoning_effort.map(|e| e.as_str()),
                        execution_tier_to_str(chat.execution_tier),
                        u64_to_i64(chat.updated_at_ms),
                        i64::from(chat.starred),
                        i64::from(chat.do_not_remember),
                        metadata_json,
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
                     WHERE id = ?1 AND title_locked = 0",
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
                     WHERE id = ?1",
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

    pub async fn delete_chat(&self, id: &str) -> StorageResult<bool> {
        let id = id.to_string();
        self.db
            .write_tx(move |tx| {
                let mut stmt = tx.prepare("SELECT id FROM chat_nodes WHERE chat_id = ?1")?;
                let node_ids: Vec<String> = stmt
                    .query_map(params![id], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                for nid in node_ids {
                    delete_fts_document(tx, RecallEntityKind::ChatNode.as_str(), &nid)?;
                }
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

    // -----------------------------------------------------------------------
    // Tree-Structured Chat Nodes (Append, Edit, Branch, Revert, Undo, Reactions)
    // -----------------------------------------------------------------------

    pub async fn append_node(&self, input: AppendChatNode) -> StorageResult<ChatNode> {
        self.append_node_inner(input, AppendMode::ResolveParent).await
    }

    /// Compare the caller's branch and leaf with the live head in the write
    /// transaction. None for the parent means the branch must still be empty.
    /// A rejected turn must not change the defaults of a different branch.
    pub async fn append_at_head(
        &self,
        input: AppendChatNode,
        effort: Option<ReasoningEffort>,
        tier: Option<OrchestrationProfileKind>,
    ) -> StorageResult<ChatNode> {
        self.append_node_inner(input, AppendMode::AtHead { effort, tier }).await
    }

    async fn append_node_inner(
        &self,
        input: AppendChatNode,
        mode: AppendMode,
    ) -> StorageResult<ChatNode> {
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let chat = fetch_chat_tx(tx, &input.chat_id)?;
                let (effort, tier) = match mode {
                    AppendMode::ResolveParent => (None, None),
                    AppendMode::AtHead { effort, tier } => {
                        if input.branch_id.as_ref() != Some(&chat.active_branch_id)
                            || input.parent_id != chat.active_leaf_node_id
                        {
                            return Err(StorageError::Conflict {
                                entity: "chat_branch",
                                id: input.chat_id,
                                reason: "active branch or leaf changed before append".into(),
                            });
                        }
                        (effort, tier)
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
                let preview = make_preview_text(&input.content_text);

                let attachments_json = serde_json::to_string(&input.attachments)?;
                let annotations_json = serde_json::to_string(&input.annotations)?;
                let tool_calls_json = serde_json::to_string(&input.tool_calls)?;
                let usage_json = input
                    .usage
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                let metadata_json = serde_json::to_string(&input.metadata)?;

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
                        ?9, ?10, NULL,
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
                    ],
                )?;

                tx.execute(
                    "UPDATE chats
                     SET active_branch_id = ?2,
                         active_leaf_node_id = ?3,
                         updated_at_ms = ?4,
                         last_message_at_ms = ?4,
                         reasoning_effort = COALESCE(?5, reasoning_effort),
                         execution_tier = COALESCE(?6, execution_tier)
                     WHERE id = ?1",
                    params![
                        input.chat_id, branch_id, node_id, u64_to_i64(now),
                        effort.map(|value| value.as_str()), tier.map(execution_tier_to_str),
                    ],
                )?;

                if matches!(input.role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &node_id,
                        &input.chat_id,
                        input.role.as_str(),
                        &preview,
                        &input.content_text,
                    )?;
                }

                Ok(ChatNode {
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
                    reasoning_text: None,
                    attachments: input.attachments,
                    annotations: input.annotations,
                    reactions: Vec::new(),
                    tool_calls: input.tool_calls,
                    usage: input.usage,
                    metadata: input.metadata,
                    created_at_ms: now,
                })
            })
            .await
    }

    pub async fn get_node(&self, node_id: &str) -> StorageResult<Option<ChatNode>> {
        let node_id = node_id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, chat_id, parent_id, branch_id, branch_role, visibility,
                            revert_group_id, dream_state, depth, seq, role,
                            content_text, preview_text, NULL,
                            attachments_json, annotations_json, reactions_json,
                            tool_calls_json, usage_json, metadata_json, created_at_ms
                     FROM chat_nodes WHERE id = ?1",
                    params![node_id],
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

        self.db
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
                let preview = make_preview_text(&new_content_text);
                let final_attachments = attachments.unwrap_or(target.attachments);
                let final_annotations = annotations.unwrap_or(target.annotations);

                let attachments_json = serde_json::to_string(&final_attachments)?;
                let annotations_json = serde_json::to_string(&final_annotations)?;
                let metadata_json = serde_json::to_string(&target.metadata)?;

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

                if matches!(target.role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &new_node_id,
                        &chat_id,
                        target.role.as_str(),
                        &preview,
                        &new_content_text,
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
                    metadata: target.metadata,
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

        self.db
            .write_tx(move |tx| {
                let parent = fetch_visible_node_tx(tx, &chat_id, &parent_node_id)?;
                let new_branch_id = new_id("br");
                let new_node_id = new_id("node");
                let seq = next_chat_seq(tx, &chat_id)?;
                let depth = parent.depth.saturating_add(1);
                let preview = make_preview_text(&content_text);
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

                if matches!(role, ChatRole::User | ChatRole::Assistant) {
                    upsert_fts_document(
                        tx,
                        RecallEntityKind::ChatNode.as_str(),
                        &new_node_id,
                        &chat_id,
                        role.as_str(),
                        &preview,
                        &content_text,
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

        self.db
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
            preview: String,
            content: String,
            depth: i64,
            seq: i64,
        }

        self.db
            .write_tx(move |tx| {
                let mut stmt = tx.prepare(
                    "SELECT id, branch_id, branch_role, role, preview_text, content_text, depth, seq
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
                            preview: row.get(4)?,
                            content: row.get(5)?,
                            depth: row.get(6)?,
                            seq: row.get(7)?,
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
                for item in &restored {
                    if item.branch_role == "active"
                        && (item.role == "user" || item.role == "assistant")
                    {
                        upsert_fts_document(
                            tx,
                            RecallEntityKind::ChatNode.as_str(),
                            &item.id,
                            &chat_id,
                            &item.role,
                            &item.preview,
                            &item.content,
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

        self.db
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

        self.db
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

        self.db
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
        self.db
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

        self.db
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
                                content_text, preview_text, NULL,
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
        self.db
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
                            n.content_text, n.preview_text, NULL,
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

    /// Counts pending active visible user turns for Dream idle trigger evaluation (PRD §4.3).
    pub async fn count_pending_dream_turns(&self) -> StorageResult<u64> {
        self.db
            .read_background(move |conn| {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chat_nodes n
                     INNER JOIN chats c ON c.id = n.chat_id
                     WHERE n.dream_state = 'pending'
                       AND n.branch_role = 'active'
                       AND n.visibility = 'visible'
                       AND n.role = 'user'
                       AND c.do_not_remember = 0",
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

fn fetch_chat_tx(conn: &Connection, chat_id: &str) -> StorageResult<Chat> {
    conn.query_row(
        "SELECT id, project_id, title, title_locked, pinned, archived,
                active_branch_id, active_leaf_node_id, memory_snapshot_version,
                memory_snapshot_json, reasoning_effort, execution_tier,
                created_at_ms, updated_at_ms, last_message_at_ms,
                starred, do_not_remember, external_source, external_id, metadata_json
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
                content_text, preview_text, NULL,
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

fn resolve_lineage_leaf(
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
    // Column 13 is a NULL compatibility slot. Never load legacy raw reasoning.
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
            reasoning_text: None,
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
    async fn chat_reasoning_is_neither_persisted_nor_loaded_from_legacy_rows() -> StorageResult<()> {
        let (_temp, storage, chat_id, _) = make_chat_with_nodes(0).await;
        let node = storage.chats().append_node(AppendChatNode {
            id: None, chat_id, parent_id: None, branch_id: None, role: ChatRole::Assistant,
            content_text: "answer".into(), reasoning_text: Some("private".into()),
            attachments: vec![], annotations: vec![], tool_calls: vec![], usage: None,
            metadata: serde_json::json!({}), dream_state: DreamState::Pending,
        }).await?;
        assert!(node.reasoning_text.is_none());
        storage.db().write_tx(|tx| {
            assert_eq!(tx.execute(
                "UPDATE chat_nodes SET reasoning_text = 'legacy' WHERE reasoning_text IS NULL", [],
            )?, 1);
            Ok(())
        }).await?;
        let loaded = storage.chats().get_node(&node.id).await?.unwrap();
        assert_eq!(loaded, node);
        assert!(!serde_json::to_string(&loaded)?.contains("legacy"));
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
        let first = repo.append_at_head(input.clone(), Some(ReasoningEffort::Low),
            Some(OrchestrationProfileKind::Boost)).await?;
        let committed = repo.get_chat(&chat_id).await?.unwrap();
        assert_eq!(committed.active_leaf_node_id.as_ref(), Some(&first.id));
        assert_eq!(committed.execution_tier, OrchestrationProfileKind::Boost);
        assert_eq!(committed.reasoning_effort, Some(ReasoningEffort::Low));
        for wrong_branch in [false, true] {
            if wrong_branch {
                input.parent_id = Some(first.id.clone());
                input.branch_id = Some("stale".into());
            }
            assert!(matches!(
                repo.append_at_head(input.clone(), Some(ReasoningEffort::High),
                    Some(OrchestrationProfileKind::Pro)).await,
                Err(StorageError::Conflict { entity: "chat_branch", .. })
            ));
            assert_eq!(repo.get_chat(&chat_id).await?.unwrap(), committed);
            assert_eq!(repo.get_chat_outline(&chat_id, None).await?.len(), 1);
        }
        input.branch_id = Some(first.branch_id);
        input.role = ChatRole::Assistant;
        let reply = repo.append_at_head(input, None, None).await?;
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
}
