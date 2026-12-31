//! Drive the real broker, SQLite writer and live subscriptions together.
use super::persistence_tests::block_writer;
use super::*;
use crate::OpenO1Runtime;
use futures::FutureExt;
use openo1_core::ApprovalContext;
use openo1_tools::{ApprovalRequest, PendingApproval};
use serde_json::json;
use tokio::time::{Duration, timeout};

const LIMIT: Duration = Duration::from_secs(10);

fn request(rt: &OpenO1Runtime, work: &str) -> (PendingApproval, Event) {
    register(rt.approval_broker(), work)
}

fn register(broker: &ApprovalBroker, work: &str) -> (PendingApproval, Event) {
    let waiter = broker.register_with_context(
        "same-worker",
        ApprovalRequest {
            call_id: "same-call".into(),
            tool_name: "read_file".into(),
            reason: "private".into(),
            summary: "actual".into(),
        },
        ApprovalContext {
            work_id: Some(work.into()),
            chat_id: None,
            capability: None,
        },
    );
    let event = Event {
        id: work.into(),
        msg: EventMsg::ApprovalRequested {
            approval_id: waiter.approval_id.clone(),
            scope_id: "same-worker".into(),
            call_id: "same-call".into(),
            tool_name: "other".into(),
            reason: "ignored".into(),
            summary: "ignored".into(),
        },
    };
    (waiter, event)
}

fn bridge(
    rt: &OpenO1Runtime,
    work: &str,
) -> (mpsc::UnboundedSender<Event>, tokio::task::JoinHandle<()>) {
    rt.event_bus().spawn_event_bridge(
        EventScope {
            work_id: Some(work.into()),
            ..Default::default()
        },
        Arc::clone(rt.approval_broker()),
        None,
    )
}

async fn next(live: &mut EventSubscription) -> DaemonEventEnvelope {
    timeout(LIMIT, live.recv()).await.unwrap().unwrap()
}

async fn audit(storage: &Storage, id: &str) -> (u64, String, Option<String>) {
    let id = id.to_owned();
    storage
        .db()
        .read_interactive(move |conn| {
            Ok(conn.query_row(
                "SELECT seq, status, resolved_by FROM approvals WHERE approval_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .await
        .unwrap()
}

async fn reject_decision_events(storage: &Storage) -> StorageResult<()> {
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER reject_decision BEFORE INSERT ON event_log
                 WHEN NEW.event_type='approval_resolved' BEGIN SELECT RAISE(IGNORE); END;",
            )?;
            Ok(())
        })
        .await
}

async fn reject_audits(storage: &Storage) -> StorageResult<()> {
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER reject_audit_update BEFORE UPDATE ON approvals
             WHEN NEW.status != 'pending' BEGIN SELECT RAISE(IGNORE); END;
             CREATE TEMP TRIGGER reject_audit_insert BEFORE INSERT ON approvals
             WHEN NEW.status != 'pending' BEGIN SELECT RAISE(IGNORE); END;",
            )?;
            Ok(())
        })
        .await
}

async fn restore_audits(storage: &Storage) -> StorageResult<()> {
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "DROP TRIGGER reject_audit_update; DROP TRIGGER reject_audit_insert;",
            )?;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn answer_before_request_routes_to_the_project_and_cannot_be_resurrected() -> RuntimeResult<()>
{
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let store = rt.storage();
    store
        .projects()
        .create_project(serde_json::from_value(json!({
            "id":"p", "name":"p", "project_kind":"work"
        }))?)
        .await?;
    store
        .works()
        .create_work(serde_json::from_value(
            json!({"id":"w", "prompt":"test", "project_id":"p"}),
        )?)
        .await?;
    let mut live = rt.event_bus().subscribe(EventFilter {
        project_id: Some("p".into()),
        ..Default::default()
    });
    let (pending, event) = request(&rt, "w");
    let id = pending.approval_id.clone();
    let seq = rt.approval_broker().get_pending(&id).unwrap().seq;
    let start = rt.event_bus().latest_seq();
    rt.resolve_approval(&id, ReviewDecision::Approved, Some("desktop".into()))
        .await?;
    assert_eq!(pending.receiver.await.unwrap(), ReviewDecision::Approved);
    let (tx, end) = bridge(&rt, "w");
    tx.send(event.clone()).unwrap();
    tx.send(event).unwrap();
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    let env = next(&mut live).await;
    assert_eq!(env.scope.project_id.as_deref(), Some("p"));
    assert!(
        matches!(env.event, EventMsg::ApprovalResolved { approval_id, decision: ReviewDecision::Approved, .. } if approval_id == id)
    );
    assert_eq!(rt.event_bus().latest_seq(), start + 1);
    assert_eq!(
        audit(store, &id).await,
        (seq, "approved".into(), Some("desktop".into()))
    );
    assert!(store.works().list_pending_approvals().await?.is_empty());
    let err = rt
        .resolve_approval(&id, ReviewDecision::Denied, None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.http_status(), err.error_code()),
        (409, "approval_already_resolved")
    );
    assert_eq!(
        rt.resolve_approval("absent", ReviewDecision::Approved, None)
            .await
            .unwrap_err()
            .http_status(),
        404
    );
    rt.shutdown().await
}

#[tokio::test]
async fn drop_and_scope_cleanup_publish_one_abort_and_do_not_select_another_work()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let (a, event) = request(&rt, "a");
    let (b, wrong) = request(&rt, "b");
    let id = a.approval_id.clone();
    let (tx, end) = bridge(&rt, "a");
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    tx.send(wrong).unwrap();
    tx.send(event.clone()).unwrap();
    tx.send(event).unwrap();
    let first = next(&mut live).await;
    assert!(
        matches!(first.event, EventMsg::ApprovalRequested { approval_id, summary, .. } if approval_id == id && summary == "actual")
    );
    assert_eq!(
        rt.storage().works().list_pending_approvals().await?.len(),
        1
    );
    drop(a);
    rt.work_manager().abort_scope_approvals("a").await;
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    let last = next(&mut live).await;
    assert!(
        matches!(last.event, EventMsg::ApprovalResolved { approval_id, decision: ReviewDecision::Abort, .. } if approval_id == id)
    );
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    assert!(
        rt.storage()
            .works()
            .list_pending_approvals()
            .await?
            .is_empty()
    );
    assert_eq!(
        rt.list_pending_approvals(None, None).await?[0].approval_id,
        b.approval_id
    );
    rt.work_manager().abort_scope_approvals("b").await;
    assert_eq!(b.receiver.await.unwrap(), ReviewDecision::Abort);
    rt.shutdown().await
}

#[tokio::test]
async fn dropped_http_waiter_and_closing_scope_do_not_overwrite_the_winner() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let (pending, event) = request(&rt, "a");
    let id = pending.approval_id.clone();
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    let (tx, end) = bridge(&rt, "a");
    tx.send(event).unwrap();
    let first = next(&mut live).await;
    let release = block_writer(rt.storage()).await;
    let mut answer = Box::pin(rt.resolve_approval(
        &id,
        ReviewDecision::ApprovedForSession,
        Some("mobile".into()),
    ));
    assert!(futures::poll!(answer.as_mut()).is_pending());
    assert_eq!(
        pending.receiver.await.unwrap(),
        ReviewDecision::ApprovedForSession
    );
    drop(answer);
    drop(tx);
    let mut cleanup = Box::pin(rt.work_manager().abort_scope_approvals("a"));
    assert!(futures::poll!(cleanup.as_mut()).is_pending());
    assert_eq!(rt.event_bus().latest_seq(), first.seq);
    // A blocked approval receipt must not delay a live delta on another Work.
    timeout(LIMIT, async {
        while rt.event_bus().durable_publish_gate.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let delta = rt.event_bus().publish(
        EventScope {
            work_id: Some("b".into()),
            ..Default::default()
        },
        EventMsg::AgentMessageDelta {
            delta: "streaming".into(),
        },
    );
    let delta = delta.now_or_never().expect("delta stalled");
    assert_eq!(delta.seq, first.seq + 1);
    assert_eq!(next(&mut live).await, delta);
    release.send(()).unwrap();
    timeout(LIMIT, cleanup).await.unwrap();
    timeout(LIMIT, end).await.unwrap().unwrap();
    let last = next(&mut live).await;
    assert!(matches!(
        last.event,
        EventMsg::ApprovalResolved {
            decision: ReviewDecision::ApprovedForSession,
            ..
        }
    ));
    assert_eq!(rt.event_bus().latest_seq(), delta.seq + 1);
    assert_eq!(
        audit(rt.storage(), &id).await,
        (1, "approved_for_session".into(), Some("mobile".into()))
    );
    rt.shutdown().await
}

#[tokio::test]
async fn blocked_receipt_orders_only_its_own_id_and_cleanup_waits_for_early_answers()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let bus = rt.event_bus();
    let (a, _) = request(&rt, "a");
    let (b, _) = request(&rt, "b");
    let release = block_writer(rt.storage()).await;
    let mut first = Box::pin(rt.resolve_approval(&a.approval_id, ReviewDecision::Approved, None));
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert_eq!(
        a.receiver.now_or_never().unwrap().unwrap(),
        ReviewDecision::Approved
    );
    timeout(LIMIT, async {
        while bus.durable_publish_gate.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut duplicate = Box::pin(rt.resolve_approval(&a.approval_id, ReviewDecision::Denied, None));
    assert!(futures::poll!(duplicate.as_mut()).is_pending());
    let mut cleanup = Box::pin(rt.work_manager().abort_scope_approvals("a"));
    assert!(futures::poll!(cleanup.as_mut()).is_pending());
    // B must reach its receiver even though A holds the publication gate.
    let mut second = Box::pin(rt.resolve_approval(&b.approval_id, ReviewDecision::Denied, None));
    assert!(futures::poll!(second.as_mut()).is_pending());
    assert_eq!(
        b.receiver.now_or_never().unwrap().unwrap(),
        ReviewDecision::Denied
    );
    assert_eq!(bus.approvals().active.len(), 2);
    drop(first);
    release.send(()).unwrap();
    // The duplicate queued before cleanup on the same FIFO mutex.
    let (duplicate, (), second) =
        timeout(LIMIT, async { tokio::join!(duplicate, cleanup, second) })
            .await
            .unwrap();
    second?;
    assert_eq!(audit(rt.storage(), &a.approval_id).await.1, "approved");
    assert_eq!(audit(rt.storage(), &b.approval_id).await.1, "denied");
    let conflict = duplicate.unwrap_err();
    assert_eq!(conflict.http_status(), 409);
    assert_eq!(
        conflict.details()["previous_decision"],
        json!(ReviewDecision::Approved)
    );
    assert!(bus.approvals().active.is_empty());
    rt.shutdown().await
}

#[tokio::test]
async fn pending_request_queues_only_the_receipt_while_another_work_blocks_sqlite()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let bus = rt.event_bus();
    let (a, _) = request(&rt, "a");
    let (b, event) = request(&rt, "b");
    let (tx, end) = bridge(&rt, "b");
    let mut live = bus.subscribe(EventFilter {
        work_id: Some("b".into()),
        ..Default::default()
    });
    let release = block_writer(rt.storage()).await;
    let mut first = Box::pin(rt.resolve_approval(&a.approval_id, ReviewDecision::Approved, None));
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert_eq!(
        a.receiver.now_or_never().unwrap().unwrap(),
        ReviewDecision::Approved
    );
    timeout(LIMIT, async {
        while bus.durable_publish_gate.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tx.send(event).unwrap();
    timeout(LIMIT, async {
        loop {
            let observed = bus
                .approvals()
                .active
                .get(b.approval_id.as_str())
                .is_some_and(|slot| {
                    slot.scope.as_deref() == Some("b") && slot.request_gate.try_lock().is_err()
                });
            if observed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut second =
        Box::pin(rt.resolve_approval(&b.approval_id, ReviewDecision::Denied, Some("cli".into())));
    assert!(futures::poll!(second.as_mut()).is_pending());
    assert_eq!(
        b.receiver.now_or_never().unwrap().unwrap(),
        ReviewDecision::Denied
    );
    let mut cleanup = Box::pin(rt.work_manager().abort_scope_approvals("b"));
    assert!(futures::poll!(cleanup.as_mut()).is_pending());
    drop(tx);
    release.send(()).unwrap();
    let (first, second, (), drained) =
        timeout(LIMIT, async { tokio::join!(first, second, cleanup, end) })
            .await
            .unwrap();
    first?;
    second?;
    drained.unwrap();
    let requested = next(&mut live).await;
    let resolved = next(&mut live).await;
    assert!(
        matches!(requested.event, EventMsg::ApprovalRequested { approval_id, .. } if approval_id == b.approval_id)
    );
    assert!(
        matches!(resolved.event, EventMsg::ApprovalResolved { approval_id, decision: ReviewDecision::Denied, .. } if approval_id == b.approval_id)
    );
    assert_eq!(resolved.seq, requested.seq + 1);
    assert_eq!(
        audit(rt.storage(), &b.approval_id).await,
        (2, "denied".into(), Some("cli".into()))
    );
    assert!(bus.approvals().active.is_empty());
    rt.shutdown().await
}

#[tokio::test]
async fn cancelled_unknown_id_lookups_leave_no_ordering_entries() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let bus = rt.event_bus();
    let own = bus.order_approval("unknown").await;
    let mut duplicate = Box::pin(rt.resolve_approval("unknown", ReviewDecision::Denied, None));
    assert!(futures::poll!(duplicate.as_mut()).is_pending());
    assert_eq!(bus.approvals().active["unknown"].users, 2);
    drop(duplicate);
    assert_eq!(bus.approvals().active["unknown"].users, 1);
    drop(own);
    assert!(bus.approvals().active.is_empty());
    let missing = rt
        .resolve_approval("other", ReviewDecision::Approved, None)
        .await
        .unwrap_err();
    assert_eq!(missing.http_status(), 404);
    assert!(bus.approvals().active.is_empty());
    rt.shutdown().await
}

#[tokio::test]
async fn closed_bridge_drains_waiters_and_rejected_receipts_repair_only_the_audit()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let (pending, event) = request(&rt, "a");
    let id = pending.approval_id.clone();
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    let (tx, end) = bridge(&rt, "a");
    tx.send(event).unwrap();
    let first = next(&mut live).await;
    let durable_head = rt.storage().works().latest_event_seq().await?;
    reject_decision_events(rt.storage()).await?;
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    assert_eq!(pending.receiver.await.unwrap(), ReviewDecision::Abort);
    let gap = next(&mut live).await;
    assert_eq!(gap.scope, EventScope::default());
    assert!(
        matches!(gap.event, EventMsg::ResyncRequired { reason, .. } if reason == EVENT_WRITE_GAP)
    );
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    assert_eq!(rt.storage().works().latest_event_seq().await?, durable_head);
    assert_eq!(audit(rt.storage(), &id).await.1, "aborted");
    assert!(
        rt.storage()
            .works()
            .list_pending_approvals()
            .await?
            .is_empty()
    );
    rt.shutdown().await
}

#[tokio::test]
async fn rejected_approval_event_keeps_delivered_grant_and_forces_global_resync()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let (pending, event) = request(&rt, "a");
    let id = pending.approval_id.clone();
    let seq = rt.approval_broker().get_pending(&id).unwrap().seq;
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    let (tx, end) = bridge(&rt, "a");
    tx.send(event.clone()).unwrap();
    let first = next(&mut live).await;
    let durable_head = rt.storage().works().latest_event_seq().await?;
    reject_decision_events(rt.storage()).await?;
    let receipt = rt
        .resolve_approval(&id, ReviewDecision::Approved, Some("cli".into()))
        .await?;
    assert_eq!(receipt.decision, ReviewDecision::Approved);
    assert_eq!(pending.receiver.await.unwrap(), ReviewDecision::Approved);
    assert_eq!(
        audit(rt.storage(), &id).await,
        (seq, "approved".into(), Some("cli".into()))
    );
    tx.send(event).unwrap();
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    rt.work_manager().abort_scope_approvals("a").await;
    let retry = rt
        .resolve_approval(&id, ReviewDecision::Denied, None)
        .await
        .unwrap_err();
    assert_eq!(
        (retry.http_status(), retry.error_code()),
        (409, "approval_already_resolved")
    );
    assert!(rt.list_pending_approvals(None, None).await?.is_empty());
    let gap = next(&mut live).await;
    assert_eq!(gap.scope, EventScope::default());
    assert!(
        matches!(gap.event, EventMsg::ResyncRequired { reason, .. } if reason == EVENT_WRITE_GAP)
    );
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    assert_eq!(rt.storage().works().latest_event_seq().await?, durable_head);
    let replay = rt
        .event_bus()
        .replay_since(
            first.seq,
            EventFilter {
                work_id: Some("other".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(replay.events.is_empty());
    assert_eq!(replay.resync_required.unwrap().seq, gap.seq);
    rt.shutdown().await
}

#[tokio::test]
async fn closed_receiver_cannot_cache_or_publish_a_grant() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let (mut pending, event) = request(&rt, "a");
    let id = pending.approval_id.clone();
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    let (tx, end) = bridge(&rt, "a");
    tx.send(event.clone()).unwrap();
    let first = next(&mut live).await;
    let durable_head = rt.storage().works().latest_event_seq().await?;
    // Keep the guard alive so it is the broker's send that fails.
    pending.receiver.close();
    let err = rt
        .resolve_approval(
            &id,
            ReviewDecision::ApprovedForSession,
            Some("mobile".into()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.http_status(), 404);
    assert_eq!(
        rt.approval_broker().recent_decision(&id),
        Some(ReviewDecision::Abort)
    );
    drop(pending);
    tx.send(event).unwrap();
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    let last = next(&mut live).await;
    assert!(
        matches!(last.event, EventMsg::ApprovalResolved { approval_id, decision: ReviewDecision::Abort, .. } if approval_id == id)
    );
    assert_eq!(audit(rt.storage(), &id).await.1, "aborted");
    let retry = rt
        .resolve_approval(&id, ReviewDecision::Approved, None)
        .await
        .unwrap_err();
    assert_eq!(
        (retry.http_status(), retry.error_code()),
        (409, "approval_already_resolved")
    );
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    assert_eq!(
        rt.storage().works().latest_event_seq().await?,
        durable_head + 1
    );
    rt.shutdown().await
}

#[tokio::test]
async fn stale_database_requests_never_grant_or_cancel_a_live_worker_with_the_same_name()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let store = rt.storage();
    let (waiting, event) = request(&rt, "current");
    let current = rt
        .approval_broker()
        .get_pending(&waiting.approval_id)
        .unwrap();
    let (tx, end) = bridge(&rt, "current");
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    tx.send(event).unwrap();
    let first = next(&mut live).await;
    // A separate broker cannot leave entries in the current decision cache.
    let previous = ApprovalBroker::new();
    let (stale, _) = register(&previous, "old");
    let (abandoned, _) = register(&previous, "old");
    for id in [&stale.approval_id, &abandoned.approval_id] {
        store
            .works()
            .upsert_pending_approval(previous.get_pending(id).unwrap())
            .await?;
    }
    let stale_id = stale.approval_id.clone();
    let abandoned_id = abandoned.approval_id.clone();
    drop((stale, abandoned));
    assert_eq!(
        rt.list_pending_approvals(None, None).await?,
        [current.clone()]
    );
    let answer = rt
        .resolve_approval(&stale_id, ReviewDecision::Approved, Some("cli".into()))
        .await
        .unwrap_err();
    assert_eq!(answer.http_status(), 404);
    rt.work_manager().abort_scope_approvals("old").await;
    for id in [&stale_id, &abandoned_id] {
        // A stale pending row alone is no evidence of cancellation.
        assert_eq!(audit(store, id).await.1, "expired");
        let retry = rt
            .resolve_approval(id, ReviewDecision::Approved, None)
            .await
            .unwrap_err();
        assert_eq!(
            (retry.http_status(), retry.error_code()),
            (409, "approval_already_resolved")
        );
    }
    assert_eq!(store.works().list_pending_approvals().await?, [current]);
    assert_eq!(rt.event_bus().latest_seq(), first.seq);
    rt.resolve_approval(&waiting.approval_id, ReviewDecision::Denied, None)
        .await?;
    assert_eq!(waiting.receiver.await.unwrap(), ReviewDecision::Denied);
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    rt.shutdown().await
}

#[tokio::test]
async fn startup_expires_previous_requests_even_when_worker_call_and_fifo_sequence_repeat()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(home.path())?;
    let previous = ApprovalBroker::new();
    let (old, _) = register(&previous, "w");
    let id = old.approval_id.clone();
    let view = previous.get_pending(&id).unwrap();
    let seq = view.seq;
    storage
        .works()
        .append_approval_then(view, None, None, |result| result)
        .await?
        .expect("pre-crash request");
    drop(old);
    let rt = OpenO1Runtime::initialize(storage, crate::RuntimeConfig::in_dir(home.path())).await?;
    let start = rt.event_bus().latest_seq();
    let (fresh, _) = request(&rt, "w");
    let current = rt
        .approval_broker()
        .get_pending(&fresh.approval_id)
        .unwrap();
    assert_eq!(current.seq, seq);
    let retry = rt
        .resolve_approval(&id, ReviewDecision::Approved, None)
        .await
        .unwrap_err();
    assert_eq!(
        (retry.http_status(), retry.error_code()),
        (409, "approval_already_resolved")
    );
    assert_eq!(
        audit(rt.storage(), &id).await,
        (seq, "expired".into(), None)
    );
    assert!(
        rt.storage()
            .works()
            .list_pending_approvals()
            .await?
            .is_empty()
    );
    assert_eq!(rt.list_pending_approvals(None, None).await?, [current]);
    assert_eq!(rt.event_bus().latest_seq(), start);
    rt.resolve_approval(&fresh.approval_id, ReviewDecision::Denied, None)
        .await?;
    assert_eq!(fresh.receiver.await.unwrap(), ReviewDecision::Denied);
    assert_eq!(rt.event_bus().latest_seq(), start + 1);
    rt.shutdown().await
}

#[tokio::test]
async fn failed_audits_survive_broker_eviction_and_repair_without_replaying_the_action()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let store = rt.storage();
    let broker = rt.approval_broker();
    let mut live = rt.event_bus().subscribe(EventFilter::default());
    let (tx, end) = bridge(&rt, "a");
    let (waiting, event) = request(&rt, "a");
    let id = waiting.approval_id.clone();
    let seq = broker.get_pending(&id).unwrap().seq;
    tx.send(event).unwrap();
    let first = next(&mut live).await;
    let head = store.works().latest_event_seq().await?;
    reject_audits(store).await?;
    let grant = ReviewDecision::ApprovedForSession;
    rt.resolve_approval(&id, grant, Some("desktop".into()))
        .await?;
    assert_eq!(waiting.receiver.await.unwrap(), grant);
    assert!(
        matches!(next(&mut live).await.event, EventMsg::ResyncRequired { reason, .. } if reason == EVENT_WRITE_GAP)
    );
    drop(tx);
    timeout(LIMIT, end).await.unwrap().unwrap();
    assert_eq!(audit(store, &id).await.1, "pending");
    assert!(rt.list_pending_approvals(None, None).await?.is_empty());

    // Evict the regular cache with broker-only traffic, without SQLite writes.
    for _ in 0..512 {
        let (other, _) = request(&rt, "b");
        assert!(broker.resolve(&other.approval_id, ReviewDecision::Denied));
    }
    assert_eq!(broker.recent_decision(&id), None);
    rt.work_manager().abort_scope_approvals("a").await;
    // Only one repair may wait on SQLite. A concurrent retry must see the
    // true decision immediately. Losing the HTTP waiter releases the claim.
    let release = block_writer(store).await;
    let mut cancelled = Box::pin(rt.resolve_approval(&id, ReviewDecision::Denied, None));
    assert!(futures::poll!(cancelled.as_mut()).is_pending());
    assert!(rt.event_bus().approvals().active.is_empty());
    let duplicate = rt
        .resolve_approval(&id, ReviewDecision::Denied, None)
        .now_or_never()
        .expect("duplicate queued behind the blocked audit")
        .unwrap_err();
    assert_eq!(duplicate.http_status(), 409);
    assert_eq!(duplicate.details()["previous_decision"], json!(grant));
    drop(cancelled);
    release.send(()).unwrap();
    let retry = rt
        .resolve_approval(&id, ReviewDecision::Denied, Some("mobile".into()))
        .await
        .unwrap_err();
    assert_eq!(retry.http_status(), 409);
    assert_eq!(retry.details()["previous_decision"], json!(grant));
    assert_eq!(audit(store, &id).await.1, "pending");
    restore_audits(store).await?;
    let retry = rt
        .resolve_approval(&id, ReviewDecision::Abort, Some("cli".into()))
        .await
        .unwrap_err();
    assert_eq!(retry.http_status(), 409);
    assert_eq!(retry.details()["previous_decision"], json!(grant));
    assert_eq!(
        audit(store, &id).await,
        (seq, "approved_for_session".into(), Some("desktop".into()))
    );
    assert_eq!(rt.event_bus().approval_audit_failures(), (0, 0));
    assert_eq!(rt.event_bus().latest_seq(), first.seq + 1);
    assert_eq!(store.works().latest_event_seq().await?, head);
    rt.shutdown().await
}

#[tokio::test]
async fn scope_and_shutdown_repair_early_answers_even_when_no_audit_row_exists() -> RuntimeResult<()>
{
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let store = rt.storage();
    let start = rt.event_bus().latest_seq();
    reject_audits(store).await?;
    let (a, _) = request(&rt, "a");
    let (b, _) = request(&rt, "b");
    let a_id = a.approval_id.clone();
    let b_id = b.approval_id.clone();
    rt.resolve_approval(&a_id, ReviewDecision::Approved, Some("desktop".into()))
        .await?;
    rt.resolve_approval(&b_id, ReviewDecision::Denied, Some("mobile".into()))
        .await?;
    assert_eq!(a.receiver.await.unwrap(), ReviewDecision::Approved);
    assert_eq!(b.receiver.await.unwrap(), ReviewDecision::Denied);
    assert_eq!(rt.event_bus().approval_audit_failures(), (2, 0));
    assert!(store.works().list_pending_approvals().await?.is_empty());
    restore_audits(store).await?;
    rt.work_manager().abort_scope_approvals("a").await;
    assert_eq!(
        audit(store, &a_id).await,
        (1, "approved".into(), Some("desktop".into()))
    );
    assert_eq!(rt.event_bus().approval_audit_failures(), (1, 0));
    assert!(store.works().pending_approval(&b_id).await?.is_none());
    timeout(LIMIT, rt.shutdown()).await.unwrap()?;
    assert_eq!(rt.event_bus().latest_seq(), start + 2);
    assert_eq!(rt.event_bus().approval_audit_failures(), (0, 0));
    let reopened = Storage::open_in_dir(home.path())?;
    assert_eq!(
        audit(&reopened, &b_id).await,
        (2, "denied".into(), Some("mobile".into()))
    );
    reopened.shutdown().await?;
    Ok(())
}

#[test]
fn pending_audit_queue_limits_both_entry_count_and_allocated_string_bytes() {
    let broker = ApprovalBroker::new();
    let (pending, _) = register(&broker, "a");
    let template = broker.get_pending(&pending.approval_id).unwrap();
    let mut state = ApprovalState::default();
    let make = |i: usize, capacity: usize| {
        let mut view = template.clone();
        view.approval_id = i.to_string();
        ApprovalRepair {
            view,
            decision: ReviewDecision::Approved,
            actor: Some(String::with_capacity(capacity)),
        }
    };
    for i in 0..=MAX_APPROVAL_REPAIRS {
        make(i, 0).enqueue(&mut state);
    }
    assert_eq!(state.repairs.len(), MAX_APPROVAL_REPAIRS);
    assert_eq!(state.repairs.front().unwrap().view.approval_id, "1");
    assert_eq!(state.discarded, 1);
    make(300, MAX_APPROVAL_REPAIR_BYTES).enqueue(&mut state);
    assert_eq!(state.repairs.len(), MAX_APPROVAL_REPAIRS);
    assert_eq!(state.discarded, 2);
    make(301, MAX_APPROVAL_REPAIR_BYTES / 2).enqueue(&mut state);
    make(302, MAX_APPROVAL_REPAIR_BYTES / 2).enqueue(&mut state);
    assert_eq!(state.repairs.len(), 1);
    assert_eq!(state.repairs.front().unwrap().view.approval_id, "302");
    assert_eq!(state.discarded, MAX_APPROVAL_REPAIRS + 3);

    // A retry pins the large receipt. Even evicting the small one would not
    // admit another half-budget receipt, so retain both existing audits.
    let pinned = Arc::clone(&state.repairs[0]);
    make(303, 0).enqueue(&mut state);
    make(304, MAX_APPROVAL_REPAIR_BYTES / 2).enqueue(&mut state);
    assert_eq!(state.discarded, MAX_APPROVAL_REPAIRS + 4);
    assert_eq!(state.repairs.len(), 2);
    assert!(Arc::ptr_eq(&pinned, &state.repairs[0]));
    assert_eq!(state.repairs[1].view.approval_id, "303");
    drop(pinned);
    make(305, MAX_APPROVAL_REPAIR_BYTES / 2).enqueue(&mut state);
    assert_eq!(state.discarded, MAX_APPROVAL_REPAIRS + 5);
    assert_eq!(state.repairs.len(), 2);
    assert_eq!(state.repairs[0].view.approval_id, "303");
    assert_eq!(state.repairs[1].view.approval_id, "305");
}

#[tokio::test]
async fn shutdown_reports_discarded_audits_even_after_remaining_repairs_succeed()
-> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let rt = OpenO1Runtime::open_in_dir(home.path()).await?;
    let store = rt.storage();
    reject_audits(store).await?;
    let (a, _) = request(&rt, "a");
    let (b, _) = request(&rt, "b");
    rt.resolve_approval(
        &a.approval_id,
        ReviewDecision::Approved,
        Some("x".repeat(MAX_APPROVAL_REPAIR_BYTES)),
    )
    .await?;
    rt.resolve_approval(
        &b.approval_id,
        ReviewDecision::Denied,
        Some("desktop".into()),
    )
    .await?;
    assert_eq!(a.receiver.await.unwrap(), ReviewDecision::Approved);
    assert_eq!(b.receiver.await.unwrap(), ReviewDecision::Denied);
    restore_audits(store).await?;
    assert_eq!(rt.event_bus().approval_audit_failures(), (1, 1));
    let err = timeout(LIMIT, rt.shutdown()).await.unwrap().unwrap_err();
    assert!(
        err.to_string()
            .contains("approval_audit_incomplete pending=0 discarded=1")
    );
    assert_eq!(
        err.to_string(),
        rt.shutdown().await.unwrap_err().to_string()
    );
    assert!(matches!(
        store.db().write(|_| Ok(())).await,
        Err(openo1_storage::StorageError::EngineClosed)
    ));
    let reopened = Storage::open_in_dir(home.path())?;
    assert!(
        reopened
            .works()
            .pending_approval(&a.approval_id)
            .await?
            .is_none()
    );
    assert_eq!(audit(&reopened, &b.approval_id).await.1, "denied");
    reopened.shutdown().await?;
    Ok(())
}
