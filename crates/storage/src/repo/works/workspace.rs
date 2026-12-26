//! Immutable Work directory provenance and the project snapshot used at admission.
//! Keep these out of list/detail projections. Only operations using the directory
//! need to load them, including legacy rows whose origin is unknown.
use super::*;
use openo1_protocol::{CapabilityPolicy, PermissionTier};
use crate::models::Project;
use crate::repo::projects::project_by_id;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOrigin {
    BoundLocalDir,
    ManagedSandbox,
    ProjectOverride,
    ProjectScratch,
    LegacyProject,
    Override,
    Scratch,
}

impl WorkspaceOrigin {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::BoundLocalDir => "bound_local_dir",
            Self::ManagedSandbox => "managed_sandbox",
            Self::ProjectOverride => "project_override",
            Self::ProjectScratch => "project_scratch",
            Self::LegacyProject => "legacy_project",
            Self::Override => "override",
            Self::Scratch => "scratch",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "bound_local_dir" => Some(Self::BoundLocalDir),
            "managed_sandbox" => Some(Self::ManagedSandbox),
            "project_override" => Some(Self::ProjectOverride),
            "project_scratch" => Some(Self::ProjectScratch),
            "legacy_project" => Some(Self::LegacyProject),
            "override" => Some(Self::Override),
            "scratch" => Some(Self::Scratch),
            _ => None,
        }
    }
}

/// Kept separate from list/detail rows. The upper bound also contains the
/// original domain rules, explicit feature opt-outs and desktop consent.
pub struct WorkPermissions {
    pub tier: PermissionTier,
    pub ceiling: CapabilityPolicy,
    pub revision: u64,
}

/// A desktop or Chat-sourced change must still target the visible lineage at
/// commit time, not just when the original Work was fetched.
pub struct PermissionParent {
    pub chat_id: String,
    pub branch_id: String,
    pub user_node_id: Option<String>,
}

pub struct WorkWorkspace {
    pub permissions: Option<WorkPermissions>,
    pub origin: Option<WorkspaceOrigin>,
    pub project: Option<Project>,
}

pub(super) fn changed(id: &str) -> StorageError {
    StorageError::Conflict {
        entity: "work_workspace_binding",
        id: id.to_owned(),
        reason: "工作区绑定或项目权限已变化，请检查项目设置后重试。".into(),
    }
}

impl WorkWorkspace {
    /// The preflight may have scanned a large tree. Check its authorization
    /// in the same transaction that makes the Work running.
    pub(super) fn check_project(
        &self,
        tx: &Transaction<'_>,
        id: &str,
        project_id: Option<&str>,
    ) -> StorageResult<()> {
        if project_id != self.project.as_ref().map(|p| p.id.as_str()) {
            return Err(changed(id));
        }
        if let Some(expected) = &self.project {
            let current = project_by_id(tx, &expected.id)?.ok_or_else(|| changed(id))?;
            if current.created_at_ms != expected.created_at_ms
                || current.project_kind != expected.project_kind
                || current.workspace_mode != expected.workspace_mode
                || current.workspace_path != expected.workspace_path
                || current.permission_tier != expected.permission_tier
                || current.capability_policy != expected.capability_policy
            {
                return Err(changed(id));
            }
        }
        Ok(())
    }
}

impl WorksRepo {
    pub async fn work_workspace(&self, work: &WorkRecord) -> StorageResult<WorkWorkspace> {
        let id = work.id.clone();
        let project_id = work.project_id.clone();
        let workdir = work.workdir.clone();
        let current = work.permission_tier;
        let limit = work.max_permission_tier;
        let revision = work.permission_revision;
        self.db
            .read_interactive(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let (name, ceiling): (Option<String>, Option<String>) = tx
                    .query_row(
                        "SELECT workspace_origin, permission_ceiling_json FROM works
                         WHERE id = ?1 AND project_id IS ?2 AND workdir IS ?3 AND permission_revision = ?4",
                        params![id, project_id, workdir, u64_to_i64(revision)],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                    .ok_or_else(|| changed(&id))?;
                let permissions = match (current, limit, ceiling) {
                    (None, None, None) => None,
                    (Some(tier), Some(max), Some(json)) => {
                        let ceiling: CapabilityPolicy = serde_json::from_str(&json)?;
                        if max != ceiling.permission_tier || tier.intersect(max) != tier {
                            return Err(changed(&id));
                        }
                        Some(WorkPermissions { tier, ceiling, revision })
                    }
                    _ => return Err(changed(&id)),
                };
                let origin = name
                    .map(|s| WorkspaceOrigin::parse(&s).ok_or_else(|| changed(&id)))
                    .transpose()?;
                let project = match project_id {
                    Some(pid) => Some(project_by_id(&tx, &pid)?.ok_or_else(|| changed(&id))?),
                    None => None,
                };
                tx.commit()?;
                Ok(WorkWorkspace { origin, project, permissions })
            })
            .await
    }

    /// Validate the execution revision, original project identity and Chat
    /// ownership within the same SQLite write transaction as the change.
    pub async fn set_work_permission(
        &self,
        work_id: &str,
        tier: PermissionTier,
        revision: u64,
        parent: Option<PermissionParent>,
        project_id: Option<String>,
    ) -> StorageResult<()> {
        let id = work_id.to_owned();
        self.db.write_tx(move |tx| {
            let stale = || StorageError::Conflict {
                entity: "work_permission",
                id: id.clone(),
                reason: "任务权限、归属或运行状态已变化，请刷新后重试。".into(),
            };
            if let Some(scope) = parent {
                notifications::check_permission_parent(tx, &id, &scope)?;
            }
            let (current, limit): (String, String) = tx.query_row(
                "SELECT permission_tier, max_permission_tier FROM works
                 WHERE id=?1 AND project_id IS ?2 AND status IN ('running','waiting_approval')
                   AND permission_ceiling_json IS NOT NULL AND permission_revision=?3",
                params![id, project_id, u64_to_i64(revision)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?.ok_or_else(stale)?;
            let mut max = parse_permission_tier(&limit);
            if let Some(pid) = project_id {
                let p = project_by_id(tx, &pid)?.ok_or_else(stale)?;
                max = max.intersect(p.permission_tier).intersect(p.capability_policy.permission_tier);
            }
            if tier.intersect(max) != tier {
                return Err(StorageError::Conflict {
                    entity: "work_permission",
                    id,
                    reason: "所选档位超出项目或此任务授权的范围。".into(),
                });
            }
            if parse_permission_tier(&current) != tier {
                tx.execute(
                    "UPDATE works SET permission_tier=?2, permission_revision=permission_revision+1,
                        updated_at_ms=?3 WHERE id=?1",
                    params![id, permission_tier_to_str(tier), u64_to_i64(now_epoch_ms())],
                )?;
            }
            Ok(())
        }).await
    }
}
