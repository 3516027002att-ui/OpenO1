//! Binding checks precede both resume and rollback. A file fingerprint can
//! prove content continuity, but cannot authorize a directory.
use super::*;
use WorkspaceOrigin::*;
use openo1_heraclitus::boost::engine::work_project_policy;
use openo1_tools::project_file::valid_path_component;
use std::path::{Component, Path};

pub(super) fn changed(id: &str) -> RuntimeError {
    RuntimeError::conflict(
        "work_workspace_binding_changed",
        "work",
        id,
        "原项目或工作区已变更。请恢复原目录绑定后重试，或在确认过的目录中新建任务。历史与差异仍可查看。",
        json!({ "work_id": id }),
    )
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || (cfg!(windows)
            && openo1_tools::normalize_lock_key(a) == openo1_tools::normalize_lock_key(b))
}

fn directory(path: &Path) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    if !resolved.is_dir() || resolved.to_str().is_none() {
        return None;
    }
    // Keep ordinary Windows drive paths readable by the desktop and shells.
    // Pin the actual target when the supplied path traverses a junction.
    #[cfg(windows)]
    if let Ok(absolute) = std::path::absolute(path)
        && same_path(&absolute, &resolved)
    {
        return Some(absolute);
    }
    Some(resolved)
}

/// Create at most one component at a time. A redirected ancestor must be
/// rejected *before* creating any descendants. Never run this on BoundLocalDir:
/// user-selected external directories instead pin their chosen real target.
fn plain_directory(path: &Path, create: bool) -> RuntimeResult<PathBuf> {
    let invalid =
        || RuntimeError::InvalidArgument("托管工作目录无效或包含链接，请检查目录绑定。".into());
    if !path.is_absolute() || path.components().any(|part| {
        matches!(part, Component::ParentDir)
            || (cfg!(windows) && matches!(part, Component::Normal(s) if !s.to_str().is_some_and(valid_path_component)))
    }) {
        return Err(invalid());
    }
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = match std::fs::symlink_metadata(dir) {
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(dir) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(e.into()),
                }
                std::fs::symlink_metadata(dir)?
            }
            result => result?,
        };
        if !meta.is_dir() || openo1_tools::project_file::linked(&meta) {
            return Err(invalid());
        }
    }
    directory(path)
        .filter(|actual| same_path(path, actual))
        .ok_or_else(invalid)
}

fn restrict_project_scratch(policy: &mut CapabilityPolicy) {
    // A project without a directory still needs internal scratch space, but
    // the scratch directory does not grant the model a workspace or a shell.
    policy.allow_workspace_read = false;
    policy.allow_workspace_write = false;
    policy.allow_shell = false;
    policy.allow_computer_use = false;
}

fn project_policy(project: &Project, requested: Option<&CapabilityPolicy>) -> CapabilityPolicy {
    let mut policy = project.capability_policy.clone();
    // Old policy JSON may carry a tier of its own. Neither representation
    // may raise the other when authorizing a Work.
    policy.permission_tier = match (project.permission_tier, policy.permission_tier) {
        (PermissionTier::ReadOnly, _) | (_, PermissionTier::ReadOnly) => PermissionTier::ReadOnly,
        (PermissionTier::Restricted, _) | (_, PermissionTier::Restricted) => {
            PermissionTier::Restricted
        }
        _ => PermissionTier::FullAccess,
    };
    work_project_policy(policy, requested)
}

impl WorkManager {
    pub(crate) fn managed_directory(
        &self,
        project_id: &str,
        configured: Option<&str>,
        create: bool,
    ) -> RuntimeResult<PathBuf> {
        if !valid_path_component(project_id) {
            return Err(RuntimeError::InvalidArgument(
                "托管工作目录的项目 ID 无效。".into(),
            ));
        }
        let path = match configured {
            Some(path) => PathBuf::from(path),
            None => directory(&self.home_dir)
                .ok_or_else(|| RuntimeError::InvalidArgument("数据目录不可用。".into()))?
                .join("sandboxes")
                .join(project_id),
        };
        plain_directory(&path, create)
    }

    fn project_scratch(&self, work_id: &str, create: bool) -> RuntimeResult<PathBuf> {
        if !valid_path_component(work_id) {
            return Err(changed(work_id));
        }
        let home = directory(&self.home_dir).ok_or_else(|| changed(work_id))?;
        plain_directory(&home.join("works").join(work_id).join("scratch"), create)
    }

    /// A narrower directory can be selected for a single task. Canonical
    /// component comparisons include junction targets and exclude siblings.
    fn check_project_directory(
        &self,
        id: &str,
        project: &Project,
        root: &Path,
    ) -> RuntimeResult<()> {
        let (bound, kind) = self
            .default_workspace(id, Some(project), false)
            .ok_or_else(|| changed(id))?;
        if kind == ProjectScratch || !bound.is_absolute() || !root.is_absolute() {
            return Err(changed(id));
        }
        let parent = bound.canonicalize().map_err(|_| changed(id))?;
        let child = root.canonicalize().map_err(|_| changed(id))?;
        if !child.starts_with(parent) {
            return Err(changed(id));
        }
        Ok(())
    }

    fn default_workspace(
        &self,
        id: &str,
        project: Option<&Project>,
        create: bool,
    ) -> Option<(PathBuf, WorkspaceOrigin)> {
        let scratch = || self.work_runtime_dir(id).join("scratch");
        let Some(project) = project else {
            return Some((scratch(), Scratch));
        };
        let configured = project
            .workspace_path
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        Some(match project.workspace_mode {
            WorkspaceMode::BoundLocalDir => (PathBuf::from(configured?), BoundLocalDir),
            WorkspaceMode::ManagedSandbox => {
                let path = self
                    .managed_directory(&project.id, configured, create)
                    .ok()?;
                (path, ManagedSandbox)
            }
            WorkspaceMode::None => (self.project_scratch(id, create).ok()?, ProjectScratch),
        })
    }

    pub(super) fn resolve_workspace_and_policy(
        &self,
        id: &str,
        project: Option<&Project>,
        req: &StartWorkRequest,
    ) -> RuntimeResult<(PathBuf, CapabilityPolicy, WorkspaceOrigin)> {
        let mut policy = match project {
            Some(project) => {
                let mut policy = project_policy(project, req.capability_policy_override.as_ref());
                if req.allow_computer_use == Some(false) {
                    policy.allow_computer_use = false;
                }
                policy
            }
            None => {
                let mut policy = req.capability_policy_override.clone()
                    .unwrap_or_else(CapabilityPolicy::for_full_access);
                if let Some(allow) = req.allow_computer_use {
                    let allowed = allow && (req.capability_policy_override.is_none() || policy.allow_computer_use);
                    policy = policy.with_computer_use(allowed);
                }
                policy
            }
        };
        let (dir, origin) = if project.is_some() && !policy.allow_workspace_read {
            // Checkpoints hash the execution directory. Never point even a
            // host-side scan at a project whose file access was withheld.
            (self.project_scratch(id, true)?, ProjectScratch)
        } else {
            match req
                .workdir_override
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                Some(custom) => (
                    PathBuf::from(custom),
                    if project.is_some() {
                        ProjectOverride
                    } else {
                        Override
                    },
                ),
                None => self
                    .default_workspace(
                        id,
                        project,
                        policy.allow_workspace_write
                            || project.is_some_and(|p| p.workspace_mode == WorkspaceMode::None),
                    )
                    .ok_or_else(|| {
                        RuntimeError::InvalidArgument("项目未指定有效的工作区路径。".into())
                    })?,
            }
        };
        if let Some(project) = project {
            if origin != ProjectScratch && !dir.is_absolute() {
                return Err(RuntimeError::InvalidArgument(
                    "Work 项目需要绝对目录路径。".into(),
                ));
            }
            if origin == ProjectOverride && project.workspace_mode == WorkspaceMode::None {
                return Err(changed(id));
            }
        }
        if origin == Scratch {
            std::fs::create_dir_all(&dir)?;
        }
        if origin == ProjectScratch {
            restrict_project_scratch(&mut policy);
        }
        let root = directory(&dir).ok_or_else(|| {
            RuntimeError::InvalidArgument(format!(
                "工作目录不可用，请检查路径和权限。{}",
                dir.display()
            ))
        })?;
        if let Some(project) = project {
            if origin == ProjectOverride {
                self.check_project_directory(id, project, &root)?;
            }
            if matches!(origin, ManagedSandbox | ProjectScratch) && !same_path(&dir, &root) {
                return Err(changed(id));
            }
        }
        Ok((root, policy, origin))
    }

    pub(super) async fn existing_workspace(
        &self,
        work: &WorkRecord,
    ) -> RuntimeResult<(PathBuf, CapabilityPolicy, WorkWorkspace)> {
        let mut workspace = self.works_repo.work_workspace(work).await?;
        let project = workspace.project.as_ref();
        let denied = || changed(&work.id);
        if project.is_some_and(|p| p.project_kind != openo1_storage::ProjectKind::Work) {
            return Err(denied());
        }
        let saved = work.workdir.as_deref().filter(|s| !s.trim().is_empty());
        if let Some(origin) = workspace.origin
            && (project.is_none() != matches!(origin, Override | Scratch)
                || (saved.is_none() && !matches!(origin, Scratch | ProjectScratch | LegacyProject)))
        {
            // ON DELETE SET NULL must never turn a project Work into an
            // independent Work with fresh default permissions.
            return Err(denied());
        }
        let mut policy = match &workspace.permissions {
            Some(saved) => project.map(|p| project_policy(p, Some(&saved.ceiling)))
                .unwrap_or_else(|| saved.ceiling.clone()),
            // Pre-v11 tasks did not store an independent Work grant. Never
            // re-interpret a missing grant as the new full-access default.
            None => project.map(|p| project_policy(p, None)).unwrap_or_default(),
        };
        if project.is_some()
            && !policy.allow_workspace_read
            && workspace.origin != Some(ProjectScratch)
        {
            return Err(RuntimeError::conflict(
                "work_workspace_read_disabled",
                "work",
                &work.id,
                "项目已禁止读取工作目录，无法复核原任务的检查点。历史和差异仍可查看。",
                json!({"work_id": work.id}),
            ));
        }
        let scratch = || self.work_runtime_dir(&work.id).join("scratch");
        let saved = saved.map(PathBuf::from).unwrap_or_else(scratch);
        let root = if workspace.origin == Some(ProjectScratch) {
            let root = self
                .project_scratch(&work.id, false)
                .map_err(|_| denied())?;
            if !same_path(&saved, &root) {
                return Err(denied());
            }
            root
        } else {
            directory(&saved).ok_or_else(denied)?
        };
        let legacy = matches!(workspace.origin, None | Some(LegacyProject));
        if !legacy && !same_path(&saved, &root) {
            return Err(denied());
        }
        match workspace.origin {
            Some(Override) => {}
            Some(ProjectOverride) => {
                self.check_project_directory(&work.id, project.ok_or_else(denied)?, &root)?;
            }
            Some(ProjectScratch) => {
                restrict_project_scratch(&mut policy);
            }
            origin => {
                let (expected, kind) = self
                    .default_workspace(&work.id, project, false)
                    .ok_or_else(denied)?;
                if (!legacy && origin != Some(kind))
                    || directory(&expected).is_none_or(|d| !same_path(&d, &root))
                {
                    if legacy {
                        return Err(RuntimeError::conflict(
                            "work_workspace_binding_changed",
                            "work",
                            &work.id,
                            "旧任务未记录目录来源，无法确认当前授权。请核对并恢复原项目绑定，或明确选择目录新建任务。历史与差异仍可查看。",
                            json!({ "work_id": work.id, "legacy": true }),
                        ));
                    }
                    return Err(denied());
                }
                if kind == ProjectScratch {
                    restrict_project_scratch(&mut policy);
                }
            }
        }
        let tier = work.permission_tier.unwrap_or(policy.permission_tier).intersect(policy.permission_tier);
        workspace.permissions = Some(WorkPermissions {
            tier,
            ceiling: policy.clone(),
            revision: work.permission_revision,
        });
        Ok((root, policy, workspace))
    }

    pub(super) async fn rollback_workspace(&self, work: &WorkRecord) -> RuntimeResult<PathBuf> {
        let (root, policy, workspace) = self.existing_workspace(work).await?;
        if !policy.allow_workspace_write || workspace.permissions.as_ref().is_none_or(|p| p.tier == PermissionTier::ReadOnly) {
            return Err(RuntimeError::conflict(
                "work_workspace_write_disabled",
                "work",
                &work.id,
                "当前项目禁止写入工作区，无法回滚。请检查项目权限。",
                json!({ "work_id": work.id }),
            ));
        }
        Ok(root)
    }
}
