use std::collections::HashMap;
use std::collections::HashSet;

use openo1_protocol::DaemonEventEnvelope;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::PendingApprovalView;
use openo1_protocol::ReviewDecision;
use openo1_protocol::TokenUsage;
use openo1_protocol::WorkModelSelection;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::Transaction;
use rusqlite::params;
use rusqlite::types::ValueRef;

use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::models::ApprovalStatus;
use crate::models::CreateWork;
use crate::models::CreateWorkNotification;
use crate::models::EventReplayFilter;
use crate::models::EventReplayPage;
use crate::models::FileChangeKind;
use crate::models::RecordWorkFileChange;
use crate::models::UpdateWorkState;
use crate::models::WorkCallbackPolicy;
use crate::models::WorkCheckpointUpdate;
use crate::models::WorkFileChange;
use crate::models::WorkNotification;
use crate::models::WorkNotificationKind;
use crate::models::WorkNotificationStatus;
use crate::models::WorkRecord;
use crate::models::WorkStatus;
use crate::models::execution_tier_to_str;
use crate::models::parse_execution_tier;
use crate::models::parse_permission_tier;
use crate::models::permission_tier_to_str;
use crate::models::parse_reasoning_effort;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

mod commands;
mod history;
pub mod notifications;
mod swarm;
pub mod workspace;
use workspace::{WorkWorkspace, WorkspaceOrigin};

/// Repository for T0 `works`, Work-level `work_file_changes` CAS rollback ledger,
/// `work_notifications` Subagent-to-Chat inbox, durable `event_log(seq)`, and `approvals`.
#[derive(Clone)]
pub struct WorksRepo {
    db: DbEngine,
}

/// Routing fields captured in the transaction that interrupted an in-flight Work.
pub struct InterruptedWork {
    pub id: String,
    pub project_id: Option<String>,
    pub parent_chat_id: Option<String>,
}

/// Read inside the transaction so a concurrent parent deletion cannot
/// retarget an event to the wrong project or chat.
pub struct RollbackReview {
    pub project_id: Option<String>,
    pub parent_chat_id: Option<String>,
    pub status: WorkStatus,
}

enum RollbackState<'a> {
    None,
    Complete(&'a str),
    Partial,
}

impl WorksRepo {
    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    // -----------------------------------------------------------------------
    // Works & Checkpoint Lifecycle
    // -----------------------------------------------------------------------

    pub async fn create_work(&self, input: CreateWork) -> StorageResult<WorkRecord> {
        self.insert_work(input, None, None, Vec::new()).await
    }

    /// Admit and create a running Work in one write. A stale project must
    /// leave neither a dispatchable job nor an abandoned queued row.
    pub async fn create_running_work(
        &self,
        input: CreateWork,
        workspace: WorkWorkspace,
        expected_parent_project: Option<Option<String>>,
    ) -> StorageResult<WorkRecord> {
        self.insert_work(input, Some(workspace), expected_parent_project, Vec::new())
            .await
    }

    /// Same-transaction creation of a running Work and its bound `work_attachments`.
    pub async fn create_running_work_with_attachments(
        &self,
        input: CreateWork,
        workspace: WorkWorkspace,
        expected_parent_project: Option<Option<String>>,
        attachments: Vec<crate::models::CreateWorkAttachment>,
    ) -> StorageResult<WorkRecord> {
        self.insert_work(input, Some(workspace), expected_parent_project, attachments)
            .await
    }

    async fn insert_work(
        &self,
        input: CreateWork,
        workspace: Option<WorkWorkspace>,
        expected_parent_project: Option<Option<String>>,
        attachments: Vec<crate::models::CreateWorkAttachment>,
    ) -> StorageResult<WorkRecord> {
        if input.prompt.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "work prompt cannot be empty".to_string(),
            ));
        }
        if let Some(selection) = &input.model_override
            && (selection.provider_id.trim().is_empty() || selection.model_id.trim().is_empty())
        {
            return Err(StorageError::InvalidArgument(
                "work model override requires both provider_id and model_id".to_string(),
            ));
        }
        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("work"));
        let title = if input.title.trim().is_empty() {
            crate::models::make_preview_text(&input.prompt)
        } else {
            input.title.trim().to_string()
        };
        let budget_mode_json = serde_json::to_string(&input.budget_mode)?;
        let usage = TokenUsage::default();
        let usage_json = serde_json::to_string(&usage)?;
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                if let Some(pid) = &input.project_id
                    && !tx.prepare("SELECT 1 FROM projects WHERE id = ?1 AND project_kind = 'work'")?.exists([pid])?
                {
                    return Err(StorageError::InvalidArgument("Work 只能加入 Work 项目。".into()));
                }
                let permissions = workspace.as_ref().and_then(|w| w.permissions.as_ref());
                let permission_tier = permissions.map(|p| p.tier);
                let max_permission_tier = permissions.map(|p| p.ceiling.permission_tier);
                let ceiling = permissions.map(|p| serde_json::to_string(&p.ceiling)).transpose()?;
                let (status, origin) = if let Some(workspace) = workspace {
                    workspace.check_project(tx, &id, input.project_id.as_deref())?;
                    (WorkStatus::Running, workspace.origin)
                } else {
                    // Direct storage callers may explicitly supply a standalone
                    // directory. Never guess how a project directory was chosen.
                    let origin = if input.project_id.is_some() {
                        WorkspaceOrigin::LegacyProject
                    } else if input.workdir.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                        WorkspaceOrigin::Override
                    } else {
                        WorkspaceOrigin::Scratch
                    };
                    (WorkStatus::Queued, Some(origin))
                };
                // The parent is a reporting target. Its legacy mode must never
                // increase the cost or change the orchestration of a new Work.
                let execution_tier = input.execution_tier.unwrap_or_default();
                if let Some(node) = &input.parent_node_id
                    && !tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM chat_nodes WHERE id = ?1 AND chat_id = ?2
                         AND visibility = 'visible' AND branch_role = 'active')",
                        params![node, input.parent_chat_id], |r| r.get::<_, bool>(0)
                    )?
                {
                    return Err(StorageError::InvalidArgument(
                        "派发节点已撤回、已被替换或不属于当前会话。".into()
                    ));
                }
                let parent_project = if let Some(parent) = &input.parent_chat_id {
                    let parent_project: Option<String> = tx
                        .query_row("SELECT project_id FROM chats WHERE id = ?1 AND temporary = 0", [parent], |row| row.get(0))
                        .optional()?
                        .ok_or_else(|| StorageError::NotFound {
                            entity: "chat",
                            id: parent.clone(),
                        })?;
                    if expected_parent_project.as_ref().is_some_and(|p| p != &parent_project)
                    {
                        return Err(StorageError::Conflict {
                            entity: "work_workspace_binding",
                            id: id.clone(),
                            reason: "派发节点所属会话的项目已变化，请重新选择任务归属。".into(),
                        });
                    }
                    parent_project
                } else { None };
                tx.execute(
                    "INSERT INTO works (
                        id, project_id, parent_chat_id, parent_node_id, title, prompt,
                        execution_tier, reasoning_effort, budget_mode_json, status, phase,
                        callback_policy, workdir, workspace_fingerprint, checkpoint_seq,
                        usage_json, pinned, archived, created_at_ms, updated_at_ms,
                        model_override_provider_id, model_override_model_id, workspace_origin, parent_project_id,
                        permission_tier, max_permission_tier, permission_ceiling_json
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, ?8, ?9, ?17, 'intake',
                        ?10, ?11, ?12, 0,
                        ?13, 0, 0, ?14, ?14, ?15, ?16, ?18, ?19, ?20, ?21, ?22
                     )",
                    params![
                        id,
                        input.project_id,
                        input.parent_chat_id,
                        input.parent_node_id,
                        title,
                        input.prompt,
                        execution_tier_to_str(execution_tier),
                        input.reasoning_effort.map(|e| e.as_str()),
                        budget_mode_json,
                        input.callback_policy.as_str(),
                        input.workdir,
                        input.workspace_fingerprint,
                        usage_json,
                        u64_to_i64(now),
                        input.model_override.as_ref().map(|m| m.provider_id.as_str()),
                        input.model_override.as_ref().map(|m| m.model_id.as_str()),
                        status.as_str(),
                        origin.map(WorkspaceOrigin::as_str),
                        parent_project,
                        permission_tier.map(permission_tier_to_str),
                        max_permission_tier.map(permission_tier_to_str),
                        ceiling,
                    ],
                )?;

                if !attachments.is_empty() {
                    super::recovery::insert_work_attachments_tx(tx, &id, &attachments, now)?;
                }

                Ok(WorkRecord {
                    id,
                    project_id: input.project_id,
                    parent_chat_id: input.parent_chat_id,
                    parent_node_id: input.parent_node_id,
                    title,
                    prompt: input.prompt,
                    execution_tier,
                    permission_tier,
                    max_permission_tier,
                    permission_revision: 0,
                    model_override: input.model_override,
                    reasoning_effort: input.reasoning_effort,
                    budget_mode: input.budget_mode,
                    status,
                    phase: "intake".to_string(),
                    callback_policy: input.callback_policy,
                    workdir: input.workdir,
                    workspace_fingerprint: input.workspace_fingerprint,
                    checkpoint_seq: 0,
                    checkpoint_artifact_id: None,
                    checkpoint_path: None,
                    checkpoint_sha256: None,
                    usage,
                    summary: None,
                    result: None,
                    error_message: None,
                    pinned: false,
                    archived: false,
                    created_at_ms: now,
                    updated_at_ms: now,
                    finished_at_ms: None,
                })
            })
            .await
    }

    pub async fn get_work(&self, id: &str) -> StorageResult<Option<WorkRecord>> {
        let id = id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, project_id, parent_chat_id, parent_node_id, title, prompt,
                            execution_tier, reasoning_effort, budget_mode_json, status, phase,
                            callback_policy, workdir, workspace_fingerprint, checkpoint_seq,
                            checkpoint_artifact_id, checkpoint_path, checkpoint_sha256,
                            usage_json, summary, result_json, error_message, pinned, archived,
                            created_at_ms, updated_at_ms, finished_at_ms,
                            model_override_provider_id, model_override_model_id, permission_tier, max_permission_tier, permission_revision
                     FROM works WHERE id = ?1",
                    params![id],
                    row_to_work_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    pub async fn list_works(
        &self,
        project_id: Option<&str>,
        parent_chat_id: Option<&str>,
        status: Option<WorkStatus>,
        limit: usize,
    ) -> StorageResult<Vec<WorkRecord>> {
        self.list_works_page(project_id, parent_chat_id, status, None, limit, false)
            .await
    }

    /// Resolve the cursor and the matching page in one read snapshot. The
    /// project tree index has the exact order below, including the unique ID
    /// tie-breaker. Bind optional predicates only when they are present so
    /// SQLite can seek the project or parent index instead of scanning all rows.
    pub async fn list_works_page(
        &self,
        project_id: Option<&str>,
        parent_chat_id: Option<&str>,
        status: Option<WorkStatus>,
        after_id: Option<&str>,
        limit: usize,
        compact: bool,
    ) -> StorageResult<Vec<WorkRecord>> {
        use rusqlite::types::Value;

        let mut filters = String::from("1");
        let mut args = Vec::<Value>::new();
        for (column, value) in [
            ("project_id", project_id),
            ("parent_chat_id", parent_chat_id),
            ("status", status.map(|s| s.as_str())),
        ] {
            if let Some(value) = value {
                filters.push_str(" AND ");
                filters.push_str(column);
                filters.push_str(" = ?");
                args.push(value.to_owned().into());
            }
        }
        let cursor = after_id.map(str::to_owned);
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        self.db.read_interactive(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if let Some(id) = cursor {
                let (archived, pinned, updated): (i64, i64, i64) = tx.query_row(
                    &format!("SELECT archived, pinned, updated_at_ms FROM works WHERE {filters} AND id = ?"),
                    rusqlite::params_from_iter(args.iter().cloned().chain([Value::from(id.clone())])),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ).optional()?.ok_or_else(|| StorageError::InvalidArgument("任务列表已变化，请刷新。".into()))?;
                filters.push_str(" AND (archived > ? OR (archived = ? AND (pinned, updated_at_ms, id) < (?, ?, ?)))");
                args.extend([archived.into(), archived.into(), pinned.into(), updated.into(), id.into()]);
            }
            args.push(limit.into());
            // Do not read the prompt, result JSON or diagnostics into a tree
            // page. The selected task is fetched separately with GET /works/{id}.
            let (prompt, details) = if compact {
                ("CASE WHEN trim(title) = '' THEN substr(prompt, 1, 160) ELSE '' END", "NULL, NULL, NULL")
            } else {
                ("prompt", "summary, result_json, error_message")
            };
            let sql = format!("SELECT id, project_id, parent_chat_id, parent_node_id, title, {prompt},
                        execution_tier, reasoning_effort, budget_mode_json, status, phase,
                        callback_policy, workdir, workspace_fingerprint, checkpoint_seq,
                        checkpoint_artifact_id, checkpoint_path, checkpoint_sha256,
                        usage_json, {details}, pinned, archived,
                        created_at_ms, updated_at_ms, finished_at_ms,
                        model_override_provider_id, model_override_model_id, permission_tier, max_permission_tier, permission_revision
                 FROM works WHERE {filters}
                 ORDER BY archived, pinned DESC, updated_at_ms DESC, id DESC LIMIT ?");
            let mut stmt = tx.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row_to_work_sql(row)??);
            }
            Ok(out)
        }).await
    }

    /// Sidebar preferences must not rewrite execution state, load large results,
    /// or make an inactive task look recently updated to the runtime.
    pub async fn set_work_pinned(&self, id: &str, pinned: bool) -> StorageResult<()> {
        let id = id.to_owned();
        self.db
            .write_tx(move |tx| {
                if tx.execute(
                    "UPDATE works SET pinned = ?2 WHERE id = ?1",
                    params![id, pinned],
                )? == 0
                {
                    return Err(StorageError::NotFound { entity: "work", id });
                }
                Ok(())
            })
            .await
    }

    pub async fn update_work_state(
        &self,
        id: &str,
        patch: UpdateWorkState,
    ) -> StorageResult<WorkRecord> {
        self.update_work_state_checked(id, patch, None).await
    }

    pub async fn update_work_state_checked(
        &self,
        id: &str,
        patch: UpdateWorkState,
        workspace: Option<WorkWorkspace>,
    ) -> StorageResult<WorkRecord> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut work = tx
                    .query_row(
                        "SELECT id, project_id, parent_chat_id, parent_node_id, title, prompt,
                                execution_tier, reasoning_effort, budget_mode_json, status, phase,
                                callback_policy, workdir, workspace_fingerprint, checkpoint_seq,
                                checkpoint_artifact_id, checkpoint_path, checkpoint_sha256,
                                usage_json, summary, result_json, error_message, pinned, archived,
                                created_at_ms, updated_at_ms, finished_at_ms,
                                model_override_provider_id, model_override_model_id, permission_tier, max_permission_tier, permission_revision
                         FROM works WHERE id = ?1",
                        params![id],
                        row_to_work_sql,
                    )
                    .optional()?
                    .transpose()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "work",
                        id: id.clone(),
                    })?;

                if let Some(workspace) = workspace {
                    workspace.check_project(tx, &id, work.project_id.as_deref())?;
                    // The checkpoint was verified against this intersection. A
                    // request from the prior execution must not modify this run.
                    if let Some(grant) = workspace.permissions {
                        let max_tier = grant.ceiling.permission_tier;
                        let tier = grant.tier.intersect(max_tier);
                        if tx.execute(
                            "UPDATE works SET permission_tier = ?2, max_permission_tier = ?3,
                                permission_ceiling_json = ?4, permission_revision = permission_revision + 1
                             WHERE id = ?1 AND permission_revision = ?5",
                            params![id, permission_tier_to_str(tier), permission_tier_to_str(max_tier),
                                serde_json::to_string(&grant.ceiling)?, u64_to_i64(grant.revision)],
                        )? != 1 {
                            return Err(workspace::changed(&id));
                        }
                        work.max_permission_tier = Some(max_tier);
                        work.permission_tier = Some(tier);
                        work.permission_revision += 1;
                    }
                }
                if let Some(status) = patch.status {
                    work.status = status;
                    if status.is_terminal() && work.finished_at_ms.is_none() {
                        work.finished_at_ms = Some(now);
                    } else if !status.is_terminal() {
                        work.finished_at_ms = None;
                    }
                }
                if let Some(phase) = patch.phase {
                    work.phase = phase;
                }
                if let Some(title) = patch.title {
                    work.title = title;
                }
                if let Some(fp) = patch.workspace_fingerprint {
                    work.workspace_fingerprint = fp;
                }
                if let Some(usage) = patch.usage {
                    work.usage = usage;
                }
                if let Some(summary) = patch.summary {
                    work.summary = summary;
                }
                if let Some(result) = patch.result {
                    work.result = result;
                }
                if let Some(err) = patch.error_message {
                    work.error_message = err;
                }
                if let Some(pinned) = patch.pinned {
                    work.pinned = pinned;
                }
                if let Some(archived) = patch.archived {
                    work.archived = archived;
                }
                work.updated_at_ms = now;

                let usage_json = serde_json::to_string(&work.usage)?;
                let result_json = work
                    .result
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;

                tx.execute(
                    "UPDATE works SET
                        status = ?2,
                        phase = ?3,
                        title = ?4,
                        workspace_fingerprint = ?5,
                        usage_json = ?6,
                        summary = ?7,
                        result_json = ?8,
                        error_message = ?9,
                        pinned = ?10,
                        archived = ?11,
                        updated_at_ms = ?12,
                        finished_at_ms = ?13
                     WHERE id = ?1",
                    params![
                        work.id,
                        work.status.as_str(),
                        work.phase,
                        work.title,
                        work.workspace_fingerprint,
                        usage_json,
                        work.summary,
                        result_json,
                        work.error_message,
                        i64::from(work.pinned),
                        i64::from(work.archived),
                        u64_to_i64(work.updated_at_ms),
                        work.finished_at_ms.map(u64_to_i64),
                    ],
                )?;

                Ok(work)
            })
            .await
    }

    /// Update metadata only. Use `sync_work_checkpoint` for a complete persisted ledger.
    pub async fn update_work_checkpoint(
        &self,
        work_id: &str,
        ckpt: WorkCheckpointUpdate,
    ) -> StorageResult<()> {
        let work_id = work_id.to_string();
        self.db
            .write_tx(move |tx| {
                write_checkpoint(tx, &work_id, &ckpt, RollbackState::None, now_epoch_ms())
            })
            .await
    }

    /// Best-effort live progress sync while a Work is active; never overwrites a terminal status.
    pub async fn update_work_progress(
        &self,
        work_id: &str,
        phase: Option<String>,
        usage: Option<TokenUsage>,
    ) -> StorageResult<()> {
        let work_id = work_id.to_string();
        let usage_json = usage.map(|u| serde_json::to_string(&u)).transpose()?;
        let now = u64_to_i64(now_epoch_ms());
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE works
                     SET phase = COALESCE(?2, phase),
                         usage_json = COALESCE(?3, usage_json),
                         updated_at_ms = ?4
                     WHERE id = ?1
                       AND status IN ('queued', 'running', 'waiting_approval')",
                    params![work_id, phase, usage_json, now],
                )?;
                Ok(())
            })
            .await
    }

    /// Reads the latest durable `WorkContextStats` snapshot emitted for a Work.
    pub async fn latest_work_context_stats(
        &self,
        work_id: &str,
    ) -> StorageResult<Option<openo1_protocol::WorkContextStats>> {
        let work_id = work_id.to_string();
        self.db
            .read_interactive(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT payload_json FROM event_log
                         WHERE work_id = ?1
                           AND scope_kind = 'work'
                           AND scope_id = ?1
                           AND worker_id IS NULL
                           AND event_type = 'work_context_stats'
                         ORDER BY seq DESC LIMIT 1",
                        params![work_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(json) = raw else {
                    return Ok(None);
                };
                match serde_json::from_str::<EventMsg>(&json) {
                    Ok(EventMsg::WorkContextStats(stats)) => Ok(Some(stats)),
                    _ => Ok(None),
                }
            })
            .await
    }

    /// Commit a verified checkpoint and its **complete net diff**, never a partial patch.
    /// The input step numbers are ignored. Rollback paths must come from the successful
    /// outcome (restored, deleted, already clean), with the fingerprint observed afterwards.
    pub async fn sync_work_checkpoint(
        &self,
        work_id: &str,
        ckpt: WorkCheckpointUpdate,
        changes: Vec<RecordWorkFileChange>,
        rollback: Option<(Vec<String>, String)>,
    ) -> StorageResult<()> {
        let work_id = work_id.to_string();
        self.db
            .write_tx(move |tx| {
                let now = now_epoch_ms();
                let state = rollback
                    .as_ref()
                    .map_or(RollbackState::None, |(_, fp)| RollbackState::Complete(fp));
                write_checkpoint(tx, &work_id, &ckpt, state, now)?;
                let paths = rollback
                    .as_ref()
                    .map_or(&[][..], |(paths, _)| paths.as_slice());
                reconcile_file_changes(tx, &work_id, &changes, paths, &ckpt, now)
            })
            .await
    }

    /// The engine stopped after writing files. Bind only actual operations to
    /// its original checkpoint. Keep the outcome of the Work itself intact.
    pub async fn sync_partial_rollback(
        &self,
        work_id: &str,
        ckpt: WorkCheckpointUpdate,
        changes: Vec<RecordWorkFileChange>,
        written: Vec<String>,
    ) -> StorageResult<RollbackReview> {
        if written.is_empty()
            || ckpt
                .checkpoint_sha256
                .as_deref()
                .is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(StorageError::InvalidArgument(
                "partial rollback requires written files and a verified checkpoint".into(),
            ));
        }
        let work_id = work_id.to_owned();
        self.db
            .write_tx(move |tx| {
                let now = now_epoch_ms();
                write_checkpoint(tx, &work_id, &ckpt, RollbackState::Partial, now)?;
                reconcile_file_changes(tx, &work_id, &changes, &written, &ckpt, now)?;
                let (project_id, parent_chat_id, status) = tx.query_row(
                    "SELECT project_id, parent_chat_id, status FROM works WHERE id = ?1",
                    [&work_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
                )?;
                Ok(RollbackReview {
                    project_id,
                    parent_chat_id,
                    status: WorkStatus::parse(&status).ok_or_else(|| {
                        StorageError::InvalidArgument("invalid stored Work status".into())
                    })?,
                })
            })
            .await
    }

    /// A historical rollback of the same path cannot explain a new checkpoint.
    /// The SQLite writer pins the payload hash for each Work and sequence.
    pub async fn checkpoint_rollback_paths(
        &self,
        work_id: &str,
        checkpoint_seq: u64,
        checkpoint_sha256: &str,
    ) -> StorageResult<Vec<String>> {
        let work_id = work_id.to_owned();
        let digest = checkpoint_sha256.to_owned();
        let seq = i64::try_from(checkpoint_seq).map_err(|_| {
            StorageError::InvalidArgument("checkpoint sequence exceeds SQLite INTEGER".into())
        })?;
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT f.rel_path FROM work_file_changes f
                 JOIN works w ON w.id = f.work_id AND w.checkpoint_seq = f.rollback_checkpoint_seq
                 WHERE f.work_id = ?1 AND f.rollback_checkpoint_seq = ?2
                   AND w.checkpoint_sha256 = ?3 AND f.rolled_back = 1
                   AND f.rolled_back_at_ms IS NOT NULL
                 ORDER BY f.rel_path",
                )?;
                let rows = stmt.query_map(params![work_id, seq, digest], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    /// Called on Daemon startup: atomically transitions all previously in-flight Works
    /// (`queued`, `running`, `paused`, `waiting_approval`) to `interrupted_resumable`
    /// without silently auto-starting or touching disk (PRD §5.1).
    pub async fn mark_inflight_works_interrupted_resumable(&self) -> StorageResult<Vec<String>> {
        Ok(self
            .interrupt_inflight_works()
            .await?
            .into_iter()
            .map(|work| work.id)
            .collect())
    }

    /// Return only the routing fields needed to publish recovery, avoiding one full read per Work.
    pub async fn interrupt_inflight_works(&self) -> StorageResult<Vec<InterruptedWork>> {
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut stmt = tx.prepare(
                    "UPDATE works SET status = 'interrupted_resumable', updated_at_ms = ?1
                     WHERE status IN ('queued', 'running', 'paused', 'waiting_approval')
                     RETURNING id, project_id, parent_chat_id",
                )?;
                let rows = stmt.query_map(params![u64_to_i64(now)], |row| {
                    Ok(InterruptedWork {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        parent_chat_id: row.get(2)?,
                    })
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Work-Scoped File Change Ledger (Before/After Artifact IDs for CAS Rollback)
    // -----------------------------------------------------------------------

    pub async fn record_work_file_change(
        &self,
        input: RecordWorkFileChange,
    ) -> StorageResult<WorkFileChange> {
        let id = new_id("wfc");
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut insert = tx.prepare_cached(INSERT_FILE_CHANGE)?;
                insert_file_change(&mut insert, &id, &input, input.step_seq, now)?;

                Ok(WorkFileChange {
                    id,
                    work_id: input.work_id,
                    step_seq: input.step_seq,
                    rel_path: input.rel_path,
                    change_kind: input.change_kind,
                    before_artifact_id: input.before_artifact_id,
                    before_sha256: input.before_sha256,
                    after_artifact_id: input.after_artifact_id,
                    after_sha256: input.after_sha256,
                    rolled_back: false,
                    rolled_back_at_ms: None,
                    created_at_ms: now,
                })
            })
            .await
    }

    pub async fn list_work_file_changes(
        &self,
        work_id: &str,
        only_unrolled: bool,
    ) -> StorageResult<Vec<WorkFileChange>> {
        let work_id = work_id.to_string();
        self.db
            .read_interactive(move |conn| {
                let sql = if only_unrolled {
                    "SELECT id, work_id, step_seq, rel_path, change_kind,
                            before_artifact_id, before_sha256,
                            after_artifact_id, after_sha256,
                            rolled_back, rolled_back_at_ms, created_at_ms
                     FROM work_file_changes
                     WHERE work_id = ?1 AND rolled_back = 0
                     ORDER BY step_seq ASC, created_at_ms ASC"
                } else {
                    "SELECT id, work_id, step_seq, rel_path, change_kind,
                            before_artifact_id, before_sha256,
                            after_artifact_id, after_sha256,
                            rolled_back, rolled_back_at_ms, created_at_ms
                     FROM work_file_changes
                     WHERE work_id = ?1
                     ORDER BY step_seq ASC, created_at_ms ASC"
                };
                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query(params![work_id])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_file_change(row)?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn mark_file_changes_rolled_back(
        &self,
        work_id: &str,
        rel_paths: Option<Vec<String>>,
    ) -> StorageResult<usize> {
        let work_id = work_id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let count = match rel_paths {
                    None => tx.execute(
                        "UPDATE work_file_changes
                         SET rolled_back = 1, rolled_back_at_ms = ?2
                         WHERE work_id = ?1 AND rolled_back = 0",
                        params![work_id, u64_to_i64(now)],
                    )?,
                    Some(paths) => mark_rolled_back(tx, &work_id, &paths, None, now)?,
                };
                Ok(count)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Work Notifications (Subagent-to-Chat Inbox, PRD §4.1)
    // -----------------------------------------------------------------------

    pub async fn enqueue_work_notification(
        &self,
        input: CreateWorkNotification,
    ) -> StorageResult<WorkNotification> {
        let id = new_id("wnotif");
        let payload_json = serde_json::to_string(&input.payload)?;
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO work_notifications (
                        id, work_id, chat_id, batch_id, kind, status,
                        summary, payload_json, created_at_ms, delivered_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'unread', ?6, ?7, ?8, NULL)",
                    params![
                        id,
                        input.work_id,
                        input.chat_id,
                        input.batch_id,
                        input.kind.as_str(),
                        input.summary,
                        payload_json,
                        u64_to_i64(now),
                    ],
                )?;

                Ok(WorkNotification {
                    id,
                    work_id: input.work_id,
                    chat_id: input.chat_id,
                    batch_id: input.batch_id,
                    kind: input.kind,
                    status: WorkNotificationStatus::Unread,
                    summary: input.summary,
                    payload: input.payload,
                    created_at_ms: now,
                    delivered_at_ms: None,
                })
            })
            .await
    }

    pub async fn list_work_notifications(
        &self,
        chat_id: &str,
        status: Option<WorkNotificationStatus>,
        limit: usize,
    ) -> StorageResult<Vec<WorkNotification>> {
        let chat_id = chat_id.to_string();
        let limit = i64::try_from(limit.clamp(1, 200)).unwrap_or(200);
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, work_id, chat_id, batch_id, kind, status,
                            summary, payload_json, created_at_ms, delivered_at_ms
                     FROM work_notifications
                     WHERE chat_id = ?1 AND (?2 IS NULL OR status = ?2)
                     ORDER BY created_at_ms ASC
                     LIMIT ?3",
                )?;
                let mut rows = stmt.query(params![chat_id, status.map(|s| s.as_str()), limit])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_work_notification_sql(row)??);
                }
                Ok(out)
            })
            .await
    }

    pub async fn update_work_notification_status(
        &self,
        notification_id: &str,
        status: WorkNotificationStatus,
    ) -> StorageResult<bool> {
        let id = notification_id.to_string();
        let now = now_epoch_ms();
        let delivered = matches!(
            status,
            WorkNotificationStatus::Delivered | WorkNotificationStatus::Acknowledged
        );
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE work_notifications
                     SET status = ?2,
                         delivered_at_ms = CASE
                             WHEN ?3 = 1 AND delivered_at_ms IS NULL THEN ?4
                             ELSE delivered_at_ms
                         END
                     WHERE id = ?1",
                    params![id, status.as_str(), i64::from(delivered), u64_to_i64(now)],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Durable SSE Event Log (`event_log(seq)`)
    // -----------------------------------------------------------------------

    /// Return the durable head and whether a previous bus could have assigned
    /// the same numbers. Record the first boot before the bus can accept any
    /// publisher, including synchronous desktop callbacks outside Tokio.
    pub async fn begin_event_epoch(&self) -> StorageResult<(u64, bool)> {
        self.db
            .write_tx(|tx| {
                let latest: Option<i64> =
                    tx.query_row("SELECT MAX(seq) FROM event_log", [], |row| row.get(0))?;
                // Reuse the historical divergence marker, including on DBs
                // where a previous process wrote only an ephemeral delta.
                const KEY: &str = "runtime.event_bus.ephemeral_diverged";
                let seen = tx
                    .prepare("SELECT 1 FROM settings WHERE key = ?1")?
                    .exists([KEY])?;
                if !seen {
                    tx.prepare(
                        "INSERT INTO settings (key, value_json, updated_at_ms)
                         VALUES (?1, 'true', ?2)",
                    )?
                    .insert(params![KEY, u64_to_i64(now_epoch_ms())])?;
                }
                Ok((
                    latest.map(i64_to_u64).unwrap_or(0),
                    latest.is_some() || seen,
                ))
            })
            .await
    }

    /// Durably appends a protocol event and returns the fully sequenced `DaemonEventEnvelope`.
    pub async fn append_event(
        &self,
        scope: EventScope,
        event: EventMsg,
    ) -> StorageResult<DaemonEventEnvelope> {
        self.append_event_then(scope, event, std::convert::identity)
            .await
    }

    /// Complete the publication on the writer after commit or rollback, even
    /// if the original waiter was cancelled after admission. The callback must
    /// be short, synchronous and never wait on storage. Rejected input and a
    /// closed writer are reported without opening a transaction.
    pub async fn append_event_then<T, C>(
        &self,
        scope: EventScope,
        event: EventMsg,
        complete: C,
    ) -> T
    where
        T: Send + 'static,
        C: FnOnce(StorageResult<DaemonEventEnvelope>) -> T + Send + 'static,
    {
        if matches!(event, EventMsg::AgentReasoningDelta { .. }) {
            return complete(Err(StorageError::InvalidArgument(
                "reasoning deltas are live-only".into(),
            )));
        }
        let ts_ms = now_epoch_ms();
        let payload_json = match serde_json::to_string(&event) {
            Ok(json) => json,
            Err(error) => return complete(Err(error.into())),
        };
        let event_type = extract_event_type(&payload_json);
        self.db
            .write_tx_then(
                move |tx| insert_event(tx, scope, event, ts_ms, payload_json, &event_type),
                complete,
            )
            .await
    }

    /// A request or its winning decision and the SSE receipt share one commit.
    /// A duplicate or late request returns None without allocating a log sequence.
    pub async fn append_approval_then<T, C>(
        &self,
        view: PendingApprovalView,
        project_id: Option<String>,
        answer: Option<(ReviewDecision, Option<String>)>,
        complete: C,
    ) -> T
    where
        T: Send + 'static,
        C: FnOnce(StorageResult<Option<DaemonEventEnvelope>>) -> T + Send + 'static,
    {
        let ts_ms = now_epoch_ms();
        self.db
            .write_tx_then(
                move |tx| {
                    if !write_approval(tx, &view, answer.as_ref(), ts_ms)? {
                        return Ok(None);
                    }
                    // Only routing metadata. A projectless Work must stay projectless
                    // even when its parent Chat belongs to a project.
                    let project_id = match (project_id, &view.work_id, &view.chat_id) {
                        (Some(id), _, _) => Some(id),
                        (None, Some(id), _) => tx
                            .query_row("SELECT project_id FROM works WHERE id=?1", [id], |r| {
                                r.get(0)
                            })
                            .optional()?
                            .flatten(),
                        (None, None, Some(id)) => tx
                            .query_row("SELECT project_id FROM chats WHERE id=?1", [id], |r| {
                                r.get(0)
                            })
                            .optional()?
                            .flatten(),
                        _ => None,
                    };
                    let scope = EventScope {
                        project_id,
                        chat_id: view.chat_id,
                        work_id: view.work_id,
                        worker_id: None,
                    };
                    let (event, kind) = match answer {
                        None => (
                            EventMsg::ApprovalRequested {
                                approval_id: view.approval_id,
                                scope_id: view.scope_id,
                                call_id: view.call_id,
                                tool_name: view.tool_name,
                                reason: view.reason,
                                summary: view.summary,
                            },
                            "approval_requested",
                        ),
                        Some((decision, _)) => (
                            EventMsg::ApprovalResolved {
                                approval_id: view.approval_id,
                                scope_id: view.scope_id,
                                call_id: view.call_id,
                                decision,
                            },
                            "approval_resolved",
                        ),
                    };
                    let json = serde_json::to_string(&event)?;
                    insert_event(tx, scope, event, ts_ms, json, kind).map(Some)
                },
                complete,
            )
            .await
    }

    /// Replays durable SSE events strictly after `since_seq` with optional project/chat/work
    /// filtering, and computes `resync_required` when pruned gaps exist (PRD §2.4).
    pub async fn replay_events(
        &self,
        since_seq: u64,
        filter: EventReplayFilter,
    ) -> StorageResult<EventReplayPage> {
        let limit = i64::try_from(filter.limit.clamp(1, 1000)).unwrap_or(1000);
        self.db
            .read_interactive(move |conn| {
                // Keep both endpoints in one read snapshot. Separate scalar
                // lookups let SQLite seek to the edges instead of scanning
                // the entire log for a combined MIN/MAX on every replay page.
                let (min_seq, max_seq): (Option<i64>, Option<i64>) = conn.query_row(
                    "SELECT (SELECT MIN(seq) FROM event_log), (SELECT MAX(seq) FROM event_log)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let earliest_available_seq = min_seq.map(i64_to_u64).unwrap_or(0);
                let latest_seq = max_seq.map(i64_to_u64).unwrap_or(0);

                // Client asked for events after `since_seq`, but either we pruned past
                // `since_seq + 1` or the client's cursor is ahead of the current log head.
                let resync_required = since_seq > 0
                    && (since_seq > latest_seq
                        || earliest_available_seq > since_seq.saturating_add(1));

                let mut stmt = conn.prepare(
                    "SELECT seq, ts_ms, project_id, chat_id, work_id, worker_id, payload_json
                     FROM event_log
                     WHERE seq > ?1
                       AND (?2 IS NULL OR project_id = ?2)
                       AND (?3 IS NULL OR chat_id = ?3)
                       AND (?4 IS NULL OR work_id = ?4)
                     ORDER BY seq ASC
                     LIMIT ?5",
                )?;
                let mut rows = stmt.query(params![
                    u64_to_i64(since_seq),
                    filter.project_id,
                    filter.chat_id,
                    filter.work_id,
                    limit,
                ])?;
                let mut events = Vec::new();
                while let Some(row) = rows.next()? {
                    let seq = i64_to_u64(row.get(0)?);
                    let ts_ms = i64_to_u64(row.get(1)?);
                    let scope = EventScope {
                        project_id: row.get(2)?,
                        chat_id: row.get(3)?,
                        work_id: row.get(4)?,
                        worker_id: row.get(5)?,
                    };
                    let payload_json: String = row.get(6)?;
                    let event: EventMsg = serde_json::from_str(&payload_json)?;
                    if matches!(event, EventMsg::AgentReasoningDelta { .. }) {
                        // Legacy databases may contain events the live-only policy now forbids.
                        return Ok(EventReplayPage {
                            events: Vec::new(),
                            earliest_available_seq,
                            latest_seq,
                            resync_required: true,
                        });
                    }
                    events.push(DaemonEventEnvelope {
                        seq,
                        ts_ms,
                        scope,
                        event,
                    });
                }

                Ok(EventReplayPage {
                    events,
                    earliest_available_seq,
                    latest_seq,
                    resync_required,
                })
            })
            .await
    }

    pub async fn latest_event_seq(&self) -> StorageResult<u64> {
        self.db
            .read_interactive(move |conn| {
                let max_seq: Option<i64> = conn
                    .query_row("SELECT MAX(seq) FROM event_log", [], |r| r.get(0))
                    .optional()?
                    .flatten();
                Ok(max_seq.map(i64_to_u64).unwrap_or(0))
            })
            .await
    }

    /// Prunes durable events strictly older than `keep_from_seq` (for bounded disk retention).
    pub async fn prune_events_before(&self, keep_from_seq: u64) -> StorageResult<usize> {
        self.db
            .write_tx(move |tx| {
                let deleted = tx.execute(
                    "DELETE FROM event_log WHERE seq < ?1",
                    params![u64_to_i64(keep_from_seq)],
                )?;
                Ok(deleted)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Rehydratable Pending Approvals Persistence (PRD §6.4)
    // -----------------------------------------------------------------------

    pub async fn upsert_pending_approval(&self, view: PendingApprovalView) -> StorageResult<()> {
        self.db
            .write_tx(move |tx| write_approval(tx, &view, None, now_epoch_ms()).map(|_| ()))
            .await
    }

    /// Repair the audit row after an event log failure. This cannot overwrite
    /// a previous decision or authorize an operation.
    pub async fn record_approval_decision(
        &self,
        view: PendingApprovalView,
        decision: ReviewDecision,
        resolved_by: Option<String>,
    ) -> StorageResult<()> {
        self.db
            .write_tx(move |tx| {
                write_approval(tx, &view, Some(&(decision, resolved_by)), now_epoch_ms())
                    .map(|_| ())
            })
            .await
    }

    pub async fn list_pending_approvals(&self) -> StorageResult<Vec<PendingApprovalView>> {
        self.pending_approvals_in_scope(None).await
    }

    pub async fn pending_approvals_in_scope(
        &self,
        scope_id: Option<&str>,
    ) -> StorageResult<Vec<PendingApprovalView>> {
        let scope_id = scope_id.map(str::to_owned);
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT seq, approval_id, scope_id, call_id, work_id, chat_id,
                        capability, tool_name, reason, summary, created_at_ms
                 FROM approvals WHERE status='pending'
                   AND (?1 IS NULL OR COALESCE(work_id, scope_id)=?1) ORDER BY seq ASC",
                )?;
                let rows = stmt.query_map([scope_id], approval_row)?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// A missing waiter cannot authorize an action. Keep 404 and 409 distinct
    /// without rewriting the winning decision or scanning the entire FIFO.
    pub async fn pending_approval(&self, id: &str) -> StorageResult<Option<PendingApprovalView>> {
        let id = id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT seq, approval_id, scope_id, call_id, work_id, chat_id,
                        capability, tool_name, reason, summary, created_at_ms, status
                 FROM approvals WHERE approval_id=?1",
                )?;
                let mut rows = stmt.query([&id])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let status: String = row.get(11)?;
                if status != "pending" {
                    return Err(StorageError::Conflict {
                        entity: "approval",
                        id,
                        reason: format!("approval already resolved with status '{status}'"),
                    });
                }
                Ok(Some(approval_row(row)?))
            })
            .await
    }

    /// Atomically resolves a pending approval (`WHERE approval_id = ? AND status = 'pending'`),
    /// preventing duplicate multi-client race resolution across Desktop, CLI, and Mobile.
    pub async fn resolve_approval_atomic(
        &self,
        approval_id: &str,
        decision: ReviewDecision,
        resolved_by: Option<String>,
    ) -> StorageResult<ApprovalStatus> {
        let approval_id = approval_id.to_string();
        let new_status = decision_status(decision);
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE approvals
                     SET status = ?2, resolved_by = ?3, resolved_at_ms = ?4
                     WHERE approval_id = ?1 AND status = 'pending'",
                    params![
                        approval_id,
                        new_status.as_str(),
                        resolved_by,
                        u64_to_i64(now),
                    ],
                )?;
                if changed == 0 {
                    let existing: Option<String> = tx
                        .query_row(
                            "SELECT status FROM approvals WHERE approval_id = ?1",
                            params![approval_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    return match existing {
                        None => Err(StorageError::NotFound {
                            entity: "approval",
                            id: approval_id,
                        }),
                        Some(st) => Err(StorageError::Conflict {
                            entity: "approval",
                            id: approval_id,
                            reason: format!("approval already resolved with status '{st}'"),
                        }),
                    };
                }
                Ok(new_status)
            })
            .await
    }

    /// Lost evidence of the actual decision cannot establish an Abort. Only
    /// expire the same pending row, without emitting a fictitious receipt.
    pub async fn expire_pending_approval(&self, view: PendingApprovalView) -> StorageResult<()> {
        self.db
            .write_tx(move |tx| {
                let changed = tx
                    .prepare_cached(
                        "UPDATE approvals SET status='expired', resolved_at_ms=?2
                         WHERE approval_id=?1 AND status='pending' AND seq=?3 AND scope_id=?4
                           AND call_id=?5 AND work_id IS ?6 AND chat_id IS ?7",
                    )?
                    .execute(params![
                        view.approval_id,
                        u64_to_i64(now_epoch_ms()),
                        u64_to_i64(view.seq),
                        view.scope_id,
                        view.call_id,
                        view.work_id,
                        view.chat_id,
                    ])?;
                if changed == 0 {
                    let pending = tx
                        .prepare_cached(
                            "SELECT 1 FROM approvals WHERE approval_id=?1 AND status='pending'",
                        )?
                        .exists([&view.approval_id])?;
                    if pending {
                        return Err(StorageError::Conflict {
                            entity: "approval",
                            id: view.approval_id,
                            reason: "pending approval changed or expiry ignored".into(),
                        });
                    }
                }
                Ok(())
            })
            .await
    }

    /// Marks stale `pending` approvals as `expired` on daemon restart.
    pub async fn expire_all_pending_approvals(&self) -> StorageResult<usize> {
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE approvals
                     SET status = 'expired', resolved_at_ms = ?1
                     WHERE status = 'pending'",
                    params![u64_to_i64(now)],
                )?;
                Ok(changed)
            })
            .await
    }
}

/// Read in the same snapshot as the events. Detaching a project or parent
/// Chat must not expose events that still belong to its earlier scope.
fn event_owner(
    tx: &Transaction<'_>,
    work_id: &str,
) -> StorageResult<(Option<String>, Option<String>)> {
    tx.query_row(
        "SELECT project_id, parent_chat_id FROM works w
         WHERE id = ?1 AND (parent_chat_id IS NULL OR EXISTS (
             SELECT 1 FROM chats c
             WHERE c.id = w.parent_chat_id AND c.temporary = 0
         ))",
        [work_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| StorageError::NotFound {
        entity: "work",
        id: work_id.to_owned(),
    })
}

fn insert_event(
    tx: &Transaction<'_>,
    scope: EventScope,
    event: EventMsg,
    ts_ms: u64,
    payload_json: String,
    event_type: &str,
) -> StorageResult<DaemonEventEnvelope> {
    let (scope_kind, scope_id) = derive_primary_scope(&scope);
    let mut insert = tx.prepare_cached(
        "INSERT INTO event_log (
            ts_ms, scope_kind, scope_id, project_id, chat_id,
            work_id, worker_id, event_type, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    // Require exactly one insert. An ignored statement can
    // otherwise reuse an unrelated last_insert_rowid().
    let seq = insert.insert(params![
        u64_to_i64(ts_ms),
        scope_kind,
        scope_id,
        scope.project_id,
        scope.chat_id,
        scope.work_id,
        scope.worker_id,
        event_type,
        payload_json,
    ])?;
    Ok(DaemonEventEnvelope {
        seq: i64_to_u64(seq),
        ts_ms,
        scope,
        event,
    })
}

fn decision_status(decision: ReviewDecision) -> ApprovalStatus {
    match decision {
        ReviewDecision::Approved => ApprovalStatus::Approved,
        ReviewDecision::ApprovedForSession => ApprovalStatus::ApprovedForSession,
        ReviewDecision::Denied => ApprovalStatus::Denied,
        ReviewDecision::Abort => ApprovalStatus::Aborted,
    }
}

fn approval_row(row: &Row<'_>) -> rusqlite::Result<PendingApprovalView> {
    Ok(PendingApprovalView {
        seq: i64_to_u64(row.get(0)?),
        approval_id: row.get(1)?,
        scope_id: row.get(2)?,
        call_id: row.get(3)?,
        work_id: row.get(4)?,
        chat_id: row.get(5)?,
        capability: row.get(6)?,
        tool_name: row.get(7)?,
        reason: row.get(8)?,
        summary: row.get(9)?,
        created_at_ms: i64_to_u64(row.get(10)?),
    })
}

fn write_approval(
    tx: &Transaction<'_>,
    view: &PendingApprovalView,
    answer: Option<&(ReviewDecision, Option<String>)>,
    now: u64,
) -> StorageResult<bool> {
    let existing = tx
        .prepare_cached("SELECT status FROM approvals WHERE approval_id=?1")?
        .query_row([&view.approval_id], |row| row.get::<_, String>(0))
        .optional()?;
    let (status, resolved_by, resolved_at) = match answer {
        Some((decision, actor)) => (
            decision_status(*decision),
            actor.as_deref(),
            Some(u64_to_i64(now)),
        ),
        None => (ApprovalStatus::Pending, None, None),
    };
    if let Some(previous) = existing {
        if answer.is_none() || previous != "pending" {
            return Ok(false);
        }
        let changed = tx
            .prepare_cached(
                "UPDATE approvals SET status=?2, resolved_by=?3, resolved_at_ms=?4
             WHERE approval_id=?1 AND status='pending' AND seq=?5 AND scope_id=?6
             AND call_id=?7 AND work_id IS ?8 AND chat_id IS ?9",
            )?
            .execute(params![
                view.approval_id,
                status.as_str(),
                resolved_by,
                resolved_at,
                u64_to_i64(view.seq),
                view.scope_id,
                view.call_id,
                view.work_id,
                view.chat_id
            ])?;
        if changed != 1 {
            return Err(StorageError::Conflict {
                entity: "approval",
                id: view.approval_id.clone(),
                reason: "pending approval identity changed or update ignored".into(),
            });
        }
    } else {
        // An answer can win before the bridge first sees the request. Insert
        // the actual terminal audit record directly, never a synthetic pending.
        tx.prepare_cached(
            "INSERT INTO approvals (approval_id,seq,scope_id,work_id,chat_id,call_id,
             capability,tool_name,reason,summary,status,created_at_ms,resolved_by,resolved_at_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        )?
        .insert(params![
            view.approval_id,
            u64_to_i64(view.seq),
            view.scope_id,
            view.work_id,
            view.chat_id,
            view.call_id,
            view.capability,
            view.tool_name,
            view.reason,
            view.summary,
            status.as_str(),
            u64_to_i64(view.created_at_ms),
            resolved_by,
            resolved_at
        ])?;
    }
    Ok(true)
}

fn write_checkpoint(
    tx: &Transaction<'_>,
    work_id: &str,
    ckpt: &WorkCheckpointUpdate,
    rollback: RollbackState<'_>,
    now: u64,
) -> StorageResult<()> {
    let seq = i64::try_from(ckpt.checkpoint_seq).map_err(|_| {
        StorageError::InvalidArgument("checkpoint sequence exceeds SQLite INTEGER".into())
    })?;
    let usage_json = ckpt.usage.as_ref().map(serde_json::to_string).transpose()?;
    let rollback_fingerprint = match rollback {
        RollbackState::Complete(fingerprint) => Some(fingerprint),
        _ => None,
    };
    // Only a new checkpoint may supersede a post-rollback fingerprint. Replaying
    // an existing checkpoint can fill missing values but cannot undo a rollback.
    let changed = tx.execute(
        "UPDATE works SET
            checkpoint_seq = ?2,
            checkpoint_artifact_id = COALESCE(?3, CASE WHEN checkpoint_seq = ?2 THEN checkpoint_artifact_id END),
            checkpoint_path = COALESCE(?4, CASE WHEN checkpoint_seq = ?2 THEN checkpoint_path END),
            checkpoint_sha256 = COALESCE(?5, CASE WHEN checkpoint_seq = ?2 THEN checkpoint_sha256 END),
            workspace_fingerprint = CASE
                WHEN ?11 THEN NULL
                WHEN ?6 IS NULL AND checkpoint_seq = ?2 AND phase = 'rollback_review_required'
                    THEN workspace_fingerprint
                ELSE COALESCE(?6,
                CASE WHEN checkpoint_seq = ?2 THEN workspace_fingerprint END,
                ?7, workspace_fingerprint) END,
            phase = CASE
                WHEN ?11 THEN 'rollback_review_required'
                WHEN checkpoint_seq = ?2 AND phase = 'rollback_review_required' THEN phase
                ELSE COALESCE(?8, phase) END,
            usage_json = COALESCE(?9, usage_json),
            updated_at_ms = ?10
         WHERE id = ?1 AND (checkpoint_seq < ?2 OR
            (checkpoint_seq = ?2 AND (checkpoint_sha256 IS NULL OR ?5 IS NULL OR checkpoint_sha256 = ?5)))",
        params![
            work_id,
            seq,
            ckpt.checkpoint_artifact_id,
            ckpt.checkpoint_path,
            ckpt.checkpoint_sha256,
            rollback_fingerprint,
            ckpt.workspace_fingerprint,
            ckpt.phase,
            usage_json,
            u64_to_i64(now),
            matches!(rollback, RollbackState::Partial),
        ],
    )?;
    if changed == 0 {
        let exists = tx
            .prepare("SELECT 1 FROM works WHERE id = ?1")?
            .exists([work_id])?;
        if !exists {
            return Err(StorageError::NotFound {
                entity: "work",
                id: work_id.to_owned(),
            });
        }
        return Err(StorageError::Conflict {
            entity: "work",
            id: work_id.to_owned(),
            reason: format!("checkpoint {seq} is stale or has a conflicting checksum"),
        });
    }
    Ok(())
}

const INSERT_FILE_CHANGE: &str = "INSERT INTO work_file_changes (
    id, work_id, step_seq, rel_path, change_kind, before_artifact_id, before_sha256,
    after_artifact_id, after_sha256, rolled_back, rolled_back_at_ms, created_at_ms
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, ?10)";

fn insert_file_change(
    insert: &mut rusqlite::Statement<'_>,
    id: &str,
    input: &RecordWorkFileChange,
    seq: u64,
    now: u64,
) -> StorageResult<()> {
    let seq = i64::try_from(seq).map_err(|_| {
        StorageError::InvalidArgument("file change sequence exceeds SQLite INTEGER".into())
    })?;
    insert.execute(params![
        id,
        input.work_id,
        seq,
        input.rel_path,
        input.change_kind.as_str(),
        input.before_artifact_id,
        input.before_sha256,
        input.after_artifact_id,
        input.after_sha256,
        u64_to_i64(now),
    ])?;
    Ok(())
}

fn reconcile_file_changes(
    tx: &Transaction<'_>,
    work_id: &str,
    changes: &[RecordWorkFileChange],
    rollback_paths: &[String],
    checkpoint: &WorkCheckpointUpdate,
    now: u64,
) -> StorageResult<()> {
    let mut indices = HashMap::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        let path = &change.rel_path;
        if change.work_id != work_id
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || std::path::Path::new(path).has_root()
            || (cfg!(windows) && path.contains('\\'))
            || indices.insert(path.as_bytes(), index).is_some()
        {
            return Err(StorageError::InvalidArgument(
                "expected a complete ledger with unique relative paths for this Work".into(),
            ));
        }
    }
    let mut selected = HashSet::with_capacity(rollback_paths.len());
    for path in rollback_paths {
        if !indices.contains_key(path.as_bytes()) || !selected.insert(path) {
            return Err(StorageError::InvalidArgument(
                "rollback paths must be a unique subset of the checkpoint ledger".into(),
            ));
        }
    }

    // Older batches restarted step_seq at 1 in path order: a later entry can
    // have a smaller step number. Track insertion order among surviving rows
    // without sorting or copying the ledger's paths, hashes and artifact IDs.
    let mut latest = vec![None; changes.len()];
    let mut obsolete = Vec::new();
    let mut last_step = 0;
    {
        let mut stmt = tx.prepare_cached(
            "SELECT rowid, step_seq, rolled_back, rel_path, change_kind,
                    before_artifact_id, before_sha256, after_artifact_id, after_sha256,
                    rollback_checkpoint_seq
             FROM work_file_changes WHERE work_id = ?1",
        )?;
        let mut rows = stmt.query([work_id])?;
        while let Some(row) = rows.next()? {
            let rowid = row.get::<_, i64>(0)?;
            last_step = last_step.max(i64_to_u64(row.get(1)?));
            let ValueRef::Text(path) = row.get_ref(3)? else {
                return Err(StorageError::InvalidArgument(
                    "invalid stored ledger path".into(),
                ));
            };
            if let Some(&index) = indices.get(path)
                && latest[index].is_none_or(|(prior, _)| prior < rowid)
            {
                if let Some((prior, true)) = latest[index] {
                    // DELETE below is guarded against removing rollback history.
                    obsolete.push(prior);
                }
                let change = &changes[index];
                // A verified net ledger drops undone entries before running.
                // The same bytes in a later verified checkpoint are a new write.
                // Unbound legacy projections cannot establish that distinction.
                let rolled: bool = row.get(2)?;
                let binding: Option<i64> = row.get(9)?;
                let same_projection = !rolled
                    || binding == Some(u64_to_i64(checkpoint.checkpoint_seq))
                    || (binding.is_none() && !selected.contains(&change.rel_path));
                let matches = same_projection
                    && row.get_ref(4)? == ValueRef::from(change.change_kind.as_str())
                    && row.get_ref(5)? == ValueRef::from(change.before_artifact_id.as_deref())
                    && row.get_ref(6)? == ValueRef::from(change.before_sha256.as_deref())
                    && row.get_ref(7)? == ValueRef::from(change.after_artifact_id.as_deref())
                    && row.get_ref(8)? == ValueRef::from(change.after_sha256.as_deref());
                latest[index] = Some((rowid, matches));
                if matches {
                    continue;
                }
            }
            // Keep true rollback history. A superseded or net-zero projection
            // is not evidence that a disk rollback happened.
            if !row.get::<_, bool>(2)? {
                obsolete.push(rowid);
            }
        }
    }
    if !obsolete.is_empty() {
        let mut delete = tx.prepare_cached(
            "DELETE FROM work_file_changes WHERE work_id = ?1 AND rowid = ?2 AND rolled_back = 0",
        )?;
        for rowid in obsolete {
            delete.execute(params![work_id, rowid])?;
        }
    }
    let mut insert = tx.prepare_cached(INSERT_FILE_CHANGE)?;
    for (change, prior) in changes.iter().zip(latest) {
        if !matches!(prior, Some((_, true))) {
            last_step += 1;
            insert_file_change(&mut insert, &new_id("wfc"), change, last_step, now)?;
        }
    }
    let seq = checkpoint
        .checkpoint_sha256
        .as_ref()
        .map(|_| u64_to_i64(checkpoint.checkpoint_seq));
    mark_rolled_back(tx, work_id, rollback_paths, seq, now)?;
    Ok(())
}

fn mark_rolled_back(
    tx: &Transaction<'_>,
    work_id: &str,
    paths: &[String],
    checkpoint_seq: Option<i64>,
    now: u64,
) -> StorageResult<usize> {
    let mut stmt = tx.prepare_cached(
        "UPDATE work_file_changes SET rolled_back = 1, rolled_back_at_ms = ?3, rollback_checkpoint_seq = ?4
         WHERE work_id = ?1 AND rel_path = ?2 AND rolled_back = 0",
    )?;
    let mut total = 0;
    for path in paths {
        total += stmt.execute(params![work_id, path, u64_to_i64(now), checkpoint_seq])?;
    }
    Ok(total)
}

fn derive_primary_scope(scope: &EventScope) -> (&'static str, String) {
    if let Some(ref wid) = scope.work_id {
        ("work", wid.clone())
    } else if let Some(ref cid) = scope.chat_id {
        ("chat", cid.clone())
    } else if let Some(ref pid) = scope.project_id {
        ("project", pid.clone())
    } else {
        ("global", String::new())
    }
}

fn extract_event_type(payload_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(payload_json)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

fn row_to_work_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<WorkRecord>> {
    let id: String = row.get(0)?;
    let project_id: Option<String> = row.get(1)?;
    let parent_chat_id: Option<String> = row.get(2)?;
    let parent_node_id: Option<String> = row.get(3)?;
    let title: String = row.get(4)?;
    let prompt: String = row.get(5)?;
    let tier_str: String = row.get(6)?;
    let effort_str: Option<String> = row.get(7)?;
    let budget_json: String = row.get(8)?;
    let status_str: String = row.get(9)?;
    let phase: String = row.get(10)?;
    let callback_str: String = row.get(11)?;
    let workdir: Option<String> = row.get(12)?;
    let workspace_fingerprint: Option<String> = row.get(13)?;
    let checkpoint_seq = i64_to_u64(row.get(14)?);
    let checkpoint_artifact_id: Option<String> = row.get(15)?;
    let checkpoint_path: Option<String> = row.get(16)?;
    let checkpoint_sha256: Option<String> = row.get(17)?;
    let usage_json: String = row.get(18)?;
    let summary: Option<String> = row.get(19)?;
    let result_json: Option<String> = row.get(20)?;
    let error_message: Option<String> = row.get(21)?;
    let pinned = row.get::<_, i64>(22)? != 0;
    let archived = row.get::<_, i64>(23)? != 0;
    let created_at_ms = i64_to_u64(row.get(24)?);
    let updated_at_ms = i64_to_u64(row.get(25)?);
    let finished_at_ms: Option<i64> = row.get(26)?;
    let provider_id: Option<String> = row.get(27)?;
    let model_id: Option<String> = row.get(28)?;
    let permission_tier: Option<String> = row.get(29)?;
    let max_permission_tier: Option<String> = row.get(30)?;
    let permission_revision = i64_to_u64(row.get(31)?);

    let parse = (|| -> StorageResult<WorkRecord> {
        let model_override = match (provider_id, model_id) {
            (None, None) => None,
            (Some(provider_id), Some(model_id)) => Some(WorkModelSelection {
                provider_id,
                model_id,
            }),
            _ => {
                return Err(StorageError::IntegrityMismatch {
                    id,
                    expected: "both or neither Work model identifiers".into(),
                    actual: "incomplete Work model override".into(),
                });
            }
        };
        let budget_mode = serde_json::from_str(&budget_json)?;
        let usage = if usage_json.trim() == "{}" {
            TokenUsage::default()
        } else {
            serde_json::from_str(&usage_json)?
        };
        let result = result_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(WorkRecord {
            id,
            project_id,
            parent_chat_id,
            parent_node_id,
            title,
            prompt,
            execution_tier: parse_execution_tier(&tier_str),
            permission_tier: permission_tier.as_deref().map(parse_permission_tier),
            max_permission_tier: max_permission_tier.as_deref().map(parse_permission_tier),
            permission_revision,
            model_override,
            reasoning_effort: parse_reasoning_effort(effort_str),
            budget_mode,
            status: WorkStatus::parse(&status_str).unwrap_or(WorkStatus::Queued),
            phase,
            callback_policy: WorkCallbackPolicy::parse(&callback_str),
            workdir,
            workspace_fingerprint,
            checkpoint_seq,
            checkpoint_artifact_id,
            checkpoint_path,
            checkpoint_sha256,
            usage,
            summary,
            result,
            error_message,
            pinned,
            archived,
            created_at_ms,
            updated_at_ms,
            finished_at_ms: finished_at_ms.map(i64_to_u64),
        })
    })();

    Ok(parse)
}

fn row_to_file_change(row: &Row<'_>) -> rusqlite::Result<WorkFileChange> {
    let kind_str: String = row.get(4)?;
    let rolled_at: Option<i64> = row.get(10)?;
    Ok(WorkFileChange {
        id: row.get(0)?,
        work_id: row.get(1)?,
        step_seq: i64_to_u64(row.get(2)?),
        rel_path: row.get(3)?,
        change_kind: FileChangeKind::parse(&kind_str).unwrap_or(FileChangeKind::Modified),
        before_artifact_id: row.get(5)?,
        before_sha256: row.get(6)?,
        after_artifact_id: row.get(7)?,
        after_sha256: row.get(8)?,
        rolled_back: row.get::<_, i64>(9)? != 0,
        rolled_back_at_ms: rolled_at.map(i64_to_u64),
        created_at_ms: i64_to_u64(row.get(11)?),
    })
}

fn row_to_work_notification_sql(
    row: &Row<'_>,
) -> rusqlite::Result<StorageResult<WorkNotification>> {
    let id: String = row.get(0)?;
    let work_id: String = row.get(1)?;
    let chat_id: String = row.get(2)?;
    let batch_id: Option<String> = row.get(3)?;
    let kind = WorkNotificationKind::parse(&row.get::<_, String>(4)?);
    let status = WorkNotificationStatus::parse(&row.get::<_, String>(5)?);
    let summary: String = row.get(6)?;
    let payload_json: String = row.get(7)?;
    let created_at_ms = i64_to_u64(row.get(8)?);
    let delivered_at_ms: Option<i64> = row.get(9)?;

    Ok(serde_json::from_str(&payload_json)
        .map(|payload| WorkNotification {
            id,
            work_id,
            chat_id,
            batch_id,
            kind,
            status,
            summary,
            payload,
            created_at_ms,
            delivered_at_ms: delivered_at_ms.map(i64_to_u64),
        })
        .map_err(StorageError::from))
}
