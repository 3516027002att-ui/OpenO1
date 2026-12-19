use std::time::Duration;

use openo1_storage::{EventReplayFilter, StorageConfig};
use tokio::time::timeout;

use super::*;

const LIMIT: Duration = Duration::from_secs(10);

fn scope(id: &str) -> EventScope {
    EventScope {
        project_id: Some(id.into()),
        ..Default::default()
    }
}

fn warning(value: &str) -> EventMsg {
    EventMsg::Warning {
        message: value.into(),
    }
}

/// Handshakes, not timers, establish that no queued writes can start. The
/// timeout only keeps a broken test from leaving a blocked writer behind.
pub(super) async fn block_writer(storage: &Storage) -> std::sync::mpsc::Sender<()> {
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let mut blocker = Box::pin(storage.db().write(move |_| {
        entered.send(()).unwrap();
        wait.recv_timeout(LIMIT).unwrap();
        Ok(())
    }));
    assert!(futures::poll!(blocker.as_mut()).is_pending());
    timeout(LIMIT, ready).await.unwrap().unwrap();
    release
}

fn assert_gap(env: &DaemonEventEnvelope, expected: u64) {
    assert_eq!(env.seq, expected);
    assert_eq!(env.scope, EventScope::default());
    assert!(matches!(
        &env.event,
        EventMsg::ResyncRequired { earliest_available_seq, latest_seq, reason }
            if *earliest_available_seq <= expected && *latest_seq == expected && reason == EVENT_WRITE_GAP
    ));
}

#[tokio::test]
async fn cancelled_waiter_cannot_drop_an_admitted_event_or_publish_an_unadmitted_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StorageConfig::in_dir(dir.path());
    config.db.writer_queue_capacity = 1;
    let storage = Storage::open(config).unwrap();
    let bus = EventBus::new(storage.clone(), 64).await.unwrap();
    let mut live = bus.subscribe(EventFilter::default());
    let release = block_writer(&storage).await;
    // Fill the only queue slot, then cancel while waiting for admission.
    let mut filler = Box::pin(storage.db().write(|_| Ok(())));
    assert!(futures::poll!(filler.as_mut()).is_pending());
    let mut cancelled = Box::pin(bus.publish(scope("a"), warning("never admitted")));
    assert!(futures::poll!(cancelled.as_mut()).is_pending());
    drop(cancelled);
    assert!(bus.durable_publish_gate.try_lock().is_ok());
    release.send(()).unwrap();
    timeout(LIMIT, filler).await.unwrap().unwrap();
    assert_eq!(bus.latest_seq(), 0);

    // With a free slot the first poll must reach the reply wait. Dropping it
    // cannot release the gate or broadcast before the transaction commits.
    let release = block_writer(&storage).await;
    let mut admitted = Box::pin(bus.publish(scope("a"), warning("first")));
    assert!(futures::poll!(admitted.as_mut()).is_pending());
    drop(admitted);
    assert!(bus.durable_publish_gate.try_lock().is_err());
    let mut waiting = Box::pin(bus.publish(scope("a"), warning("cancelled at gate")));
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    drop(waiting);
    assert_eq!(bus.latest_seq(), 0);
    let delta = bus.publish_ephemeral(
        scope("a"),
        EventMsg::AgentMessageDelta {
            delta: "live".into(),
        },
    );
    assert_eq!(delta.seq, 1);
    assert_eq!(live.recv().await, Some(delta));
    release.send(()).unwrap();
    let second = timeout(LIMIT, bus.publish(scope("a"), warning("second")))
        .await
        .unwrap();
    let first = timeout(LIMIT, live.recv()).await.unwrap().unwrap();
    assert_eq!((first.seq, second.seq), (2, 3));
    assert_eq!(first.event, warning("first"));
    assert_eq!(
        timeout(LIMIT, live.recv()).await.unwrap(),
        Some(second.clone())
    );
    let (batch, _) = bus
        .open_stream_with_epoch(Some(1), Some(bus.epoch()), EventFilter::default())
        .await
        .unwrap();
    assert_eq!(batch.events, [first, second]);
    let page = storage
        .works()
        .replay_events(
            0,
            EventReplayFilter {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.events[0].event, warning("first"));
    assert_eq!(page.events[1].event, warning("second"));
    storage.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_commit_is_one_global_recovery_boundary_for_live_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(dir.path()).unwrap();
    let bus = EventBus::new(storage.clone(), 64).await.unwrap();
    let previous = bus.publish(scope("b"), EventMsg::ShutdownComplete).await;
    let filter = EventFilter {
        project_id: Some("b".into()),
        ..Default::default()
    };
    let mut live = bus.subscribe(filter.clone());
    // The INSERT succeeds and only COMMIT fails. Publishing inside the
    // transaction would deliver a false success in this case.
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TABLE event_parent (id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE event_child (id INTEGER REFERENCES event_parent(id)
                 DEFERRABLE INITIALLY DEFERRED);
             CREATE TEMP TRIGGER reject_warning AFTER INSERT ON event_log
             WHEN NEW.event_type='warning' BEGIN INSERT INTO event_child VALUES (1); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let failed = bus
        .publish(scope("a"), warning("never deliver this payload"))
        .await;
    assert_gap(&failed, 2);
    assert_eq!(
        timeout(LIMIT, live.recv()).await.unwrap(),
        Some(failed.clone())
    );
    assert_eq!(
        storage.works().latest_event_seq().await.unwrap(),
        previous.seq
    );
    let next = bus.publish(scope("b"), EventMsg::ShutdownComplete).await;
    assert_eq!(next.seq, 3);
    assert_eq!(
        timeout(LIMIT, live.recv()).await.unwrap(),
        Some(next.clone())
    );
    for cursor in [0, previous.seq] {
        let (replay, _) = bus
            .open_shared_stream_with_epoch(Some(cursor), Some(bus.epoch()), filter.clone())
            .await
            .unwrap();
        let mut events = replay.into_events();
        assert_gap(&events.next().unwrap(), next.seq);
        assert!(events.next().is_none());
    }
    let (replay, _) = bus
        .open_stream_with_epoch(Some(failed.seq), Some(bus.epoch()), filter.clone())
        .await
        .unwrap();
    assert!(replay.resync_required.is_none());
    assert_eq!(replay.events, [next]);
    // A legacy cursor for the failed publication collides exactly with
    // the new SQLite head. A client bearing this epoch can resume normally.
    let fresh = EventBus::new(storage.clone(), 64).await.unwrap();
    assert_eq!(fresh.latest_seq(), failed.seq);
    let stale = fresh
        .replay_since(failed.seq, filter.clone())
        .await
        .unwrap();
    assert!(stale.events.is_empty() && stale.resync_required.is_some());
    let (resumed, _) = fresh
        .open_stream_with_epoch(Some(failed.seq), Some(fresh.epoch()), filter)
        .await
        .unwrap();
    assert!(resumed.events.is_empty() && resumed.resync_required.is_none());
    storage.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_ignored_insert_does_not_reuse_the_previous_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(dir.path()).unwrap();
    let bus = EventBus::new(storage.clone(), 64).await.unwrap();
    let first = bus.publish(scope("a"), warning("stored")).await;
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER ignore_event BEFORE INSERT ON event_log
                 BEGIN SELECT RAISE(IGNORE); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let failed = bus.publish(scope("a"), warning("ignored")).await;
    assert_gap(&failed, first.seq + 1);
    assert_eq!(storage.works().latest_event_seq().await.unwrap(), first.seq);
    storage.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_drops_queued_writes_with_one_recovery_and_releases_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(dir.path()).unwrap();
    let bus = EventBus::new(storage.clone(), 64).await.unwrap();
    let mut live = bus.subscribe(EventFilter::default());
    let release = block_writer(&storage).await;
    let mut shutdown = Box::pin(storage.shutdown());
    assert!(futures::poll!(shutdown.as_mut()).is_pending());
    let mut queued = Box::pin(bus.publish(scope("a"), warning("queued after shutdown")));
    assert!(futures::poll!(queued.as_mut()).is_pending());
    drop(queued);
    release.send(()).unwrap();
    timeout(LIMIT, shutdown).await.unwrap().unwrap();
    assert_gap(&timeout(LIMIT, live.recv()).await.unwrap().unwrap(), 1);
    let rejected = timeout(LIMIT, bus.publish(scope("b"), warning("writer closed")))
        .await
        .unwrap();
    assert_gap(&rejected, 2);
    assert_eq!(timeout(LIMIT, live.recv()).await.unwrap(), Some(rejected));
    assert_eq!(bus.latest_seq(), 2);
    assert!(bus.durable_publish_gate.try_lock().is_ok());
}

#[tokio::test]
async fn first_boot_requires_a_marker_even_if_the_only_event_is_a_synchronous_delta() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(dir.path()).unwrap();
    storage
        .db()
        .write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER reject_epoch BEFORE INSERT ON settings
             BEGIN SELECT RAISE(ABORT, 'marker failed'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(EventBus::new(storage.clone(), 64).await.is_err());
    storage
        .db()
        .write(|conn| {
            conn.execute_batch("DROP TRIGGER reject_epoch")?;
            Ok(())
        })
        .await
        .unwrap();
    let bus = EventBus::new(storage.clone(), 64).await.unwrap();
    let old = std::thread::spawn(move || {
        bus.publish_ephemeral(
            scope("a"),
            EventMsg::AgentMessageDelta {
                delta: "old".into(),
            },
        )
    })
    .join()
    .unwrap();
    let fresh = EventBus::new(storage.clone(), 64).await.unwrap();
    let new = fresh.publish(scope("b"), EventMsg::ShutdownComplete).await;
    assert_eq!(old.seq, new.seq);
    let batch = fresh
        .replay_since(old.seq, EventFilter::default())
        .await
        .unwrap();
    assert!(batch.events.is_empty() && batch.resync_required.is_some());
    storage.shutdown().await.unwrap();
}
