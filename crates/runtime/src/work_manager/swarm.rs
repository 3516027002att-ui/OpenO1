use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use openo1_heraclitus::SwarmStore;
use openo1_protocol::{EventMsg, EventScope, SwarmBoard, SwarmPost, SwarmState};
use openo1_storage::{RecoveryRepo, StorageError, StorageResult, WorkInjectionState, WorksRepo};

use super::{EventBus, RuntimeError, RuntimeResult, WorkProgress};

#[derive(Default)]
pub(super) struct SwarmRoster {
    revision: u64,
    targets: HashSet<String>,
}

impl SwarmRoster {
    fn refresh(&mut self, state: &SwarmState) -> bool {
        if state.revision <= self.revision {
            return false;
        }
        self.revision = state.revision;
        self.targets.clear();
        if state.phase.allows_control() {
            self.targets.extend(
                state
                    .members
                    .iter()
                    .filter(|m| m.controllable())
                    .map(|m| m.name.clone()),
            );
        }
        true
    }

    pub(super) fn validate_target(&self, target: &str) -> RuntimeResult<()> {
        if self.targets.contains(target) {
            return Ok(());
        }
        Err(RuntimeError::InvalidArgument(
            "该成员不在当前 Swarm 的可控制成员中。请刷新看板后重试。".into(),
        ))
    }
}

pub(super) struct SwarmBridge {
    pub(super) repo: WorksRepo,
    pub(super) scope: EventScope,
    pub(super) bus: Arc<EventBus>,
    pub(super) progress: Arc<Mutex<WorkProgress>>,
}

impl SwarmBridge {
    fn require_scope(&self, work_id: &str) -> Result<(), String> {
        if self.scope.work_id.as_deref() != Some(work_id) {
            return Err("Swarm board does not belong to this Work".into());
        }
        Ok(())
    }

    pub(super) async fn observe_injection(
        &self,
        repo: &RecoveryRepo,
        injection_id: &str,
        state: WorkInjectionState,
        checkpoint_seq: Option<u64>,
    ) -> StorageResult<()> {
        let work_id = self
            .scope
            .work_id
            .as_deref()
            .ok_or_else(|| StorageError::InvalidArgument("missing Swarm Work scope".into()))?;
        let receipt = repo
            .transition_work_injection_state(work_id, injection_id, state, checkpoint_seq)
            .await?;
        // A model acknowledgement becomes visible only after the checkpoint
        // and the corresponding SQLite transition both succeeded.
        if state == WorkInjectionState::Delivered && receipt.is_some() {
            let event = EventMsg::WorkSteering {
                run_id: work_id.to_owned(),
                status: "delivered".into(),
                count: 1,
            };
            self.progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(&event);
            self.bus.publish(self.scope.clone(), event).await;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SwarmStore for SwarmBridge {
    async fn publish(&self, state: &SwarmState, posts: &[SwarmPost]) -> Result<(), String> {
        self.require_scope(&state.work_id)?;
        let changed = self
            .repo
            .publish_swarm(state, posts)
            .await
            .map_err(|e| e.to_string())?;
        let mut progress = self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if changed
            && let Some(roster) = &mut progress.swarm
            && roster.refresh(state)
        {
            self.bus.publish_ephemeral(
                self.scope.clone(),
                EventMsg::SwarmUpdated {
                    work_id: state.work_id.clone(),
                    revision: state.revision,
                    head_seq: state.head_seq,
                },
            );
        }
        Ok(())
    }

    async fn load(&self, work_id: &str) -> Result<Option<SwarmBoard>, String> {
        self.require_scope(work_id)?;
        // Old worker IDs are evidence, not authority over a resumed instance.
        self.repo
            .load_swarm(work_id)
            .await
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use openo1_heraclitus::WorkInjection;
    use openo1_protocol::{
        PermissionTier, SwarmMember, SwarmMemberStatus, SwarmPhase, SwarmRole, WorkerControlAction,
    };
    use openo1_tools::SessionApprovals;
    use serde_json::json;
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::work_manager::{ActiveWorkHandle, WorkSlotState, permissions::LiveWork};
    use crate::{EventFilter, OpenO1Runtime};

    fn member(name: &str, status: SwarmMemberStatus) -> SwarmMember {
        SwarmMember {
            name: name.into(),
            title: None,
            role: if name == "coordinator" {
                SwarmRole::Coordinator
            } else {
                SwarmRole::Worker
            },
            brief: String::new(),
            status,
            model: None,
            worker_id: Some(name.into()),
            last_read_seq: 0,
            last_post_seq: 0,
            summary: None,
            round: 1,
            updated_at_ms: 0,
        }
    }

    #[tokio::test]
    async fn swarm_reports_only_checkpointed_delivery_once_and_in_the_right_work()
    -> Result<(), Box<dyn std::error::Error>> {
        use WorkInjectionState::{Delivered, InContext};
        let home = tempfile::tempdir()?;
        let store = openo1_storage::Storage::open_in_dir(home.path())?;
        for id in ["a", "b"] {
            store
                .works()
                .create_work(serde_json::from_value(json!({
                    "id": id, "prompt": "test", "execution_tier": "swarm",
                }))?)
                .await?;
        }
        let bus = EventBus::new(store.clone(), 32).await?;
        let repo = store.recovery();
        let scope = EventScope {
            work_id: Some("a".into()),
            ..Default::default()
        };
        let bridge = SwarmBridge {
            repo: store.works().clone(),
            scope: scope.clone(),
            bus: bus.clone(),
            progress: Arc::new(Mutex::new(WorkProgress {
                steering_scope: Some(scope),
                queued: 1,
                ..Default::default()
            })),
        };
        for id in ["a", "b"] {
            repo.enqueue_work_injection(
                Some(id.into()),
                id,
                Some("coder".into()),
                "private guidance".into(),
                Vec::new(),
                Vec::new(),
            )
            .await?;
        }
        let head = bus.latest_seq();
        bridge.observe_injection(repo, "a", InContext, None).await?;
        assert!(
            bridge
                .observe_injection(repo, "a", Delivered, None)
                .await
                .is_err()
        );
        bridge
            .observe_injection(repo, "b", Delivered, Some(5))
            .await?;
        assert_eq!(bus.latest_seq(), head);
        let replay = repo.reconcile_injections_on_resume("a", &[], 4).await?;
        assert_eq!(replay[0].target_worker_id.as_deref(), Some("coder"));
        assert_eq!(
            repo.list_work_injections("b").await?[0].state,
            WorkInjectionState::Queued
        );
        bridge
            .observe_injection(repo, "a", Delivered, Some(5))
            .await?;
        bridge.observe_injection(repo, "a", InContext, None).await?;
        bridge
            .observe_injection(repo, "a", Delivered, Some(6))
            .await?;
        assert_eq!(bus.latest_seq(), head + 1);
        assert_eq!(bridge.progress.lock().unwrap().delivered, 1);
        assert!(
            repo.reconcile_injections_on_resume("a", &["a".into()], 7)
                .await?
                .is_empty()
        );
        let saved = repo.list_work_injections("a").await?;
        assert_eq!(saved[0].state, Delivered);
        assert_eq!(saved[0].checkpoint_seq, Some(5));
        store.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_live_swarm_members_can_be_controlled_or_targeted()
    -> Result<(), Box<dyn std::error::Error>> {
        use SwarmMemberStatus::*;
        let home = tempfile::tempdir()?;
        let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
        let mgr = rt.work_manager();
        let repo = rt.storage().works();
        let work = repo
            .create_work(serde_json::from_value(json!({
                "prompt":"test", "execution_tier":"swarm",
            }))?)
            .await?;
        let id = &work.id;
        let mut state = SwarmState::empty(id.clone());
        state.revision = 1;
        state.phase = SwarmPhase::Working;
        state.members = vec![
            member("coder", Working),
            member("coordinator", Working),
            member("reported", Reported),
            member("blocked", Blocked),
            member("done", Completed),
            member("failed", Failed),
            member("cancelled", Cancelled),
            member("later", Queued),
        ];
        state.members.last_mut().unwrap().worker_id = None;
        assert!(repo.publish_swarm(&state, &[]).await.is_err());
        state.members[1].worker_id = None;
        repo.publish_swarm(&state, &[]).await?;

        let (inject_tx, mut injections) = mpsc::unbounded_channel();
        let (ctrl_tx, mut controls) = mpsc::unbounded_channel();
        let scope = EventScope {
            work_id: Some(id.clone()),
            ..Default::default()
        };
        let progress = Arc::new(Mutex::new(WorkProgress {
            inject_tx: Some(inject_tx),
            steering_scope: Some(scope.clone()),
            swarm: Some(SwarmRoster::default()),
            ..Default::default()
        }));
        let bridge = SwarmBridge {
            repo: repo.clone(),
            bus: Arc::clone(rt.event_bus()),
            scope: scope.clone(),
            progress: Arc::clone(&progress),
        };
        let slot = mgr.reserve_work_slot(
            id,
            WorkSlotState::Running(ActiveWorkHandle {
                instance_id: 1,
                permissions: Arc::new(LiveWork::new(
                    None,
                    Arc::new(SessionApprovals::for_work(PermissionTier::ReadOnly)),
                )),
                batch_id: None,
                cancel: Default::default(),
                worker_control_tx: Some(ctrl_tx),
                progress,
                phase: Default::default(),
                usage: Default::default(),
                context_stats: Default::default(),
                done_rx: watch::channel(false).1,
            }),
            String::new(),
        )?;
        let inject = |name: Option<&str>| WorkInjection {
            injection_id: None,
            target_worker_id: name.map(str::to_owned),
            message: "private guidance".into(),
            artifact_ids: Vec::new(),
            external_ref_ids: Vec::new(),
        };
        let mut sub = rt.event_bus().subscribe(EventFilter {
            work_id: Some(id.clone()),
            ..Default::default()
        });
        assert!(bridge.load("different").await.is_err());
        assert!(
            bridge
                .publish(&SwarmState::empty("different".into()), &[])
                .await
                .is_err()
        );
        assert_eq!(bridge.load(id).await?.unwrap().state, state);
        bridge.publish(&state, &[]).await?;
        assert!(mgr.inject_work(id, inject(Some("coder"))).await.is_err());
        mgr.inject_work_inner(id, inject(Some("coder")), false)
            .await?;
        assert_eq!(
            injections.try_recv()?.target_worker_id.as_deref(),
            Some("coder")
        );
        state.revision = 2;
        state.members[0].status = Paused;
        let before = rt.event_bus().latest_seq();
        bridge.publish(&state, &[]).await?;
        bridge.publish(&state, &[]).await?;
        let mut invalid = state.clone();
        invalid.revision = 4;
        invalid.members[0].status = Cancelled;
        assert!(bridge.publish(&invalid, &[]).await.is_err());
        assert_eq!(rt.event_bus().latest_seq(), before + 1);
        assert_eq!(repo.load_swarm(id).await?.unwrap().state, state);
        assert!(matches!(
            sub.recv().await.unwrap().event,
            EventMsg::WorkSteering { .. }
        ));
        let event = sub.recv().await.unwrap();
        assert_eq!(event.scope, scope);
        assert_eq!(
            event.event,
            EventMsg::SwarmUpdated {
                work_id: id.clone(),
                revision: 2,
                head_seq: 0
            }
        );

        for target in [
            "coordinator",
            "reported",
            "blocked",
            "done",
            "failed",
            "cancelled",
            "later",
            "unknown",
            "Coder",
            "coder:1",
            "",
        ] {
            assert!(
                mgr.control_worker(id, target.into(), WorkerControlAction::Pause)
                    .await
                    .is_err()
            );
            assert!(mgr.inject_work(id, inject(Some(target))).await.is_err());
        }
        assert!(controls.try_recv().is_err() && injections.try_recv().is_err());
        assert!(
            rt.storage()
                .recovery()
                .list_work_injections(id)
                .await?
                .is_empty()
        );
        mgr.control_worker(id, "coder".into(), WorkerControlAction::Resume)
            .await?;
        assert_eq!(
            controls.try_recv()?,
            ("coder".into(), WorkerControlAction::Resume)
        );
        mgr.inject_work(id, inject(Some("coder"))).await?;
        mgr.inject_work(id, inject(None)).await?;
        assert_eq!(
            injections.try_recv()?.target_worker_id.as_deref(),
            Some("coder")
        );
        assert!(injections.try_recv()?.target_worker_id.is_none());
        state.revision += 1;
        state.phase = SwarmPhase::Blocked;
        bridge.publish(&state, &[]).await?;
        assert!(mgr.inject_work(id, inject(Some("coder"))).await.is_err());
        state.revision += 1;
        state.phase = SwarmPhase::Working;
        state.members[0].worker_id = None;
        bridge.publish(&state, &[]).await?;
        assert!(
            mgr.control_worker(id, "coder".into(), WorkerControlAction::Pause)
                .await
                .is_err()
        );
        assert!(mgr.inject_work(id, inject(Some("coder"))).await.is_err());
        assert_eq!(
            rt.storage()
                .recovery()
                .list_work_injections(id)
                .await?
                .len(),
            2
        );
        drop(slot);
        rt.shutdown().await?;
        Ok(())
    }
}
