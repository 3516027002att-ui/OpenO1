use openo1_protocol::CapabilityPolicy;
use openo1_protocol::PermissionTier;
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
use crate::models::ProjectKind;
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

pub mod recall;

fn project_policy(tier: PermissionTier, policy: Option<CapabilityPolicy>) -> CapabilityPolicy {
    let Some(mut policy) = policy else {
        return CapabilityPolicy::from_tier(tier);
    };
    // A nested, more restrictive tier must not be overwritten by a default.
    policy.permission_tier = tier.intersect(policy.permission_tier);
    policy
}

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
        // Legacy clients identify a Work project by binding a directory.
        let kind = input.project_kind.unwrap_or(if input.workspace_mode == WorkspaceMode::None {
            ProjectKind::Chat
        } else {
            ProjectKind::Work
        });
        let tier = input.permission_tier.unwrap_or(match kind {
            ProjectKind::Chat => PermissionTier::Restricted,
            ProjectKind::Work => PermissionTier::FullAccess,
        });
        if (kind == ProjectKind::Chat && (input.workspace_mode != WorkspaceMode::None
            || input.workspace_path.is_some() || input.capability_policy.is_some()
            || tier != PermissionTier::Restricted))
            || (kind == ProjectKind::Work && !input.instructions.is_empty())
        {
            return Err(StorageError::InvalidArgument(
                "Chat 项目使用项目指令，工作目录和权限仅适用于 Work 项目。".into(),
            ));
        }
        validate_workspace_binding(input.workspace_mode, input.workspace_path.as_deref())?;

        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("proj"));
        let policy = project_policy(tier, input.capability_policy);
        let policy_json = serde_json::to_string(&policy)?;
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO projects (
                        id, name, description, workspace_mode, workspace_path,
                        permission_tier, capability_policy_json, pinned, archived,
                        created_at_ms, updated_at_ms, project_kind, instructions
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9, ?10, ?11)",
                    params![
                        id,
                        name,
                        input.description,
                        input.workspace_mode.as_str(),
                        input.workspace_path,
                        permission_tier_to_str(policy.permission_tier),
                        policy_json,
                        i64::from(input.pinned),
                        u64_to_i64(now),
                        kind.as_str(),
                        input.instructions,
                    ],
                )?;

                Ok(Project {
                    project_kind: kind,
                    instructions: input.instructions,
                    id,
                    name,
                    description: input.description,
                    workspace_mode: input.workspace_mode,
                    workspace_path: input.workspace_path,
                    permission_tier: policy.permission_tier,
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
            .read_interactive(move |conn| project_by_id(conn, &id))
            .await
    }

    pub async fn list_projects(&self, include_archived: bool) -> StorageResult<Vec<Project>> {
        self.db
            .read_interactive(move |conn| {
                let sql = if include_archived {
                    "SELECT id, name, description, workspace_mode, workspace_path,
                            permission_tier, capability_policy_json, pinned, archived,
                            created_at_ms, updated_at_ms, project_kind, instructions
                     FROM projects
                     ORDER BY archived ASC, pinned DESC, updated_at_ms DESC"
                } else {
                    "SELECT id, name, description, workspace_mode, workspace_path,
                            permission_tier, capability_policy_json, pinned, archived,
                            created_at_ms, updated_at_ms, project_kind, instructions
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
                                created_at_ms, updated_at_ms, project_kind, instructions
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

                let original = (proj.workspace_mode, proj.workspace_path.clone(), proj.capability_policy.clone());
                match proj.project_kind {
                    ProjectKind::Chat => {
                        if patch.workspace_mode.is_some() || patch.workspace_path.is_some()
                            || patch.permission_tier.is_some() || patch.capability_policy.is_some()
                        {
                            return Err(StorageError::InvalidArgument("Chat 项目不能绑定工作目录或权限。".into()));
                        }
                        if let Some(instructions) = patch.instructions {
                            proj.instructions = instructions;
                        }
                    }
                    ProjectKind::Work if patch.instructions.is_some() => {
                        return Err(StorageError::InvalidArgument("Work 项目从工作目录读取 AGENTS.md。".into()));
                    }
                    ProjectKind::Work => {}
                }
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

                if let Some(policy) = patch.capability_policy {
                    proj.capability_policy = project_policy(
                        patch.permission_tier.unwrap_or(proj.permission_tier),
                        Some(policy),
                    );
                    proj.permission_tier = proj.capability_policy.permission_tier;
                } else if let Some(tier) = patch.permission_tier
                    && tier != proj.permission_tier
                {
                    // A tier edit changes a stock preset, but must not erase
                    // custom shell, domain or other fine-grained restrictions.
                    if proj.capability_policy == CapabilityPolicy::from_tier(proj.permission_tier) {
                        proj.capability_policy = CapabilityPolicy::from_tier(tier);
                    } else {
                        proj.capability_policy.permission_tier = tier;
                    }
                    proj.permission_tier = tier;
                }
                if let Some(pinned) = patch.pinned {
                    proj.pinned = pinned;
                }
                if let Some(archived) = patch.archived {
                    proj.archived = archived;
                }
                if original.0 != proj.workspace_mode || original.1 != proj.workspace_path
                    || original.2 != proj.capability_policy
                {
                    ensure_project_idle(tx, &id)?;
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
                        updated_at_ms = ?10,
                        instructions = ?11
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
                        proj.instructions,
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
                ensure_project_idle(tx, &id)?;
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
                        "SELECT 1 FROM projects WHERE id = ?1 AND project_kind = 'work'",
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

/// Workspace bindings and custom capability rules are immutable for an
/// admitted execution. Live tier changes go through the Work controller.
fn ensure_project_idle(tx: &rusqlite::Transaction<'_>, id: &str) -> StorageResult<()> {
    if tx.prepare_cached("SELECT 1 FROM works WHERE project_id=?1 AND status IN ('running','waiting_approval') LIMIT 1")?
        .exists(params![id])?
    {
        return Err(StorageError::Conflict {
            entity: "project", id: id.into(),
            reason: "项目仍有运行中的任务，可直接在任务里修改权限。结束任务后可更换项目目录、授权范围或删除项目。".into(),
        });
    }
    Ok(())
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

pub(super) fn project_by_id(
    conn: &rusqlite::Connection,
    id: &str,
) -> StorageResult<Option<Project>> {
    conn.query_row(
        "SELECT id, name, description, workspace_mode, workspace_path,
                permission_tier, capability_policy_json, pinned, archived,
                created_at_ms, updated_at_ms, project_kind, instructions
         FROM projects WHERE id = ?1",
        params![id],
        row_to_project_sql,
    )
    .optional()?
    .transpose()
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

    let project_kind = match row.get::<_, String>(11)?.as_str() {
        "work" => ProjectKind::Work,
        "chat" => ProjectKind::Chat,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let instructions = row.get(12)?;
    Ok(policy.map(|capability_policy| Project {
        project_kind,
        instructions,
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

#[cfg(test)]
#[tokio::test]
async fn project_defaults_follow_kind_and_preserve_explicit_limits() -> StorageResult<()> {
    use PermissionTier::*;
    use serde_json::{from_value, json};

    let dir = tempfile::tempdir()?;
    let storage = crate::Storage::open_in_dir(dir.path())?;
    let repo = storage.projects();
    for (body, tier) in [
        (json!({"name":"chat"}), Restricted),
        (json!({"name":"work","project_kind":"work"}), FullAccess),
        (
            json!({"name":"legacy","workspace_mode":"managed_sandbox"}),
            FullAccess,
        ),
        (
            json!({"name":"r","project_kind":"work","permission_tier":"read_only"}),
            ReadOnly,
        ),
        (
            json!({"name":"w","project_kind":"work","permission_tier":"restricted"}),
            Restricted,
        ),
    ] {
        let p = repo.create_project(from_value(body)?).await?;
        assert_eq!(p.permission_tier, tier);
        assert_eq!(p.capability_policy, CapabilityPolicy::from_tier(tier));
        assert_eq!(repo.get_project(&p.id).await?.as_ref(), Some(&p));
    }
    assert!(
        from_value::<CreateProject>(json!({
            "name":"invalid", "project_kind":"work", "permission_tier":null
        }))
        .is_err()
    );
    let p = repo
        .create_project(from_value(json!({
            "name":"custom", "project_kind":"work",
            "capability_policy":{"allow_shell":false, "allowed_domains":["example.org"]}
        }))?)
        .await?;
    assert_eq!(p.permission_tier, FullAccess);
    let updated = repo
        .update_project(&p.id, from_value(json!({"permission_tier":"restricted"}))?)
        .await?;
    assert_eq!(updated.permission_tier, Restricted);
    assert!(!updated.capability_policy.allow_shell);
    assert_eq!(updated.capability_policy.allowed_domains, ["example.org"]);
    let limited = repo
        .update_project(
            &p.id,
            from_value(json!({
                "permission_tier":"full_access", "capability_policy":{"permission_tier":"read_only"}
            }))?,
        )
        .await?;
    assert_eq!(limited.permission_tier, ReadOnly);
    assert_eq!(limited.capability_policy.permission_tier, ReadOnly);
    storage.shutdown().await
}
