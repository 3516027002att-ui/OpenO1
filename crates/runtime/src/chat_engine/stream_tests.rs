use std::time::Duration;

use tokio::time::timeout;

use super::*;
use crate::{EventFilter, OpenO1Runtime};

const LIMIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn chat_stream_cursor_survives_interleaved_deltas() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let chat = runtime.create_chat(CreateChat::default()).await?;
    let engine = runtime.chat_engine();
    let reservation = engine.reserve_chat_turn(&chat.id).await?;
    assert_eq!(engine.streaming_turn(&chat.id), None);

    // Move the live cursor ahead of the durable log. Hold the writer so the
    // first poll cannot finish even if SQLite runs on another core.
    let unrelated = || {
        runtime.event_bus().publish_ephemeral(
            EventScope::default(),
            EventMsg::AgentMessageDelta {
                delta: "other".into(),
            },
        )
    };
    unrelated();
    let mut events = runtime.subscribe_events(EventFilter::default());
    let (release, wait) = std::sync::mpsc::channel();
    let mut blocker = Box::pin(runtime.storage().db().write(move |_| {
        wait.recv_timeout(LIMIT).unwrap();
        Ok(())
    }));
    assert!(futures::poll!(&mut blocker).is_pending());
    let mut publishing = Box::pin(reservation.start_stream(chat.project_id.clone()));
    assert!(futures::poll!(&mut publishing).is_pending());
    let pending = Some((reservation.turn_id.clone(), None));
    assert_eq!(engine.streaming_turn(&chat.id), pending);
    release.send(()).unwrap();
    timeout(LIMIT, blocker).await.unwrap()?;

    // Pause the publisher after the broadcast until a later delta arrives.
    let start = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
    assert!(matches!(
        &start.event, EventMsg::TurnStarted { turn_id } if turn_id == &reservation.turn_id
    ));
    assert!(unrelated().seq > start.seq);
    assert_eq!(engine.streaming_turn(&chat.id), pending);
    assert_eq!(timeout(LIMIT, publishing).await.unwrap(), start.scope);
    assert_eq!(
        engine.streaming_turn(&chat.id),
        Some((reservation.turn_id.clone(), Some(start.seq)))
    );
    drop(reservation);
    assert_eq!(engine.streaming_turn(&chat.id), None);
    runtime.shutdown().await
}

#[tokio::test]
async fn chat_stream_cursor_rejects_the_global_write_gap() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let chat = runtime.create_chat(CreateChat::default()).await?;
    runtime
        .storage()
        .db()
        .write_tx(|tx| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER reject_start BEFORE INSERT ON event_log
                 WHEN NEW.event_type='turn_started' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )?;
            Ok(())
        })
        .await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let engine = runtime.chat_engine();
    let reservation = engine.reserve_chat_turn(&chat.id).await?;
    timeout(LIMIT, reservation.start_stream(chat.project_id))
        .await
        .unwrap();
    let gap = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
    assert!(matches!(gap.event, EventMsg::ResyncRequired { .. }));
    assert_eq!(
        engine.streaming_turn(&chat.id),
        Some((reservation.turn_id.clone(), None))
    );
    reservation.set_stream(ChatStream::Idle);
    assert_eq!(engine.streaming_turn(&chat.id), None);
    drop(reservation);
    runtime.shutdown().await
}
