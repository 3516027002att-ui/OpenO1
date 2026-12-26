//! Runtime admission is closed synchronously, before any shutdown await.
//! A sender clone follows admitted work across task boundaries. Dropping the
//! final clone closes the channel even on an early return or a task panic.
use std::sync::{Arc, Mutex, OnceLock};

use openo1_core::ApprovalBroker;
use openo1_storage::Storage;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{RuntimeError, RuntimeResult};

#[derive(Clone)]
pub(crate) struct TaskPermit {
    _held: watch::Sender<()>,
}

type ShutdownResult = Option<Result<(), String>>;

pub(crate) struct RuntimeLifecycle {
    // Schedulers share the root sender. Each actual task clones the sender,
    // so an idle scheduler still drains on shutdown without counting as work.
    admission: Mutex<Option<Arc<watch::Sender<()>>>>,
    draining: watch::Receiver<()>,
    stop: CancellationToken,
    result: OnceLock<watch::Receiver<ShutdownResult>>,
}

tokio::task_local! {
    static COMPLETION_CALLBACK: Arc<RuntimeLifecycle>;
}

impl RuntimeLifecycle {
    pub(crate) fn new() -> Arc<Self> {
        let (tx, rx) = watch::channel(());
        Arc::new(Self {
            admission: Mutex::new(Some(Arc::new(tx))),
            draining: rx,
            stop: CancellationToken::new(),
            result: OnceLock::new(),
        })
    }

    pub(crate) fn admit(&self) -> RuntimeResult<TaskPermit> {
        let admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission
            .as_ref()
            .map(|tx| TaskPermit { _held: tx.as_ref().clone() })
            .ok_or_else(RuntimeError::shutting_down)
    }

    pub(crate) fn scheduler_guard(&self) -> Option<Arc<watch::Sender<()>>> {
        self.admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Check and close under the same lock as `admit`. A busy result must
    /// leave the gate open. No new permits can appear once it is closed.
    pub(crate) fn close_if_idle(&self, approvals: &ApprovalBroker) -> RuntimeResult<()> {
        let mut admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = admission.as_ref().ok_or_else(RuntimeError::shutting_down)?;
        if tx.sender_count() != 1 || approvals.pending_count() != 0 {
            return Err(RuntimeError::Busy("仍有任务或审批正在处理，请完成后再试。".into()));
        }
        admission.take();
        Ok(())
    }

    pub(crate) fn child_token(&self) -> CancellationToken {
        self.stop.child_token()
    }

    pub(crate) async fn completion_callback(self: &Arc<Self>, callback: impl Future<Output = ()>) {
        COMPLETION_CALLBACK.scope(Arc::clone(self), callback).await;
    }

    pub(crate) async fn shutdown(
        self: &Arc<Self>,
        storage: &Storage,
        approvals: &Arc<ApprovalBroker>,
        event_bus: &Arc<crate::event_bus::EventBus>,
    ) -> RuntimeResult<()> {
        // The caller's Work still holds a permit until its callback returns.
        if COMPLETION_CALLBACK
            .try_with(|active| Arc::ptr_eq(active, self))
            .unwrap_or(false)
        {
            return Err(RuntimeError::Busy("工作完成回调不能等待自身关闭。".into()));
        }
        let mut result = self
            .result
            .get_or_init(|| {
                self.admission
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                self.stop.cancel();
                approvals.abort_all();

                // A timed-out caller must not strand the runtime halfway through
                // shutdown or cause a second SQLite shutdown command to race it.
                let mut draining = self.draining.clone();
                let approvals = Arc::clone(approvals);
                let event_bus = Arc::clone(event_bus);
                let storage = storage.clone();
                let (tx, rx) = watch::channel(None);
                tokio::spawn(async move {
                    while draining.changed().await.is_ok() {}
                    approvals.abort_all();
                    event_bus.repair_approval_audits(None).await;
                    let (pending, discarded) = event_bus.approval_audit_failures();
                    let mut failures = Vec::new();
                    if pending != 0 || discarded != 0 {
                        failures.push(format!(
                            "approval_audit_incomplete pending={pending} discarded={discarded}"
                        ));
                    }
                    // Always finish cleanup, even after a permanent audit
                    // failure. Never claim the undurable decision was Abort.
                    if let Err(err) = storage.works().expire_all_pending_approvals().await {
                        failures.push(err.to_string());
                    }
                    if let Err(err) = storage.shutdown().await {
                        failures.push(err.to_string());
                    }
                    let result = if failures.is_empty() {
                        Ok(())
                    } else {
                        Err(failures.join(", "))
                    };
                    tx.send_replace(Some(result));
                });
                rx
            })
            .clone();
        let finished = result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeError::Internal("运行时关闭任务意外退出。".into()))?;
        finished
            .as_ref()
            .expect("shutdown result published")
            .clone()
            .map_err(RuntimeError::Storage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EventFilter, EventSubscription, OpenO1Runtime, ResumeWorkRequest, RollbackWorkRequest,
        SendMessageRequest, StartWorkRequest, WorkCompletionObserver, WorkReportEvent,
    };
    use openo1_core::{
        DeltaCallback, ModelClient, ModelError, ModelRequest, ModelResponse,
        ScriptedMockModelClient,
    };
    use openo1_protocol::{EventMsg, OrchestrationProfileKind, ResponseItem, ReviewDecision, Role};
    use openo1_storage::{
        CreateChat, DreamRunStatus, DreamTriggerKind, WorkCallbackPolicy, WorkNotificationKind,
        WorkNotificationStatus, WorkStatus,
    };
    use openo1_tools::ApprovalRequest;
    use std::sync::Weak;
    use tokio::sync::{Notify, Semaphore};
    use tokio::time::{Duration, timeout};

    const LIMIT: Duration = Duration::from_secs(10);

    fn message() -> SendMessageRequest {
        SendMessageRequest {
            content: "A pending user message".into(),
            ..Default::default()
        }
    }

    fn work(chat_id: &str) -> StartWorkRequest {
        StartWorkRequest {
            prompt: "Reply with done".into(),
            parent_chat_id: Some(chat_id.to_string()),
            execution_tier: Some(OrchestrationProfileKind::Standard),
            ..Default::default()
        }
    }

    fn assert_closed<T>(result: RuntimeResult<T>) {
        let Err(err) = result else {
            panic!("accepted a new task after shutdown started");
        };
        assert_eq!(err.http_status(), 409);
        assert_eq!(err.error_code(), "runtime_shutting_down");
    }

    #[tokio::test]
    async fn closing_rejects_new_tasks_and_survives_a_dropped_waiter() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let lifecycle = &runtime.work_manager().lifecycle;
        let permit = lifecycle.admit()?;
        let child = lifecycle.child_token();
        {
            let mut first = Box::pin(runtime.shutdown());
            assert!(futures::poll!(&mut first).is_pending());
            assert!(child.is_cancelled());
            assert!(lifecycle.child_token().is_cancelled());
        }
        // The caller went away. Already-admitted tasks can still persist their
        // final writes, including an approval registered after the first abort.
        let pending = runtime.approval_broker().register_scoped(
            "late",
            ApprovalRequest {
                call_id: "approval".into(),
                tool_name: "read_file".into(),
                reason: "late request".into(),
                summary: "test".into(),
            },
        );
        let approval = runtime
            .approval_broker()
            .get_pending(&pending.approval_id)
            .unwrap();
        runtime
            .storage()
            .works()
            .upsert_pending_approval(approval)
            .await?;
        assert_closed(runtime.send_message("missing", message()).await);
        assert_closed(runtime.create_work(work("missing")).await);
        assert_closed(
            runtime
                .resume_work("missing", ResumeWorkRequest::default())
                .await,
        );
        assert_closed(
            runtime
                .rollback_work("missing", RollbackWorkRequest::default())
                .await,
        );
        assert_closed(runtime.trigger_dream(DreamTriggerKind::Manual).await);
        let mut waiters = Box::pin(async { tokio::join!(runtime.shutdown(), runtime.shutdown()) });
        assert!(futures::poll!(&mut waiters).is_pending());
        drop(permit);
        let (a, b) = timeout(LIMIT, waiters).await.expect("shutdown stalled");
        a?;
        b?;
        runtime.shutdown().await?;
        assert_eq!(pending.receiver.await.unwrap(), ReviewDecision::Abort);
        assert_eq!(runtime.approval_broker().pending_count(), 0);
        let storage = Storage::open_in_dir(home.path())?;
        assert!(storage.works().list_pending_approvals().await?.is_empty());
        storage.shutdown().await?;
        Ok(())
    }

    struct BlockingModel(Semaphore);

    impl BlockingModel {
        async fn wait_for_call(&self) {
            timeout(LIMIT, self.0.acquire())
                .await
                .expect("model was not called")
                .unwrap()
                .forget();
        }
    }

    #[async_trait::async_trait]
    impl ModelClient for BlockingModel {
        async fn generate(
            &self,
            _: ModelRequest,
            _: Option<DeltaCallback>,
            cancel: CancellationToken,
        ) -> Result<ModelResponse, ModelError> {
            self.0.add_permits(1);
            cancel.cancelled().await;
            Err(ModelError::Cancelled)
        }
    }

    #[tokio::test]
    async fn shutdown_drains_chat_work_dream_and_scheduler_before_sqlite() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let model = Arc::new(BlockingModel(Semaphore::new(0)));
        runtime
            .model_pool()
            .set_override_client(model.clone(), "mock", false);
        let external_stop = CancellationToken::new();
        let services = runtime.spawn_background_services(external_stop.clone());
        let chat = runtime.create_chat(CreateChat::default()).await?;
        runtime.send_message(&chat.id, message()).await?;
        model.wait_for_call().await;
        let work = runtime.create_work(work(&chat.id)).await?;
        model.wait_for_call().await;
        let engine = Arc::clone(&runtime);
        let dream =
            tokio::spawn(async move { engine.trigger_dream(DreamTriggerKind::Manual).await });
        model.wait_for_call().await;
        assert_eq!(runtime.chat_engine().active_chat_count(), 1);
        assert_eq!(runtime.work_manager().active_work_count(), 1);
        assert!(runtime.dream_engine().is_running());
        timeout(LIMIT, runtime.shutdown())
            .await
            .expect("shutdown stalled")?;
        assert_eq!(runtime.chat_engine().active_chat_count(), 0);
        assert_eq!(runtime.work_manager().active_work_count(), 0);
        assert!(!runtime.dream_engine().is_running());
        assert_eq!(
            model.0.available_permits(),
            0,
            "unexpected proactive model call"
        );
        assert!(!external_stop.is_cancelled());
        for service in services {
            timeout(LIMIT, service)
                .await
                .expect("scheduler still running")
                .unwrap();
        }
        let dream = dream.await.unwrap()?;
        assert_eq!(dream.status, DreamRunStatus::Cancelled);
        drop(runtime);
        // Open storage directly so startup recovery cannot mask orphaned rows.
        let storage = Storage::open_in_dir(home.path())?;
        let runs = storage.memory().list_dream_runs(2).await?;
        assert_eq!(runs, vec![dream]);
        let row = storage.works().get_work(&work.id).await?.unwrap();
        assert_eq!(row.status, WorkStatus::Cancelled);
        let inbox = storage
            .works()
            .list_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].work_id, work.id);
        assert_eq!(inbox[0].kind, WorkNotificationKind::Cancelled);
        assert_eq!(inbox[0].status, WorkNotificationStatus::Unread);
        assert_eq!(storage.chats().count_pending_dream_turns().await?, 1);
        storage.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn abandoned_dream_request_still_closes_its_audit_row() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let mut events = runtime.subscribe_events(EventFilter::default());
        {
            // Drop the request before the spawned task can poll SQLite. A
            // transaction sent to the writer cannot be cancelled by its caller.
            let mut request = Box::pin(runtime.trigger_dream(DreamTriggerKind::Manual));
            assert!(futures::poll!(&mut request).is_pending());
            assert!(runtime.dream_engine().is_running());
            assert_eq!(
                runtime
                    .trigger_dream(DreamTriggerKind::Manual)
                    .await
                    .unwrap_err()
                    .error_code(),
                "dream_already_running"
            );
        }
        // Observe cancellation before calling shutdown. Otherwise the runtime
        // stop token alone could hide a broken request drop guard.
        timeout(LIMIT, async {
            while let Some(event) = events.recv().await {
                if let EventMsg::DreamLifecycle { status, .. } = event.event
                    && status != "running"
                {
                    assert_eq!(status, "cancelled");
                    return;
                }
            }
            panic!("no terminal Dream event");
        })
        .await
        .expect("abandoned Dream was not cancelled");
        timeout(LIMIT, runtime.shutdown())
            .await
            .expect("abandoned dream stalled shutdown")?;
        assert!(!runtime.dream_engine().is_running());
        let storage = Storage::open_in_dir(home.path())?;
        let runs = storage.memory().list_dream_runs(2).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, DreamRunStatus::Cancelled);
        assert!(runs[0].finished_at_ms.is_some());
        storage.shutdown().await?;
        Ok(())
    }

    async fn wait_for_notification(events: &mut EventSubscription, work: &str, status: WorkStatus) {
        timeout(LIMIT, async {
            while let Some(event) = events.recv().await {
                if let EventMsg::WorkNotification {
                    work_id,
                    status: actual,
                    ..
                } = event.event
                    && work_id == work
                {
                    assert_eq!(actual, status.as_str());
                    return;
                }
            }
            panic!("no Work notification");
        })
        .await
        .expect("work did not reach its parent chat");
    }

    async fn successful_model(runtime: &OpenO1Runtime) -> Arc<ScriptedMockModelClient> {
        let model = Arc::new(ScriptedMockModelClient::new());
        model
            .push_response(ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "done")],
                usage: Default::default(),
            })
            .await;
        runtime
            .model_pool()
            .set_override_client(model.clone(), "mock", false);
        model
    }

    #[tokio::test]
    async fn disconnected_work_creation_and_resume_keep_their_reserved_slot() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let model = Arc::new(BlockingModel(Semaphore::new(0)));
        runtime
            .model_pool()
            .set_override_client(model.clone(), "mock", false);
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let mut events = runtime.subscribe_events(EventFilter::default());
        let manager = runtime.work_manager();
        let request = StartWorkRequest {
            callback_policy: WorkCallbackPolicy::SilentInbox,
            ..work(&chat.id)
        };
        // The current-thread executor cannot run the start until the first
        // yield below. Dropping here precisely simulates a disconnected caller.
        drop(manager.start_creation(request).await?);
        assert_eq!(manager.active_work_count(), 1);
        model.wait_for_call().await;
        let rows = manager.list_works(None, Some(&chat.id), None, 2).await?;
        assert_eq!(rows.len(), 1);
        let work = &rows[0];
        assert_eq!(work.status, WorkStatus::Running);
        let (first, second) = timeout(LIMIT, async {
            tokio::join!(runtime.cancel_work(&work.id), runtime.cancel_work(&work.id))
        })
        .await
        .expect("concurrent cancel stalled");
        let cancelled = first?;
        assert_eq!(cancelled, second?);
        assert_eq!(cancelled.status, WorkStatus::Cancelled);
        assert!(cancelled.checkpoint_seq > 0);
        wait_for_notification(&mut events, &work.id, WorkStatus::Cancelled).await;
        assert_eq!(manager.active_work_count(), 0);
        assert!(runtime.get_work(&work.id).await?.checkpoint_seq > 0);
        let model = successful_model(&runtime).await;
        drop(
            manager
                .start_resume(&work.id, ResumeWorkRequest::default())
                .await?,
        );
        assert_eq!(manager.active_work_count(), 1);
        assert!(matches!(
            runtime
                .resume_work(&work.id, ResumeWorkRequest::default())
                .await,
            Err(RuntimeError::Busy(_))
        ));
        wait_for_notification(&mut events, &work.id, WorkStatus::Completed).await;
        assert_eq!(model.recorded_requests().await.len(), 1);
        assert_eq!(manager.active_work_count(), 0);
        assert_eq!(
            runtime.get_work(&work.id).await?.status,
            WorkStatus::Completed
        );
        runtime.shutdown().await
    }

    #[tokio::test]
    async fn shutdown_requeues_a_report_cancelled_during_synthesis() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        successful_model(&runtime).await;
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let mut events = runtime.subscribe_events(EventFilter::default());
        runtime.set_chat_typing_state(&chat.id, true);
        let work = runtime.create_work(work(&chat.id)).await?;
        wait_for_notification(&mut events, &work.id, WorkStatus::Completed).await;
        let model = Arc::new(BlockingModel(Semaphore::new(0)));
        runtime
            .model_pool()
            .set_override_client(model.clone(), "mock", false);
        runtime.set_chat_typing_state(&chat.id, false);
        model.wait_for_call().await;
        assert_eq!(runtime.chat_engine().active_chat_count(), 1);
        let inbox = runtime
            .list_chat_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(inbox.len(), 1);
        // Delivery is committed together with the synthesized assistant node.
        assert_eq!(inbox[0].status, WorkNotificationStatus::Unread);
        timeout(LIMIT, runtime.shutdown())
            .await
            .expect("synthesis stalled shutdown")?;
        assert_eq!(runtime.chat_engine().active_chat_count(), 0);
        let storage = Storage::open_in_dir(home.path())?;
        let after = storage
            .works()
            .list_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, inbox[0].id);
        assert_eq!(after[0].status, WorkNotificationStatus::Unread);
        let restored = storage.chats().get_chat(&chat.id).await?.unwrap();
        assert_eq!(restored.active_leaf_node_id, chat.active_leaf_node_id);
        storage.shutdown().await?;
        Ok(())
    }

    struct PausedObserver {
        runtime: Weak<OpenO1Runtime>,
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl WorkCompletionObserver for PausedObserver {
        async fn on_work_report(&self, report: WorkReportEvent) {
            let runtime = self.runtime.upgrade().unwrap();
            assert!(matches!(
                runtime.shutdown().await,
                Err(RuntimeError::Busy(_))
            ));
            self.entered.notify_one();
            self.release.notified().await;
            runtime.chat_engine().on_work_report(report).await;
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_parent_callback_after_work_slot_is_released() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let model = successful_model(&runtime).await;
        let observer = Arc::new(PausedObserver {
            runtime: Arc::downgrade(&runtime),
            entered: Notify::new(),
            release: Notify::new(),
        });
        runtime
            .work_manager()
            .set_completion_observer(observer.clone());
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let work = runtime.create_work(work(&chat.id)).await?;
        timeout(LIMIT, observer.entered.notified())
            .await
            .expect("observer deadlock");
        assert_eq!(runtime.work_manager().active_work_count(), 0);
        assert!(
            !runtime
                .work_manager()
                .lifecycle
                .child_token()
                .is_cancelled()
        );
        let mut closing = Box::pin(runtime.shutdown());
        assert!(futures::poll!(&mut closing).is_pending());
        observer.release.notify_one();
        timeout(LIMIT, closing)
            .await
            .expect("observer blocked shutdown")?;
        assert_eq!(model.recorded_requests().await.len(), 1);
        let storage = Storage::open_in_dir(home.path())?;
        let inbox = storage
            .works()
            .list_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].work_id, work.id);
        assert_eq!(inbox[0].kind, WorkNotificationKind::Completed);
        assert_eq!(inbox[0].status, WorkNotificationStatus::Unread);
        storage.shutdown().await?;
        Ok(())
    }
}
