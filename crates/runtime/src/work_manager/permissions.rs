//! A Work's immutable capability ceiling and mutable user-selected tier are
//! separate. Serialize changes per instance, including across client disconnects.
use super::*;

#[derive(Default, Deserialize)]
struct WorkPreferences {
    work_execution_tier: Option<OrchestrationProfileKind>,
    work_permission_tier: Option<PermissionTier>,
    work_fixed_execution_tier: Option<OrchestrationProfileKind>,
    work_fixed_permission_tier: Option<PermissionTier>,
}

pub(super) struct LiveWork {
    pub(super) open: tokio::sync::Mutex<bool>,
    project_id: Option<String>,
    session: Arc<SessionApprovals>,
}

impl LiveWork {
    pub(super) fn new(project_id: Option<String>, session: Arc<SessionApprovals>) -> Self {
        Self { open: tokio::sync::Mutex::new(true), project_id, session }
    }
}

impl WorkManager {
    pub(super) async fn resolve_preferences(&self, req: &mut StartWorkRequest) -> RuntimeResult<()> {
        let prefs = if req.execution_tier.is_some() && req.permission_tier.is_some() {
            WorkPreferences::default()
        } else {
            match tokio::fs::read(self.home_dir.join("desktop-display.json")).await {
                Ok(bytes) => serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
                    .map_err(|_| RuntimeError::InvalidArgument(
                        "无法读取已保存的 Work 权限与模式。请检查桌面设置或为这次任务明确选择两项。".into(),
                    ))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => WorkPreferences::default(),
                Err(e) => return Err(e.into()),
            }
        };
        // Preserve fixed vs. remembered precedence even if the selected value
        // is no longer available. Never silently replace an explicit request.
        let saved = prefs.work_fixed_execution_tier.or(prefs.work_execution_tier);
        req.execution_tier = Some(req.execution_tier
            .or_else(|| saved.filter(|tier| *tier != OrchestrationProfileKind::Pro))
            .unwrap_or_default());
        req.permission_tier = Some(req.permission_tier.or(prefs.work_fixed_permission_tier)
            .or(prefs.work_permission_tier).unwrap_or(PermissionTier::FullAccess));
        Ok(())
    }

    pub async fn set_work_permission(
        self: &Arc<Self>, id: &str, tier: PermissionTier, revision: u64,
        parent: Option<PermissionParent>,
    ) -> RuntimeResult<WorkRecord> {
        let closed = || RuntimeError::conflict("work_permission_changed", "work", id,
            "任务已结束或正在切换执行实例，请刷新。", Value::Null);
        let (live, cancel) = {
            let slots = self.active_works.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let handle = slots.get(id).and_then(WorkSlotState::running).ok_or_else(closed)?;
            (Arc::clone(&handle.permissions), handle.cancel.clone())
        };
        let permit = self.lifecycle.admit()?;
        let mgr = Arc::clone(self);
        let id = id.to_owned();
        // The instance cannot finish while this lock is held. A stale handle
        // can never target the next execution of the same Work.
        tokio::spawn(async move {
            let _permit = permit;
            let open = live.open.lock().await;
            if !*open || cancel.is_cancelled() {
                return Err(RuntimeError::conflict("work_permission_changed", "work", &id,
                    "任务已结束或取消。", Value::Null));
            }
            mgr.works_repo.set_work_permission(&id, tier, revision, parent, live.project_id.clone()).await?;
            let changed = live.session.set_permission_tier(tier);
            let record = mgr.get_work(&id).await?;
            if changed {
                mgr.publish_status(&record).await;
            }
            Ok(record)
        }).await.map_err(|e| RuntimeError::Internal(format!("permission update failed: {e}")))?
    }
}
