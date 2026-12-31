//! Repository for crash-recovery tables introduced in schema v12:
//! `composer_drafts`, `chat_turns`, `work_attachments`, and 3-state `work_injections`.
//!
//! Temporary chats are strictly excluded from every table in this module.

use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use serde_json::Value;

use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::models::ChatTurnRecord;
use crate::models::ChatTurnStatus;
use crate::models::ComposerDraft;
use crate::models::CreateWorkAttachment;
use crate::models::LibraryStorageMode;
use crate::models::WorkAttachmentRecord;
use crate::models::WorkInjectionRecord;
use crate::models::WorkInjectionState;
use crate::repo::library::upsert_artifact_ref_tx;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

#[derive(Clone)]
pub struct RecoveryRepo {
    db: DbEngine,
}

impl RecoveryRepo {
    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    // -----------------------------------------------------------------------
    // Composer Drafts (persisted immediately on drop; never temporary chats)
    // -----------------------------------------------------------------------

    pub async fn upsert_composer_draft(
        &self,
        mut draft: ComposerDraft,
    ) -> StorageResult<ComposerDraft> {
        let key = draft.draft_key.trim().to_owned();
        if key.is_empty() {
            return Err(StorageError::InvalidArgument(
                "composer draft_key cannot be empty".into(),
            ));
        }
        // Strictly refuse any key or scope belonging to temporary chats.
        if is_temporary_draft_key(&key, &draft.scope_id) {
            return Err(StorageError::InvalidArgument(
                "临时聊天禁止写入持久草稿表。".into(),
            ));
        }
        let now = now_epoch_ms();
        draft.draft_key = key.clone();
        draft.updated_at_ms = now;
        let att_json = serde_json::to_string(&draft.attachments)?;
        let ann_json = serde_json::to_string(&draft.annotations)?;
        let scope_kind = draft.scope_kind.clone();
        let scope_id = draft.scope_id.clone();
        let content_text = draft.content_text.clone();
        let effort = draft.reasoning_effort.clone();

        let draft_chat_id = if scope_kind == "chat" {
            (!scope_id.trim().is_empty()).then(|| scope_id.trim().to_owned())
        } else {
            key.strip_prefix("chat:")
                .map(|rest| rest.split(':').next().unwrap_or(rest).to_owned())
                .filter(|s| !s.is_empty())
        };
        let draft_artifact_ids = extract_draft_artifact_ids(&draft.attachments);

        self.db
            .write_tx(move |tx| {
                if let Some(ref cid) = draft_chat_id {
                    let is_temp: Option<i64> = tx
                        .query_row(
                            "SELECT temporary FROM chats WHERE id = ?1",
                            params![cid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if is_temp == Some(1) {
                        return Err(StorageError::InvalidArgument(
                            "临时聊天禁止写入持久草稿表。".into(),
                        ));
                    }
                }
                tx.execute(
                    "INSERT INTO composer_drafts (
                        draft_key, scope_kind, scope_id, content_text,
                        attachments_json, annotations_json, reasoning_effort, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(draft_key) DO UPDATE SET
                         scope_kind = excluded.scope_kind,
                         scope_id = excluded.scope_id,
                         content_text = excluded.content_text,
                         attachments_json = excluded.attachments_json,
                         annotations_json = excluded.annotations_json,
                         reasoning_effort = excluded.reasoning_effort,
                         updated_at_ms = excluded.updated_at_ms",
                    params![
                        key,
                        scope_kind,
                        scope_id,
                        content_text,
                        att_json,
                        ann_json,
                        effort,
                        u64_to_i64(now),
                    ],
                )?;
                tx.execute(
                    "DELETE FROM artifact_refs WHERE owner_kind = 'composer_draft' AND owner_id = ?1",
                    params![key],
                )?;
                for aid in &draft_artifact_ids {
                    upsert_artifact_ref_tx(tx, aid, "composer_draft", &key, now)?;
                }
                Ok(draft)
            })
            .await
    }

    pub async fn get_composer_draft(&self, draft_key: &str) -> StorageResult<Option<ComposerDraft>> {
        let key = draft_key.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT draft_key, scope_kind, scope_id, content_text,
                            attachments_json, annotations_json, reasoning_effort, updated_at_ms
                     FROM composer_drafts WHERE draft_key = ?1",
                    params![key],
                    row_to_composer_draft,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn list_composer_drafts(&self) -> StorageResult<Vec<ComposerDraft>> {
        self.db
            .read_interactive(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT draft_key, scope_kind, scope_id, content_text,
                            attachments_json, annotations_json, reasoning_effort, updated_at_ms
                     FROM composer_drafts ORDER BY updated_at_ms DESC",
                )?;
                let rows = stmt.query_map([], row_to_composer_draft)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            })
            .await
    }

    pub async fn delete_composer_draft(&self, draft_key: &str) -> StorageResult<bool> {
        let key = draft_key.to_owned();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "DELETE FROM artifact_refs WHERE owner_kind = 'composer_draft' AND owner_id = ?1",
                    params![key],
                )?;
                let changed = tx.execute(
                    "DELETE FROM composer_drafts WHERE draft_key = ?1",
                    params![key],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Crash-Recoverable Chat Turns (never stores reasoning text)
    // -----------------------------------------------------------------------

    pub async fn update_chat_turn(
        &self,
        turn_id: &str,
        status: ChatTurnStatus,
        assistant_node_id: Option<String>,
        partial_text: Option<String>,
        error_message: Option<String>,
    ) -> StorageResult<Option<ChatTurnRecord>> {
        let tid = turn_id.to_owned();
        let now = now_epoch_ms();
        let finished = matches!(
            status,
            ChatTurnStatus::Completed
                | ChatTurnStatus::Interrupted
                | ChatTurnStatus::Failed
                | ChatTurnStatus::Cancelled
        )
        .then_some(u64_to_i64(now));

        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE chat_turns
                     SET status = ?2,
                         assistant_node_id = COALESCE(?3, assistant_node_id),
                         partial_text = COALESCE(?4, partial_text),
                         error_message = ?5,
                         updated_at_ms = ?6,
                         finished_at_ms = COALESCE(?7, finished_at_ms)
                     WHERE turn_id = ?1",
                    params![
                        tid,
                        status.as_str(),
                        assistant_node_id,
                        partial_text,
                        error_message,
                        u64_to_i64(now),
                        finished,
                    ],
                )?;
                if changed == 0 {
                    return Ok(None);
                }
                tx.query_row(
                    &format!("SELECT {TURN_COLUMNS} FROM chat_turns WHERE turn_id = ?1"),
                    params![tid],
                    row_to_chat_turn,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn get_chat_turn(&self, turn_id: &str) -> StorageResult<Option<ChatTurnRecord>> {
        let tid = turn_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    &format!("SELECT {TURN_COLUMNS} FROM chat_turns WHERE turn_id = ?1"),
                    params![tid],
                    row_to_chat_turn,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn latest_interrupted_turn(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> StorageResult<Option<ChatTurnRecord>> {
        let cid = chat_id.to_owned();
        let bid = branch_id.map(str::to_owned);
        self.db
            .read_interactive(move |conn| {
                match bid {
                    Some(branch) => conn.query_row(
                        &format!(
                            "SELECT {TURN_COLUMNS} FROM chat_turns
                             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'interrupted'
                               AND assistant_node_id IS NULL
                             ORDER BY created_at_ms DESC LIMIT 1"
                        ),
                        params![cid, branch],
                        row_to_chat_turn,
                    ),
                    None => conn.query_row(
                        &format!(
                            "SELECT {TURN_COLUMNS} FROM chat_turns
                             WHERE chat_id = ?1 AND status = 'interrupted'
                               AND assistant_node_id IS NULL
                             ORDER BY created_at_ms DESC LIMIT 1"
                        ),
                        params![cid],
                        row_to_chat_turn,
                    ),
                }
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    /// Startup crash recovery: transitions every `pending`/`streaming` turn into `interrupted`
    /// without duplicating any user bubble or inventing reasoning text.
    pub async fn recover_interrupted_chat_turns(&self) -> StorageResult<usize> {
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE chat_turns
                     SET status = 'interrupted',
                         error_message = COALESCE(error_message, '应用关闭或重启时回复尚未完成，可点击继续生成。'),
                         updated_at_ms = ?1,
                         finished_at_ms = ?1
                     WHERE status IN ('pending', 'streaming')",
                    params![u64_to_i64(now)],
                )?;
                Ok(changed)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Work Attachments (same-tx insertion helper + scoped lookup)
    // -----------------------------------------------------------------------

    pub async fn list_work_attachments(
        &self,
        work_id: &str,
    ) -> StorageResult<Vec<WorkAttachmentRecord>> {
        let wid = work_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, work_id, artifact_id, external_ref_id,
                            display_name, mime_type, byte_len, storage_mode, created_at_ms
                     FROM work_attachments
                     WHERE work_id = ?1
                     ORDER BY created_at_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![wid], row_to_work_attachment)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            })
            .await
    }

    /// Checks whether `ref_id` (`art_...` or `xref_...`) is explicitly bound to this Work
    /// via either `work_attachments` or `work_injections`.
    pub async fn work_has_attachment_ref(
        &self,
        work_id: &str,
        ref_id: &str,
    ) -> StorageResult<bool> {
        let wid = work_id.to_owned();
        let rid = ref_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let bound: bool = conn.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM work_attachments
                        WHERE work_id = ?1 AND (artifact_id = ?2 OR external_ref_id = ?2)
                        UNION ALL
                        SELECT 1 FROM work_injections
                        WHERE work_id = ?1 AND state <> 'cancelled'
                          AND (
                              EXISTS(SELECT 1 FROM json_each(artifact_ids_json) WHERE value = ?2)
                              OR EXISTS(SELECT 1 FROM json_each(external_ref_ids_json) WHERE value = ?2)
                          )
                    )",
                    params![wid, rid],
                    |r| r.get(0),
                )?;
                Ok(bound)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // 3-State Work Injections (`queued -> in_context -> delivered`)
    // -----------------------------------------------------------------------

    pub async fn enqueue_work_injection(
        &self,
        id: Option<String>,
        work_id: &str,
        target_worker_id: Option<String>,
        message: String,
        artifact_ids: Vec<String>,
        external_ref_ids: Vec<String>,
    ) -> StorageResult<WorkInjectionRecord> {
        let iid = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("winj"));
        let wid = work_id.to_owned();
        let art_json = serde_json::to_string(&artifact_ids)?;
        let xref_json = serde_json::to_string(&external_ref_ids)?;
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO work_injections (
                        id, work_id, target_worker_id, message,
                        artifact_ids_json, external_ref_ids_json,
                        state, checkpoint_seq, created_at_ms, updated_at_ms, delivered_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', NULL, ?7, ?7, NULL)",
                    params![
                        iid,
                        wid,
                        target_worker_id,
                        message,
                        art_json,
                        xref_json,
                        u64_to_i64(now),
                    ],
                )?;
                for aid in &artifact_ids {
                    upsert_artifact_ref_tx(tx, aid, "work_injection", &iid, now)?;
                }
                tx.query_row(
                    &format!("SELECT {INJECTION_COLUMNS} FROM work_injections WHERE id = ?1"),
                    params![iid],
                    row_to_work_injection,
                )
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn transition_injection_state(
        &self,
        injection_id: &str,
        to_state: WorkInjectionState,
        checkpoint_seq: Option<u64>,
    ) -> StorageResult<Option<WorkInjectionRecord>> {
        self.transition_injection(None, injection_id, to_state, checkpoint_seq)
            .await
    }

    pub async fn transition_work_injection_state(
        &self,
        work_id: &str,
        injection_id: &str,
        to_state: WorkInjectionState,
        checkpoint_seq: Option<u64>,
    ) -> StorageResult<Option<WorkInjectionRecord>> {
        if to_state == WorkInjectionState::Delivered
            && !checkpoint_seq.is_some_and(|seq| (1..=i64::MAX as u64).contains(&seq))
        {
            return Err(StorageError::InvalidArgument(
                "injection delivery requires a saved checkpoint".into(),
            ));
        }
        self.transition_injection(Some(work_id), injection_id, to_state, checkpoint_seq)
            .await
    }

    async fn transition_injection(
        &self,
        work_id: Option<&str>,
        injection_id: &str,
        to_state: WorkInjectionState,
        checkpoint_seq: Option<u64>,
    ) -> StorageResult<Option<WorkInjectionRecord>> {
        let work_id = work_id.map(str::to_owned);
        let iid = injection_id.to_owned();
        let now = now_epoch_ms();
        let delivered = (to_state == WorkInjectionState::Delivered).then_some(u64_to_i64(now));
        let ckpt = checkpoint_seq.map(u64_to_i64);
        self.db
            .write_tx(move |tx| {
                // Enforce monotonic transitions so out-of-order observer tasks or
                // post-cancel updates cannot regress or resurrect an injection.
                let where_guard = match to_state {
                    WorkInjectionState::InContext => "state = 'queued'",
                    WorkInjectionState::Delivered => "state NOT IN ('delivered', 'cancelled')",
                    WorkInjectionState::Cancelled => "state <> 'delivered'",
                    WorkInjectionState::Queued => "state NOT IN ('delivered', 'cancelled')",
                };
                let sql = format!(
                    "UPDATE work_injections
                     SET state = ?2,
                         checkpoint_seq = COALESCE(?3, checkpoint_seq),
                         updated_at_ms = ?4,
                         delivered_at_ms = COALESCE(?5, delivered_at_ms)
                     WHERE id = ?1 AND (?6 IS NULL OR work_id = ?6) AND {where_guard}"
                );
                let changed = tx.execute(
                    &sql,
                    params![
                        iid,
                        to_state.as_str(),
                        ckpt,
                        u64_to_i64(now),
                        delivered,
                        work_id
                    ],
                )?;
                if changed == 0 {
                    return Ok(None);
                }
                tx.query_row(
                    &format!("SELECT {INJECTION_COLUMNS} FROM work_injections WHERE id = ?1"),
                    params![iid],
                    row_to_work_injection,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    /// Reconciles persisted injections against the checkpoint's `consumed_injection_ids`
    /// so resume never duplicates already-applied guidance and returns only genuinely
    /// pending injections.
    pub async fn reconcile_injections_on_resume(
        &self,
        work_id: &str,
        consumed_ids: &[String],
        checkpoint_seq: u64,
    ) -> StorageResult<Vec<WorkInjectionRecord>> {
        let wid = work_id.to_owned();
        let consumed = consumed_ids.to_vec();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                for iid in &consumed {
                    tx.execute(
                        "UPDATE work_injections
                         SET state = 'delivered',
                             checkpoint_seq = ?3,
                             updated_at_ms = ?4,
                             delivered_at_ms = COALESCE(delivered_at_ms, ?4)
                         WHERE id = ?1 AND work_id = ?2 AND state IN ('queued', 'in_context')",
                        params![iid, wid, u64_to_i64(checkpoint_seq), u64_to_i64(now)],
                    )?;
                }
                // Any `in_context` row NOT recorded in checkpoint's `consumed_injection_ids`
                // did not survive the crash — roll it back to `queued` so it can be re-delivered.
                tx.execute(
                    "UPDATE work_injections
                     SET state = 'queued', updated_at_ms = ?2
                     WHERE work_id = ?1 AND state = 'in_context'",
                    params![wid, u64_to_i64(now)],
                )?;
                let mut stmt = tx.prepare(&format!(
                    "SELECT {INJECTION_COLUMNS} FROM work_injections
                     WHERE work_id = ?1 AND state = 'queued'
                     ORDER BY created_at_ms ASC, id ASC"
                ))?;
                let rows = stmt.query_map(params![wid], row_to_work_injection)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            })
            .await
    }

    pub async fn list_work_injections(
        &self,
        work_id: &str,
    ) -> StorageResult<Vec<WorkInjectionRecord>> {
        let wid = work_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {INJECTION_COLUMNS} FROM work_injections
                     WHERE work_id = ?1
                     ORDER BY created_at_ms ASC, id ASC"
                ))?;
                let rows = stmt.query_map(params![wid], row_to_work_injection)?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            })
            .await
    }
}

pub(crate) fn insert_work_attachments_tx(
    tx: &Connection,
    work_id: &str,
    attachments: &[CreateWorkAttachment],
    now_ms: u64,
) -> StorageResult<()> {
    for att in attachments {
        if att.artifact_id.is_none() && att.external_ref_id.is_none() {
            continue;
        }
        let id = new_id("watt");
        let mode = if att.external_ref_id.is_some() && att.artifact_id.is_none() {
            LibraryStorageMode::ExternalRef
        } else {
            att.storage_mode
        };
        tx.execute(
            "INSERT INTO work_attachments (
                id, work_id, artifact_id, external_ref_id,
                display_name, mime_type, byte_len, storage_mode, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                work_id,
                att.artifact_id,
                att.external_ref_id,
                att.display_name,
                if att.mime_type.trim().is_empty() {
                    "application/octet-stream"
                } else {
                    att.mime_type.as_str()
                },
                u64_to_i64(att.byte_len),
                mode.as_str(),
                u64_to_i64(now_ms),
            ],
        )?;
        if let Some(ref aid) = att.artifact_id {
            upsert_artifact_ref_tx(tx, aid, "work_attachment", &id, now_ms)?;
        }
        super::library::backfill_library_source_work_tx(
            tx,
            att.artifact_id.as_deref(),
            att.external_ref_id.as_deref(),
            work_id,
        )?;
    }
    Ok(())
}

pub(crate) fn insert_chat_turn_tx(
    tx: &Connection,
    turn_id: &str,
    chat_id: &str,
    branch_id: &str,
    user_node_id: &str,
    now_ms: u64,
) -> StorageResult<()> {
    tx.execute(
        "INSERT INTO chat_turns (
            turn_id, chat_id, branch_id, user_node_id, assistant_node_id,
            status, partial_text, snapshot_codec, error_message,
            created_at_ms, updated_at_ms, finished_at_ms
         ) VALUES (?1, ?2, ?3, ?4, NULL, 'pending', '', 'none', NULL, ?5, ?5, NULL)",
        params![turn_id, chat_id, branch_id, user_node_id, u64_to_i64(now_ms)],
    )?;
    Ok(())
}

fn is_temporary_draft_key(key: &str, scope_id: &str) -> bool {
    key == "temporary"
        || key.starts_with("temporary:")
        || key.starts_with("chat:chat_tmp_")
        || scope_id.starts_with("chat_tmp_")
}

fn extract_draft_artifact_ids(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(aid) = item.as_str()
                && aid.starts_with("art_")
            {
                out.push(aid.to_owned());
            } else {
                if let Some(aid) = item.get("artifact_id").and_then(Value::as_str)
                    && aid.starts_with("art_")
                {
                    out.push(aid.to_owned());
                }
                if let Some(fb) = item.get("fallback_artifact_id").and_then(Value::as_str)
                    && fb.starts_with("art_")
                {
                    out.push(fb.to_owned());
                }
            }
        }
    }
    out
}

const TURN_COLUMNS: &str = "turn_id, chat_id, branch_id, user_node_id, assistant_node_id,
    status, partial_text, snapshot_codec, error_message,
    created_at_ms, updated_at_ms, finished_at_ms";

const INJECTION_COLUMNS: &str = "id, work_id, target_worker_id, message,
    artifact_ids_json, external_ref_ids_json, state, checkpoint_seq,
    created_at_ms, updated_at_ms, delivered_at_ms";

fn row_to_composer_draft(row: &Row<'_>) -> rusqlite::Result<ComposerDraft> {
    let att_json: String = row.get(4)?;
    let ann_json: String = row.get(5)?;
    Ok(ComposerDraft {
        draft_key: row.get(0)?,
        scope_kind: row.get(1)?,
        scope_id: row.get(2)?,
        content_text: row.get(3)?,
        attachments: serde_json::from_str(&att_json).unwrap_or(Value::Array(Vec::new())),
        annotations: serde_json::from_str(&ann_json).unwrap_or(Value::Array(Vec::new())),
        reasoning_effort: row.get(6)?,
        updated_at_ms: i64_to_u64(row.get(7)?),
    })
}

fn row_to_chat_turn(row: &Row<'_>) -> rusqlite::Result<ChatTurnRecord> {
    let status_raw: String = row.get(5)?;
    Ok(ChatTurnRecord {
        turn_id: row.get(0)?,
        chat_id: row.get(1)?,
        branch_id: row.get(2)?,
        user_node_id: row.get(3)?,
        assistant_node_id: row.get(4)?,
        status: ChatTurnStatus::parse(&status_raw),
        partial_text: row.get(6)?,
        snapshot_codec: row.get(7)?,
        error_message: row.get(8)?,
        created_at_ms: i64_to_u64(row.get(9)?),
        updated_at_ms: i64_to_u64(row.get(10)?),
        finished_at_ms: row.get::<_, Option<i64>>(11)?.map(i64_to_u64),
    })
}

fn row_to_work_attachment(row: &Row<'_>) -> rusqlite::Result<WorkAttachmentRecord> {
    let mode_raw: String = row.get(7)?;
    Ok(WorkAttachmentRecord {
        id: row.get(0)?,
        work_id: row.get(1)?,
        artifact_id: row.get(2)?,
        external_ref_id: row.get(3)?,
        display_name: row.get(4)?,
        mime_type: row.get(5)?,
        byte_len: i64_to_u64(row.get(6)?),
        storage_mode: LibraryStorageMode::parse(&mode_raw),
        created_at_ms: i64_to_u64(row.get(8)?),
    })
}

fn row_to_work_injection(row: &Row<'_>) -> rusqlite::Result<WorkInjectionRecord> {
    let art_json: String = row.get(4)?;
    let xref_json: String = row.get(5)?;
    let state_raw: String = row.get(6)?;
    Ok(WorkInjectionRecord {
        id: row.get(0)?,
        work_id: row.get(1)?,
        target_worker_id: row.get(2)?,
        message: row.get(3)?,
        artifact_ids: serde_json::from_str(&art_json).unwrap_or_default(),
        external_ref_ids: serde_json::from_str(&xref_json).unwrap_or_default(),
        state: WorkInjectionState::parse(&state_raw),
        checkpoint_seq: row.get::<_, Option<i64>>(7)?.map(i64_to_u64),
        created_at_ms: i64_to_u64(row.get(8)?),
        updated_at_ms: i64_to_u64(row.get(9)?),
        delivered_at_ms: row.get::<_, Option<i64>>(10)?.map(i64_to_u64),
    })
}
