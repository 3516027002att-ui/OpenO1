use std::future::Future;
use std::io::Write;
use std::task::Poll;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use openo1_protocol::DaemonEventEnvelope;
use openo1_protocol::EventMsg;
use openo1_runtime::EventFilter;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::error::ApiError;
use crate::error::ApiQuery;
use crate::error::ApiResult;
use crate::state::DaemonState;

const SSE_CHANNEL_BUFFER: usize = 256;
const SSE_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
static HEADER_LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");
static HEADER_EVENT_EPOCH: HeaderName = HeaderName::from_static("x-openo1-event-epoch");

#[derive(Debug, Default, Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub work_id: Option<String>,
    /// Older clients strictly decode event variants and require contiguous sequence numbers.
    #[serde(default)]
    pub work_state_events: bool,
    /// Progress is negotiated independently of the older Work state flag.
    #[serde(default)]
    pub work_progress_events: bool,
    #[serde(default)]
    pub work_swarm_events: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

fn parse_event_epoch(headers: &HeaderMap) -> ApiResult<Option<&str>> {
    let mut entries = headers.get_all(&HEADER_EVENT_EPOCH).iter();
    let Some(value) = entries.next() else {
        return Ok(None);
    };
    let invalid = || ApiError::bad_request("invalid_header", "invalid X-OpenO1-Event-Epoch");
    let epoch = value.to_str().map_err(|_| invalid())?;
    if entries.next().is_some()
        || !(1..=64).contains(&epoch.len())
        || !epoch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid());
    }
    Ok(Some(epoch))
}

fn parse_last_event_id(headers: &HeaderMap) -> ApiResult<Option<u64>> {
    let Some(val) = headers.get(&HEADER_LAST_EVENT_ID) else {
        return Ok(None);
    };
    let raw = val.to_str().map_err(|_| {
        ApiError::bad_request("invalid_header", "Last-Event-ID header must be valid ASCII")
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let seq = trimmed.parse::<u64>().map_err(|_| {
        ApiError::bad_request(
            "invalid_header",
            "Last-Event-ID must be an unsigned integer sequence number",
        )
    })?;
    Ok(Some(seq))
}

/// Exhaustive, allocation-free mapping from `EventMsg` variant to its canonical snake_case
/// serde `type` tag for the SSE `event:` field.
pub const fn event_msg_type_name(msg: &EventMsg) -> &'static str {
    match msg {
        EventMsg::SessionConfigured { .. } => "session_configured",
        EventMsg::TurnStarted { .. } => "turn_started",
        EventMsg::AgentReasoningDelta { .. } => "agent_reasoning_delta",
        EventMsg::AgentReasoning { .. } => "agent_reasoning",
        EventMsg::AgentMessageDelta { .. } => "agent_message_delta",
        EventMsg::AgentMessage { .. } => "agent_message",
        EventMsg::ToolCallBegin { .. } => "tool_call_begin",
        EventMsg::ToolCallEnd { .. } => "tool_call_end",
        EventMsg::QuestionsChanged { .. } => "questions_changed",
        EventMsg::PanelRequested { .. } => "panel_requested",
        EventMsg::OpenUiUpdated { .. } => "open_ui_updated",
        EventMsg::OpenUiStateChanged { .. } => "open_ui_state_changed",
        EventMsg::ApprovalRequested { .. } => "approval_requested",
        EventMsg::ApprovalResolved { .. } => "approval_resolved",
        EventMsg::DesktopLeaseChanged { .. } => "desktop_lease_changed",
        EventMsg::ResyncRequired { .. } => "resync_required",
        EventMsg::MemoryConflictDetected { .. } => "memory_conflict_detected",
        EventMsg::DreamLifecycle { .. } => "dream_lifecycle",
        EventMsg::WorkNotification { .. } => "work_notification",
        EventMsg::WorkStateChanged { .. } => "work_state_changed",
        EventMsg::ChatNodeUpdated { .. } => "chat_node_updated",
        EventMsg::OrchestrationPhaseChanged { .. } => "orchestration_phase_changed",
        EventMsg::BoostProgress { .. } => "boost_progress",
        EventMsg::SwarmUpdated { .. } => "swarm_updated",
        EventMsg::WorkSteering { .. } => "work_steering",
        EventMsg::WorkerLifecycle { .. } => "worker_lifecycle",
        EventMsg::GateEvaluated { .. } => "gate_evaluated",
        EventMsg::VerificationRecorded { .. } => "verification_recorded",
        EventMsg::PlanUpdate(_) => "plan_update",
        EventMsg::TokenCount(_) => "token_count",
        EventMsg::WorkContextStats(_) => "work_context_stats",
        EventMsg::Warning { .. } => "warning",
        EventMsg::Error { .. } => "error",
        EventMsg::TurnAborted { .. } => "turn_aborted",
        EventMsg::TurnComplete { .. } => "turn_complete",
        EventMsg::ShutdownComplete => "shutdown_complete",
    }
}

fn encode_frame(env: &DaemonEventEnvelope, query: &EventsQuery) -> std::io::Result<Bytes> {
    // Project only on the wire. Replay and live streams share the same persisted event and cursor.
    let legacy;
    let env = match &env.event {
        EventMsg::WorkStateChanged { work_id, status } if !query.work_state_events => {
            legacy = DaemonEventEnvelope {
                seq: env.seq,
                ts_ms: env.ts_ms,
                scope: env.scope.clone(),
                event: EventMsg::OrchestrationPhaseChanged {
                    run_id: work_id.clone(),
                    from_phase: String::new(),
                    to_phase: status.clone(),
                    reason: "work_state_changed".into(),
                },
            };
            &legacy
        }
        EventMsg::SwarmUpdated { .. } if query.work_swarm_events => env,
        EventMsg::BoostProgress { .. } | EventMsg::WorkSteering { .. }
            if query.work_progress_events =>
        {
            env
        }
        EventMsg::BoostProgress { .. }
        | EventMsg::WorkSteering { .. }
        | EventMsg::SwarmUpdated { .. } => {
            // Older Work views ignore text deltas. An empty delta preserves
            // the cursor without inventing a phase or triggering a REST read.
            legacy = DaemonEventEnvelope {
                seq: env.seq,
                ts_ms: env.ts_ms,
                scope: env.scope.clone(),
                event: EventMsg::AgentMessageDelta {
                    delta: String::new(),
                },
            };
            &legacy
        }
        _ => env,
    };
    // Only the decimal id and a fixed enum tag are written as fields.
    // Compact JSON escapes all CR/LF in user data, keeping one data line.
    let payload = match &env.event {
        EventMsg::AgentMessageDelta { delta } | EventMsg::AgentReasoningDelta { delta } => {
            delta.len()
        }
        EventMsg::AgentMessage { message, .. } => message.len(),
        _ => 0,
    };
    let mut buf = Vec::with_capacity(320 + payload);
    write!(
        &mut buf,
        "id: {}\nevent: {}\ndata: ",
        env.seq,
        event_msg_type_name(&env.event)
    )?;
    serde_json::to_writer(&mut buf, env)?;
    buf.extend_from_slice(b"\n\n");
    Ok(Bytes::from(buf))
}

/// `GET /v1/events?since_seq=<u64>&project_id=&chat_id=&work_id=`
///
/// Zero-gap SSE stream honoring both `?since_seq` and `Last-Event-ID`, emitting
/// `event: resync_required` whenever the client fell behind the ring buffer or lagged live.
pub async fn events_sse_handler(
    State(state): State<DaemonState>,
    headers: HeaderMap,
    ApiQuery(mut query): ApiQuery<EventsQuery>,
) -> ApiResult<Response> {
    // Explicit `?since_seq` overrides `Last-Event-ID`; if omitted, fall back to `Last-Event-ID`.
    let effective_since = match query.since_seq {
        Some(seq) => Some(seq),
        None => parse_last_event_id(&headers)?,
    };
    let cursor_epoch = parse_event_epoch(&headers)?;
    let filter = EventFilter {
        project_id: query.project_id.take().filter(|s| !s.is_empty()),
        chat_id: query.chat_id.take().filter(|s| !s.is_empty()),
        work_id: query.work_id.take().filter(|s| !s.is_empty()),
        limit: query.limit,
    };

    // The epoch and subscription must come from the very same in-memory bus.
    let bus = state.runtime.event_bus();
    let epoch = HeaderValue::from_str(bus.epoch())
        .map_err(|_| ApiError::internal("invalid event bus epoch"))?;
    let (replay, mut sub) = bus
        .open_shared_stream_with_epoch(effective_since, cursor_epoch, filter)
        .await?;

    // In addition to any unfinished replay, the queue holds one shared
    // reference per slot plus the pending send, with no encoded frames.
    let (tx, rx) = mpsc::channel(SSE_CHANNEL_BUFFER);
    let shutdown = state.shutdown.clone();

    tokio::spawn(async move {
        let mut last_sent_seq = effective_since.unwrap_or_else(|| replay.latest_seq());
        for env in replay.into_events() {
            let is_resync = matches!(env.event, EventMsg::ResyncRequired { .. });
            if !is_resync && env.seq <= last_sent_seq {
                continue;
            }
            last_sent_seq = env.seq;
            let sent = tokio::select! {
                biased;
                _ = shutdown.cancelled() => false,
                res = tx.send(env) => res.is_ok(),
            };
            if !sent {
                return;
            }
        }

        loop {
            let maybe_env = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                // Keep forwarding the live tail after a recovery cut. Also
                // release an abandoned subscription when no new events arrive.
                _ = tx.closed() => break,
                evt = sub.recv_shared() => evt,
            };
            let Some(env) = maybe_env else {
                break;
            };
            let is_resync = matches!(env.event, EventMsg::ResyncRequired { .. });
            if !is_resync && env.seq <= last_sent_seq {
                continue;
            }
            last_sent_seq = env.seq;
            let sent = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                res = tx.send(env) => res.is_ok(),
            };
            if !sent {
                break;
            }
        }
    });

    // Serialize only when the HTTP body demands a frame. Encoding failure
    // ends the body so the client can resume from its last applied cursor.
    let mut events = ReceiverStream::new(rx);
    let mut idle = Box::pin(tokio::time::sleep(SSE_KEEP_ALIVE_INTERVAL));
    let stream = futures::stream::poll_fn(move |cx| {
        let frame = match events.poll_next_unpin(cx) {
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Ready(Some(env)) => encode_frame(&env, &query),
            Poll::Pending => {
                std::task::ready!(idle.as_mut().poll(cx));
                Ok(Bytes::from_static(b": keep-alive\n\n"))
            }
        };
        idle.as_mut()
            .reset(tokio::time::Instant::now() + SSE_KEEP_ALIVE_INTERVAL);
        Poll::Ready(Some(frame))
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(&HEADER_EVENT_EPOCH, epoch);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_runtime::{OpenO1Runtime, RuntimeConfig};
    use openo1_storage::Storage;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn event_epoch_is_optional_single_and_bounded() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_event_epoch(&headers).unwrap(), None);
        for invalid in ["", "bad value", "one,two", &"x".repeat(65)] {
            headers.insert(&HEADER_EVENT_EPOCH, HeaderValue::from_str(invalid).unwrap());
            assert_eq!(
                parse_event_epoch(&headers).unwrap_err().code,
                "invalid_header"
            );
        }
        headers.insert(&HEADER_EVENT_EPOCH, HeaderValue::from_static("r_1-A"));
        assert_eq!(parse_event_epoch(&headers).unwrap(), Some("r_1-A"));
        headers.append(&HEADER_EVENT_EPOCH, HeaderValue::from_static("r_1-A"));
        assert!(parse_event_epoch(&headers).is_err());
    }

    async fn first_frame(response: Response) -> String {
        let mut stream = response.into_body().into_data_stream();
        let bytes = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn direct_frame_is_identical_to_axum_even_for_multiline_payloads() {
        use axum::response::{
            IntoResponse,
            sse::{Event, Sse},
        };
        for event in [
            EventMsg::AgentReasoningDelta {
                delta: "中文🎯\r\nevent: warning\n\nid: 999\0\"".into(),
            },
            EventMsg::ResyncRequired {
                earliest_available_seq: 0,
                latest_seq: u64::MAX,
                reason: "history unavailable".into(),
            },
        ] {
            let env = DaemonEventEnvelope {
                seq: u64::MAX,
                ts_ms: 1,
                scope: Default::default(),
                event,
            };
            let reference = Event::default()
                .id(env.seq.to_string())
                .event(event_msg_type_name(&env.event))
                .data(serde_json::to_string(&env).unwrap());
            let sse = Sse::new(futures::stream::iter([Ok::<_, std::convert::Infallible>(
                reference,
            )]));
            let expected = first_frame(sse.into_response()).await;
            for work_state_events in [false, true] {
                assert_eq!(
                    &encode_frame(
                        &env,
                        &EventsQuery {
                            work_state_events,
                            ..Default::default()
                        }
                    )
                    .unwrap()[..],
                    expected.as_bytes()
                );
            }
        }
    }

    fn decode(frame: &str, tag: &str) -> DaemonEventEnvelope {
        let mut lines = frame.lines();
        let id = lines.next().unwrap();
        assert_eq!(lines.next().unwrap(), format!("event: {tag}"));
        let data = lines.next().unwrap().strip_prefix("data: ").unwrap();
        let env: DaemonEventEnvelope = serde_json::from_str(data).unwrap();
        assert_eq!(id, format!("id: {}", env.seq));
        env
    }

    #[test]
    fn swarm_events_require_opt_in_even_for_clients_with_progress_support() {
        let env = DaemonEventEnvelope {
            seq: 18,
            ts_ms: 11,
            scope: openo1_protocol::EventScope {
                work_id: Some("w".into()),
                ..Default::default()
            },
            event: EventMsg::SwarmUpdated {
                work_id: "w".into(),
                revision: 3,
                head_seq: 5,
            },
        };
        let mut query = EventsQuery {
            work_progress_events: true,
            work_state_events: true,
            ..Default::default()
        };
        let legacy = encode_frame(&env, &query).unwrap();
        let old = decode(std::str::from_utf8(&legacy).unwrap(), "agent_message_delta");
        assert_eq!(old.seq, env.seq);
        assert_eq!(old.scope, env.scope);
        assert!(matches!(&old.event, EventMsg::AgentMessageDelta { delta } if delta.is_empty()));
        let progress = DaemonEventEnvelope {
            event: EventMsg::WorkSteering {
                run_id: "w".into(),
                status: "delivered".into(),
                count: 1,
            },
            ..env.clone()
        };
        let frame = encode_frame(&progress, &query).unwrap();
        assert_eq!(
            decode(std::str::from_utf8(&frame).unwrap(), "work_steering"),
            progress
        );
        query.work_swarm_events = true;
        query.work_progress_events = false;
        let frame = encode_frame(&env, &query).unwrap();
        assert_eq!(
            decode(std::str::from_utf8(&frame).unwrap(), "swarm_updated"),
            env
        );
        let legacy = encode_frame(&progress, &query).unwrap();
        assert_eq!(
            decode(std::str::from_utf8(&legacy).unwrap(), "agent_message_delta"),
            old
        );
    }

    #[tokio::test]
    async fn persisted_work_state_replays_to_opted_in_clients_and_preserves_legacy_cursors() {
        use openo1_storage::{CreateWork, EventReplayFilter, WorkStatus};

        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open_in_dir(dir.path()).unwrap();
        let parent = store.chats().create_chat(Default::default()).await.unwrap();
        let mut works = Vec::new();
        for parent_chat_id in [None, Some(parent.id)] {
            let input: CreateWork = serde_json::from_value(serde_json::json!({
                "prompt": "recover and cancel",
                "parent_chat_id": parent_chat_id,
            }))
            .unwrap();
            works.push(store.works().create_work(input).await.unwrap());
        }
        let runtime = OpenO1Runtime::initialize(store.clone(), RuntimeConfig::in_dir(dir.path()))
            .await
            .unwrap();
        let state = DaemonState::new(
            runtime,
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        for work in works {
            let head = state.runtime.latest_event_seq();
            let legacy = events_sse_handler(
                State(state.clone()),
                HeaderMap::new(),
                ApiQuery(EventsQuery::default()),
            )
            .await
            .unwrap();
            let cancelled = state.runtime.cancel_work(&work.id).await.unwrap();
            assert_eq!(cancelled.status, WorkStatus::Cancelled);
            state.runtime.cancel_work(&work.id).await.unwrap();
            let old = decode(&first_frame(legacy).await, "orchestration_phase_changed");
            let replay = events_sse_handler(
                State(state.clone()),
                HeaderMap::new(),
                ApiQuery(EventsQuery {
                    work_state_events: true,
                    since_seq: Some(head),
                    work_id: Some(work.id.clone()),
                    chat_id: work.parent_chat_id.clone(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            let current = decode(&first_frame(replay).await, "work_state_changed");
            assert_eq!(current.seq, head + 1);
            assert_eq!(current.scope.work_id.as_deref(), Some(work.id.as_str()));
            assert_eq!(current.scope.chat_id, work.parent_chat_id);
            let persisted = store
                .works()
                .replay_events(
                    0,
                    EventReplayFilter {
                        work_id: Some(work.id.clone()),
                        limit: 10,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(persisted.events.len(), 2);
            assert_eq!(persisted.events[1], current);
            for (event, status) in persisted
                .events
                .iter()
                .zip(["interrupted_resumable", "cancelled"])
            {
                assert_eq!(event.scope, current.scope);
                assert_eq!(
                    event.event,
                    EventMsg::WorkStateChanged {
                        work_id: work.id.clone(),
                        status: status.into(),
                    }
                );
            }
            assert_eq!(
                old,
                DaemonEventEnvelope {
                    event: EventMsg::OrchestrationPhaseChanged {
                        run_id: work.id,
                        from_phase: String::new(),
                        to_phase: "cancelled".into(),
                        reason: "work_state_changed".into(),
                    },
                    ..current
                }
            );
        }
        state.shutdown.cancel();
    }

    #[tokio::test]
    async fn response_epoch_allows_resuming_after_a_same_number_resync() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open_in_dir(dir.path()).unwrap();
        let runtime = OpenO1Runtime::initialize(store, RuntimeConfig::in_dir(dir.path()))
            .await
            .unwrap();
        let state = DaemonState::new(
            runtime,
            crate::SecurityConfig::new("test", 3000, vec![]),
            0,
            CancellationToken::new(),
        );
        let head = state.runtime.latest_event_seq();
        let mut headers = HeaderMap::new();
        headers.insert(&HEADER_LAST_EVENT_ID, HeaderValue::from(head));
        headers.insert(&HEADER_EVENT_EPOCH, HeaderValue::from_static("old"));
        let stale = events_sse_handler(
            State(state.clone()),
            headers.clone(),
            ApiQuery(EventsQuery::default()),
        )
        .await
        .unwrap();
        let epoch = stale.headers()[&HEADER_EVENT_EPOCH].clone();
        assert_eq!(stale.headers()[header::CONTENT_TYPE], "text/event-stream");
        assert_eq!(stale.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(epoch, state.runtime.event_bus().epoch());
        assert!(first_frame(stale).await.contains("event: resync_required"));
        headers.insert(&HEADER_EVENT_EPOCH, epoch);
        let live = events_sse_handler(
            State(state.clone()),
            headers,
            ApiQuery(EventsQuery {
                since_seq: Some(head),
                ..EventsQuery::default()
            }),
        )
        .await
        .unwrap();
        state.runtime.event_bus().publish_ephemeral(
            Default::default(),
            EventMsg::AgentMessageDelta {
                delta: "next".into(),
            },
        );
        assert!(
            first_frame(live)
                .await
                .contains("event: agent_message_delta")
        );
        state.shutdown.cancel();
    }
}
