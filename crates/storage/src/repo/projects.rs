use openo1_protocol::CapabilityPolicy;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;

use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::fts::delete_fts_document;
use crate::fts::upsert_fts_document;
use crate::models::CreateProject;
use crate::models::CreateProjectMemory;
use crate::models::MemoryStatus;
use crate::models::Project;
use crate::models::ProjectMemory;
use crate::models::RecallEntityKind;
use crate::models::UpdateProject;
use crate::models::UpdateProjectMemory;
use crate::models::WorkspaceMode;
use crate::models::WriteActor;
use crate::models::parse_permission_tier;
use crate::models::permission_tier_to_str;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

/// Repository for L1 `projects` and Work-isolated `project_memories`.
#[derive(Clone)]
pub struct ProjectsRepo {
    db: DbEngine,
}

impl ProjectsRepo {
    pub fn new(db: DbEngine) -> Self {
        Self { db }
    }

    pub async fn create_project(&self, input: CreateProject) -> StorageResult<Project> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(StorageError::InvalidArgument(
                "project name cannot be empty".to_string(),
            ));
        }
        validate_workspace_binding(input.workspace_mode, input.workspace_path.as_deref())?;

        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("proj"));
        let mut policy = input
            .capability_policy
            .unwrap_or_else(|| CapabilityPolicy::from_tier(input.permission_tier));
        policy.permission_tier = input.permission_tier;
        let policy_json = serde_json::to_string(&policy)?;
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO projects (
                        id, name, description, workspace_mode, workspace_path,
                        permission_tier, capability_policy_json, pinned, archived,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9)",
                    params![
                        id,
                        name,
                        input.description,
                        input.workspace_mode.as_str(),
                        input.workspace_path,
                        permission_tier_to_str(input.permission_tier),
                        policy_json,
                        i64::from(input.pinned),
                        u64_to_i64(now),
                    ],
                )?;

                Ok(Project {
                    id,
                    name,
                    description: input.description,
                    workspace_mode: input.workspace_mode,
                    workspace_path: input.workspace_path,
                    permission_tier: input.permission_tier,
                    capability_policy: policy,
                    pinned: input.pinned,
                    archived: false,
                    created_at_ms: now,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn get_project(&self, id: &str) -> StorageResult<Option<Project>> {
        let id = id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, name, description, workspace_mode, workspace_path,
                            permission_tier, capability_policy_json, pinned, archived,
                            created_at_ms, updated_at_ms
                     FROM projects WHERE id = ?1",
                    params![id],
                    row_to_project_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    pub async fn list_projects(&self, include_archived: bool) -> StorageResult<Vec<Project>> {
        self.db
            .read_interactive(move |conn| {
                let sql = if include_archived {
                    "SELECT id, name, description, workspace_mode, workspace_path,
                            permission_tier, capability_policy_json, pinned, archived,
                            created_at_ms, updated_at_ms
                     FROM projects
                     ORDER BY archived ASC, pinned DESC, updated_at_ms DESC"
                } else {
                    "SELECT id, name, description, workspace_mode, workspace_path,
                            permission_tier, capability_policy_json, pinned, archived,
                            created_at_ms, updated_at_ms
                     FROM projects
                     WHERE archived = 0
                     ORDER BY pinned DESC, updated_at_ms DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_project_sql(row)??);
                }
                Ok(out)
            })
            .await
    }

    pub async fn update_project(&self, id: &str, patch: UpdateProject) -> StorageResult<Project> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut proj = tx
                    .query_row(
                        "SELECT id, name, description, workspace_mode, workspace_path,
                                permission_tier, capability_policy_json, pinned, archived,
                                created_at_ms, updated_at_ms
                         FROM projects WHERE id = ?1",
                        params![id],
                        row_to_project_sql,
                    )
                    .optional()?
                    .transpose()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "project",
                        id: id.clone(),
                    })?;

                if let Some(name) = patch.name {
                    let trimmed = name.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(StorageError::InvalidArgument(
                            "project name cannot be empty".to_string(),
                        ));
                    }
                    proj.name = trimmed;
                }
                if let Some(desc) = patch.description {
                    proj.description = desc;
                }
                if let Some(mode) = patch.workspace_mode {
                    proj.workspace_mode = mode;
                    if mode == WorkspaceMode::None && patch.workspace_path.is_none() {
                        proj.workspace_path = None;
                    }
                }
                if let Some(path_opt) = patch.workspace_path {
                    proj.workspace_path = path_opt;
                }
                validate_workspace_binding(proj.workspace_mode, proj.workspace_path.as_deref())?;

                if let Some(tier) = patch.permission_tier {
                    proj.permission_tier = tier;
                    if patch.capability_policy.is_none() {
                        proj.capability_policy = CapabilityPolicy::from_tier(tier);
                    }
                }
                if let Some(mut policy) = patch.capability_policy {
                    policy.permission_tier = proj.permission_tier;
                    proj.capability_policy = policy;
                }
                if let Some(pinned) = patch.pinned {
                    proj.pinned = pinned;
                }
                if let Some(archived) = patch.archived {
                    proj.archived = archived;
                }
                proj.updated_at_ms = now;

                let policy_json = serde_json::to_string(&proj.capability_policy)?;
                tx.execute(
                    "UPDATE projects SET
                        name = ?2,
                        description = ?3,
                        workspace_mode = ?4,
                        workspace_path = ?5,
                        permission_tier = ?6,
                        capability_policy_json = ?7,
                        pinned = ?8,
                        archived = ?9,
                        updated_at_ms = ?10
                     WHERE id = ?1",
                    params![
                        proj.id,
                        proj.name,
                        proj.description,
                        proj.workspace_mode.as_str(),
                        proj.workspace_path,
                        permission_tier_to_str(proj.permission_tier),
                        policy_json,
                        i64::from(proj.pinned),
                        i64::from(proj.archived),
                        u64_to_i64(proj.updated_at_ms),
                    ],
                )?;

                Ok(proj)
            })
            .await
    }

    pub async fn delete_project(&self, id: &str) -> StorageResult<bool> {
        let id = id.to_string();
        self.db
            .write_tx(move |tx| {
                // Clean up FTS entries for cascading project_memories first.
                let mut stmt =
                    tx.prepare("SELECT id FROM project_memories WHERE project_id = ?1")?;
                let mem_ids: Vec<String> = stmt
                    .query_map(params![id], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                for mid in mem_ids {
                    delete_fts_document(tx, RecallEntityKind::ProjectMemory.as_str(), &mid)?;
                }
                // The version chain has an immediate RESTRICT edge. Unlink
                // this project's versions before the cascade visits older rows.
                tx.execute(
                    "UPDATE project_memories SET previous_version_id = NULL
                     WHERE project_id = ?1 AND previous_version_id IS NOT NULL",
                    params![id],
                )?;
                let changed = tx.execute("DELETE FROM projects WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Project Memories (Strictly Work-scoped, isolated from personal memories)
    // -----------------------------------------------------------------------

    pub async fn create_project_memory(
        &self,
        input: CreateProjectMemory,
    ) -> StorageResult<ProjectMemory> {
        if input.content.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "project memory content cannot be empty".to_string(),
            ));
        }
        let id = new_id("pmem");
        let chain_id = id.clone();
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM projects WHERE id = ?1",
                        params![input.project_id],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !exists {
                    return Err(StorageError::NotFound {
                        entity: "project",
                        id: input.project_id,
                    });
                }

                tx.execute(
                    "INSERT INTO project_memories (
                        id, chain_id, previous_version_id, project_id, category,
                        title, content, status, version, user_locked, source_work_id,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, 'active', 1, ?7, ?8, ?9, ?9)",
                    params![
                        id,
                        chain_id,
                        input.project_id,
                        input.category,
                        input.title,
                        input.content,
                        i64::from(input.user_locked),
                        input.source_work_id,
                        u64_to_i64(now),
                    ],
                )?;

                upsert_fts_document(
                    tx,
                    RecallEntityKind::ProjectMemory.as_str(),
                    &id,
                    &input.project_id,
                    &input.category,
                    &input.title,
                    &input.content,
                )?;

                Ok(ProjectMemory {
                    id,
                    chain_id,
                    previous_version_id: None,
                    project_id: input.project_id,
                    category: input.category,
                    title: input.title,
                    content: input.content,
                    status: MemoryStatus::Active,
                    version: 1,
                    user_locked: input.user_locked,
                    source_work_id: input.source_work_id,
                    created_at_ms: now,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn list_project_memories(
        &self,
        project_id: &str,
        include_inactive: bool,
    ) -> StorageResult<Vec<ProjectMemory>> {
        let project_id = project_id.to_string();
        self.db
            .read_interactive(move |conn| {
                let sql = if include_inactive {
                    "SELECT id, chain_id, previous_version_id, project_id, category,
                            title, content, status, version, user_locked, source_work_id,
                            created_at_ms, updated_at_ms
                     FROM project_memories
                     WHERE project_id = ?1
                     ORDER BY updated_at_ms DESC, id ASC"
                } else {
                    "SELECT id, chain_id, previous_version_id, project_id, category,
                            title, content, status, version, user_locked, source_work_id,
                            created_at_ms, updated_at_ms
                     FROM project_memories
                     WHERE project_id = ?1 AND status = 'active'
                     ORDER BY created_at_ms ASC, id ASC"
                };
                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query(params![project_id])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_project_memory(row)?);
                }
                Ok(out)
            })
            .await
    }

    /// Append-Only CAS update for a project memory.
    pub async fn update_project_memory_cas(
        &self,
        id: &str,
        actor: WriteActor,
        patch: UpdateProjectMemory,
    ) -> StorageResult<ProjectMemory> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let current = tx
                    .query_row(
                        "SELECT id, chain_id, previous_version_id, project_id, category,
                                title, content, status, version, user_locked, source_work_id,
                                created_at_ms, updated_at_ms
                         FROM project_memories WHERE id = ?1",
                        params![id],
                        row_to_project_memory,
                    )
                    .optional()?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "project_memory",
                        id: id.clone(),
                    })?;

                if current.status != MemoryStatus::Active {
                    return Err(StorageError::Conflict {
                        entity: "project_memory",
                        id,
                        reason: format!("memory is {:?}, not active", current.status),
                    });
                }
                if actor != WriteActor::User && current.user_locked {
                    return Err(StorageError::Locked {
                        entity: "project_memory",
                        id,
                        reason: "project memory is user_locked".to_string(),
                    });
                }

                let changed = if actor == WriteActor::User {
                    tx.execute(
                        "UPDATE project_memories
                         SET status = 'superseded', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active'",
                        params![id, u64_to_i64(patch.expected_version), u64_to_i64(now)],
                    )?
                } else {
                    tx.execute(
                        "UPDATE project_memories
                         SET status = 'superseded', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active' AND user_locked = 0",
                        params![id, u64_to_i64(patch.expected_version), u64_to_i64(now)],
                    )?
                };
                if changed == 0 {
                    return Err(StorageError::Conflict {
                        entity: "project_memory",
                        id,
                        reason: format!(
                            "version mismatch: expected {}, actual {}",
                            patch.expected_version, current.version
                        ),
                    });
                }

                delete_fts_document(tx, RecallEntityKind::ProjectMemory.as_str(), &current.id)?;

                let new_row_id = new_id("pmem");
                let next_version = current.version.saturating_add(1);
                let category = patch.category.unwrap_or(current.category);
                let title = patch.title.unwrap_or(current.title);
                let content = patch.content.unwrap_or(current.content);
                let user_locked = if actor == WriteActor::User {
                    patch.user_locked.unwrap_or(current.user_locked)
                } else {
                    current.user_locked
                };

                tx.execute(
                    "INSERT INTO project_memories (
                        id, chain_id, previous_version_id, project_id, category,
                        title, content, status, version, user_locked, source_work_id,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?9, ?10, ?11, ?12)",
                    params![
                        new_row_id,
                        current.chain_id,
                        current.id,
                        current.project_id,
                        category,
                        title,
                        content,
                        u64_to_i64(next_version),
                        i64::from(user_locked),
                        current.source_work_id,
                        u64_to_i64(current.created_at_ms),
                        u64_to_i64(now),
                    ],
                )?;

                upsert_fts_document(
                    tx,
                    RecallEntityKind::ProjectMemory.as_str(),
                    &new_row_id,
                    &current.project_id,
                    &category,
                    &title,
                    &content,
                )?;

                Ok(ProjectMemory {
                    id: new_row_id,
                    chain_id: current.chain_id,
                    previous_version_id: Some(current.id),
                    project_id: current.project_id,
                    category,
                    title,
                    content,
                    status: MemoryStatus::Active,
                    version: next_version,
                    user_locked,
                    source_work_id: current.source_work_id,
                    created_at_ms: current.created_at_ms,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn delete_project_memory_cas(
        &self,
        id: &str,
        expected_version: u64,
        actor: WriteActor,
    ) -> StorageResult<()> {
        let id = id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let current: Option<(String, i64, i64)> = tx
                    .query_row(
                        "SELECT status, version, user_locked FROM project_memories WHERE id = ?1",
                        params![id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((status, ver, locked)) = current else {
                    return Err(StorageError::NotFound {
                        entity: "project_memory",
                        id,
                    });
                };
                if status != "active" {
                    return Err(StorageError::Conflict {
                        entity: "project_memory",
                        id,
                        reason: format!("memory is '{status}', not active"),
                    });
                }
                if actor != WriteActor::User && locked != 0 {
                    return Err(StorageError::Locked {
                        entity: "project_memory",
                        id,
                        reason: "project memory is user_locked".to_string(),
                    });
                }
                let changed = if actor == WriteActor::User {
                    tx.execute(
                        "UPDATE project_memories SET status = 'deleted', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active'",
                        params![id, u64_to_i64(expected_version), u64_to_i64(now)],
                    )?
                } else {
                    tx.execute(
                        "UPDATE project_memories SET status = 'deleted', updated_at_ms = ?3
                         WHERE id = ?1 AND version = ?2 AND status = 'active' AND user_locked = 0",
                        params![id, u64_to_i64(expected_version), u64_to_i64(now)],
                    )?
                };
                if changed == 0 {
                    return Err(StorageError::Conflict {
                        entity: "project_memory",
                        id,
                        reason: format!(
                            "version mismatch: expected {expected_version}, actual {ver}"
                        ),
                    });
                }
                delete_fts_document(tx, RecallEntityKind::ProjectMemory.as_str(), &id)?;
                Ok(())
            })
            .await
    }
}

fn validate_workspace_binding(mode: WorkspaceMode, path: Option<&str>) -> StorageResult<()> {
    match mode {
        WorkspaceMode::BoundLocalDir => {
            if path.is_none_or(|p| p.trim().is_empty()) {
                return Err(StorageError::InvalidArgument(
                    "bound_local_dir workspace_mode requires a non-empty workspace_path"
                        .to_string(),
                ));
            }
        }
        WorkspaceMode::None => {
            if path.is_some_and(|p| !p.trim().is_empty()) {
                return Err(StorageError::InvalidArgument(
                    "workspace_mode 'none' must not specify a workspace_path".to_string(),
                ));
            }
        }
        WorkspaceMode::ManagedSandbox => {}
    }
    Ok(())
}

fn row_to_project_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<Project>> {
    let mode_str: String = row.get(3)?;
    let tier_str: String = row.get(5)?;
    let policy_json: String = row.get(6)?;
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let description: String = row.get(2)?;
    let workspace_path: Option<String> = row.get(4)?;
    let pinned = row.get::<_, i64>(7)? != 0;
    let archived = row.get::<_, i64>(8)? != 0;
    let created_at_ms = i64_to_u64(row.get(9)?);
    let updated_at_ms = i64_to_u64(row.get(10)?);

    let tier = parse_permission_tier(&tier_str);
    let policy: StorageResult<CapabilityPolicy> = if policy_json.trim() == "{}" {
        Ok(CapabilityPolicy::from_tier(tier))
    } else {
        serde_json::from_str(&policy_json).map_err(StorageError::from)
    };

    Ok(policy.map(|capability_policy| Project {
        id,
        name,
        description,
        workspace_mode: WorkspaceMode::parse(&mode_str).unwrap_or(WorkspaceMode::None),
        workspace_path,
        permission_tier: tier,
        capability_policy,
        pinned,
        archived,
        created_at_ms,
        updated_at_ms,
    }))
}

fn row_to_project_memory(row: &Row<'_>) -> rusqlite::Result<ProjectMemory> {
    let status_str: String = row.get(7)?;
    Ok(ProjectMemory {
        id: row.get(0)?,
        chain_id: row.get(1)?,
        previous_version_id: row.get(2)?,
        project_id: row.get(3)?,
        category: row.get(4)?,
        title: row.get(5)?,
        content: row.get(6)?,
        status: MemoryStatus::parse(&status_str).unwrap_or(MemoryStatus::Active),
        version: i64_to_u64(row.get(8)?),
        user_locked: row.get::<_, i64>(9)? != 0,
        source_work_id: row.get(10)?,
        created_at_ms: i64_to_u64(row.get(11)?),
        updated_at_ms: i64_to_u64(row.get(12)?),
    })
}
