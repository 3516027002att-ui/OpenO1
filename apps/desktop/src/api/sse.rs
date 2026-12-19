//! Blocking, Rune-free reader for the desktop's unfiltered GET /v1/events.
//! Only the UI reducer owns the applied cursor. A full channel pauses reads
//! at the current envelope, without dropping events or staging another batch.

use std::borrow::Cow;
use std::io::{ErrorKind, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::{self, Thread};

use crate::api::dto::{DaemonEventEnvelope, EventMsg};
use crate::api::event_io::StreamStop;

/// Local memory guard, including field names and separators. The server does
/// not currently advertise a frame limit. Reject oversize input, never truncate.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const CHUNK_BYTES: usize = 16 * 1024;
/// Per stream, in addition to the channel's item count. This is a wire-size
/// estimate, not a heap limit: parsed DTOs, the fixed channel slots and one
/// decoded event awaiting admission can use additional memory.
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const _: () = assert!(MAX_FRAME_BYTES <= QUEUE_BYTES);

// The queue is bounded and overwhelmingly carries events. Keep them inline
// to avoid an extra heap allocation for every streamed token.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SseItem {
    /// The connection's epoch is provisional until the UI commits an event
    /// or a full snapshot group. Never overwrite an old cursor at open time.
    Opened(Option<String>),
    Event(QueuedEvent),
    /// The consumer must reconnect from its applied cursor.
    DecodeError(String),
    Disconnected(String),
}

#[derive(Debug)]
pub struct QueuedEvent {
    env: DaemonEventEnvelope,
    _permit: BytePermit,
}

impl QueuedEvent {
    /// Moving the envelope to the reducer drops its permit. Dropping a stale
    /// receiver or failing a send also returns all remaining permits.
    pub fn into_inner(self) -> DaemonEventEnvelope {
        self.env
    }
}

/// Exactly one producer (the reader) per connection. The UI only subtracts
/// bytes and wakes a parked reader, never waiting for a lock or for capacity.
#[derive(Debug)]
struct QueueBudget {
    reader: Thread,
    used: AtomicUsize,
    waiting: AtomicBool,
}

impl QueueBudget {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reader: thread::current(),
            used: AtomicUsize::new(0),
            waiting: AtomicBool::new(false),
        })
    }

    fn acquire(self: &Arc<Self>, bytes: usize, stop: &StreamStop) -> Option<BytePermit> {
        debug_assert!(bytes <= MAX_FRAME_BYTES);
        let threshold = QUEUE_BYTES - bytes;
        while self.used.load(Ordering::SeqCst) > threshold {
            // Publish before rechecking the counter. The matching ordered
            // decrement + flag check in Drop cannot miss a concurrent wait.
            self.waiting.store(true, Ordering::SeqCst);
            if self.used.load(Ordering::SeqCst) > threshold && !stop.is_cancelled() {
                // Either a permit release or explicit stream cancellation wakes us.
                thread::park();
            }
            self.waiting.store(false, Ordering::SeqCst);
            if stop.is_cancelled() {
                return None;
            }
        }
        // Only this thread adds bytes, so concurrent changes can only free space.
        self.used.fetch_add(bytes, Ordering::SeqCst);
        Some(BytePermit {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

#[derive(Debug)]
struct BytePermit {
    budget: Arc<QueueBudget>,
    bytes: usize,
}

impl Drop for BytePermit {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::SeqCst);
        if self.budget.waiting.load(Ordering::SeqCst) {
            self.budget.reader.unpark();
        }
    }
}

#[derive(Default)]
struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    /// Scan only new bytes. Each fragment is appended once, and a complete
    /// frame is cleared without shifting any bytes of the following frame.
    fn next(
        &mut self,
        input: &mut &[u8],
    ) -> Result<Option<(DaemonEventEnvelope, usize)>, &'static str> {
        while !input.is_empty() {
            let len = input
                .iter()
                .position(|&b| b == b'\n')
                .map_or(input.len(), |i| i + 1);
            if len > MAX_FRAME_BYTES - self.buf.len() {
                return Err("SSE 事件帧超过桌面端 8 MiB 限制");
            }
            let (part, rest) = input.split_at(len);
            *input = rest;
            // Vec's default doubling could otherwise reserve almost 16 MiB
            // for one frame just below the limit after an uneven first read.
            if self.buf.len() + len > self.buf.capacity()
                && self.buf.capacity() > MAX_FRAME_BYTES / 2
            {
                self.buf.reserve_exact(MAX_FRAME_BYTES - self.buf.len());
            }
            self.buf.extend_from_slice(part);
            // LF and CRLF may be mixed or split across reads. Empty lines
            // before a frame are separators too, not part of the next frame.
            if self.buf == b"\n" || self.buf == b"\r\n" {
                self.buf.clear();
                continue;
            }
            if !self.buf.ends_with(b"\n\n") && !self.buf.ends_with(b"\n\r\n") {
                continue;
            }
            let frame_bytes = self.buf.len();
            let event = parse_frame(&self.buf)?;
            self.buf.clear();
            if self.buf.capacity() > CHUNK_BYTES * 4 {
                self.buf = Vec::new();
            }
            if let Some(env) = event {
                return Ok(Some((env, frame_bytes)));
            }
        }
        Ok(None)
    }
}

fn parse_frame(raw: &[u8]) -> Result<Option<DaemonEventEnvelope>, &'static str> {
    let text = std::str::from_utf8(raw).map_err(|_| "SSE 事件帧包含无效 UTF-8")?;
    let mut id = None;
    let mut event = None;
    // The daemon normally emits a single JSON line. Borrow it, and allocate
    // only if SSE's multi-line data joining rule is actually needed.
    let mut data: Option<Cow<'_, str>> = None;
    for line in text.lines() {
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => match &mut data {
                Some(previous) => {
                    let joined = previous.to_mut();
                    joined.push('\n');
                    joined.push_str(value);
                }
                None => data = Some(Cow::Borrowed(value)),
            },
            "event" if event.is_some() => return Err("SSE 事件帧含重复 event"),
            "id" if id.is_some() => return Err("SSE 事件帧含重复 id"),
            "event" => event = Some(value),
            "id" => id = Some(value),
            _ => {} // Including comment heartbeats.
        }
    }
    let Some(data) = data else {
        if event.is_some() || id.is_some() {
            return Err("SSE 事件帧缺少 data");
        }
        return Ok(None);
    };
    // Serde errors can quote input (including private reasoning). Report only
    // fixed categories, never raw JSON, event names or IDs from the wire.
    let env = serde_json::from_str(&data).map_err(|_| "SSE 事件信封解析失败")?;
    validate_frame(id, event, &env)?;
    Ok(Some(env))
}

fn validate_frame(
    id: Option<&str>,
    event: Option<&str>,
    env: &DaemonEventEnvelope,
) -> Result<(), &'static str> {
    let raw_id = id.ok_or("SSE 事件帧缺少 id")?;
    if !raw_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("SSE 事件帧 id 不是无符号整数");
    }
    let id = raw_id
        .parse::<u64>()
        .map_err(|_| "SSE 事件帧 id 不是无符号整数")?;
    if id != env.seq {
        return Err("SSE 事件帧 id 与信封序号不一致");
    }
    if event.ok_or("SSE 事件帧缺少 event")? != env.event.type_tag() {
        return Err("SSE 事件帧 event 与信封类型不一致");
    }
    // The current daemon synthesizes a control frame at the snapshot head.
    // A corrupt body must not replace a validated id with another cursor.
    if let EventMsg::ResyncRequired {
        earliest_available_seq,
        latest_seq,
        ..
    } = &env.event
        && (*latest_seq != id || earliest_available_seq > latest_seq)
    {
        return Err("SSE 重新同步事件的序号范围不一致");
    }
    Ok(())
}

/// Run on the same worker that opened the stream. Cancelling the handle wakes
/// the socket and byte-budget waits. Dropping its receiver releases a full send.
pub(crate) fn read_stream(
    mut reader: Box<dyn Read + Send + Sync + 'static>,
    tx: SyncSender<SseItem>,
    stop: Arc<StreamStop>,
    cursor: Option<u64>,
    epoch: Option<String>,
    wake: impl Fn(),
) {
    let send = |item| {
        if stop.is_cancelled() || tx.send(item).is_err() || stop.is_cancelled() {
            return false;
        }
        wake();
        true
    };
    if !send(SseItem::Opened(epoch)) {
        return;
    }

    let budget = QueueBudget::new();
    let mut decoder = Decoder::default();
    let mut chunk = [0u8; CHUNK_BYTES];
    // Detect gaps on this unfiltered connection only. This is never used
    // to resume a connection or advance the UI's applied cursor.
    let mut received = cursor;
    while !stop.is_cancelled() {
        let n = match reader.read(&mut chunk) {
            Ok(0) => {
                send(SseItem::Disconnected("事件流已关闭".into()));
                return;
            }
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                send(SseItem::Disconnected("事件流读取失败".into()));
                return;
            }
        };
        let mut input = &chunk[..n];
        while !stop.is_cancelled() {
            let (env, bytes) = match decoder.next(&mut input) {
                Ok(Some(env)) => env,
                Ok(None) => break,
                Err(reason) => {
                    send(SseItem::DecodeError(reason.into()));
                    return;
                }
            };
            // A validated resync frame starts a new contiguous tail, even
            // after a restart at a lower sequence. Keep it on this subscription:
            // reopening after each snapshot would lose live-only reasoning again.
            // The UI pauses at the control frame, applying backpressure here.
            let gap = if matches!(env.event, EventMsg::ResyncRequired { .. }) {
                received = Some(env.seq);
                false
            } else {
                let gap = received.is_some_and(|seq| env.seq > seq.saturating_add(1));
                received = Some(received.unwrap_or(0).max(env.seq));
                gap
            };
            let Some(permit) = budget.acquire(bytes, &stop) else {
                return;
            };
            if !send(SseItem::Event(QueuedEvent {
                env,
                _permit: permit,
            })) || gap
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::EventScope;
    use std::cell::Cell;
    use std::io::Cursor;
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    fn envelope(seq: u64) -> DaemonEventEnvelope {
        DaemonEventEnvelope {
            seq,
            ts_ms: 0,
            scope: EventScope::default(),
            event: EventMsg::Warning {
                message: "中文 🎯".into(),
            },
        }
    }

    fn frame(env: &DaemonEventEnvelope) -> String {
        format!(
            "id: {}\nevent: {}\ndata: {}\n\n",
            env.seq,
            env.event.type_tag(),
            serde_json::to_string(env).unwrap()
        )
    }

    fn read(input: impl Into<Vec<u8>>, cursor: Option<u64>) -> Vec<SseItem> {
        let (tx, rx) = sync_channel(16);
        let wakes = Cell::new(0);
        read_stream(
            Box::new(Cursor::new(input.into())),
            tx,
            Arc::new(StreamStop::default()),
            cursor,
            Some("run-1".into()),
            || wakes.set(wakes.get() + 1),
        );
        let items: Vec<_> = rx.into_iter().collect();
        assert_eq!(wakes.get(), items.len());
        items
    }

    #[test]
    fn frame_metadata_must_match_envelope() {
        let env = envelope(17);
        assert!(validate_frame(Some("17"), Some("warning"), &env).is_ok());
        assert!(validate_frame(Some("16"), Some("warning"), &env).is_err());
        assert!(validate_frame(Some("17"), Some("error"), &env).is_err());
    }

    #[test]
    fn event_frame_requires_numeric_id_and_event_tag() {
        let env = envelope(17);
        assert!(validate_frame(None, Some("warning"), &env).is_err());
        assert!(validate_frame(Some("17x"), Some("warning"), &env).is_err());
        assert!(validate_frame(Some("+17"), Some("warning"), &env).is_err());
        assert!(validate_frame(Some("17"), None, &env).is_err());
        let max = envelope(u64::MAX);
        assert_eq!(parse_frame(frame(&max).as_bytes()).unwrap(), Some(max));
        assert!(validate_frame(Some("18446744073709551616"), Some("warning"), &env).is_err());
    }

    #[test]
    fn utf8_crlf_and_multiline_data_can_split_at_every_byte() {
        let env = envelope(17);
        let json = serde_json::to_string_pretty(&env)
            .unwrap()
            .replace('\n', "\r\ndata: ");
        let wire = format!("\n: keep-alive\r\n\r\nid: 17\r\nevent: warning\ndata: {json}\r\n\r\n");
        let mut decoder = Decoder::default();
        let events: Vec<_> = wire
            .as_bytes()
            .chunks(1)
            .filter_map(|mut byte| decoder.next(&mut byte).unwrap())
            .collect();
        let frame_bytes = wire.len() - wire.find("id:").unwrap();
        assert_eq!(events, [(env, frame_bytes)]);
        assert!(decoder.buf.is_empty());
    }

    #[test]
    fn malformed_frames_never_echo_input_or_allow_later_events_through() {
        let valid = frame(&envelope(17));
        for bad in [
            valid.replace("id: 17", "id: PRIVATE"),
            valid.replace("event: warning", "event: PRIVATE"),
            valid.replace("warning\"", "PRIVATE\""),
            format!("id: 12\n{valid}"),
            format!("event: PRIVATE\n{valid}"),
            "id: 18\nevent: warning\n\n".to_owned(),
        ] {
            let items = read(format!("{valid}{bad}{valid}"), None);
            assert!(matches!(
                items.as_slice(),
                [SseItem::Opened(_), SseItem::Event(_), SseItem::DecodeError(reason)]
                    if !reason.contains("PRIVATE")
            ));
        }
        // Even complete JSON is provisional until the blank line is received.
        let next = frame(&envelope(18));
        let truncated = format!("{valid}{}", next.strip_suffix('\n').unwrap());
        assert!(matches!(
            read(truncated, None).as_slice(),
            [SseItem::Opened(_), SseItem::Event(queued), SseItem::Disconnected(_)]
                if queued.env.seq == 17
        ));
        let mut invalid_utf8 = valid.into_bytes();
        let at = invalid_utf8.iter().position(|&b| b >= 128).unwrap();
        invalid_utf8[at] = 0xff;
        assert!(matches!(
            read(invalid_utf8, None).as_slice(),
            [SseItem::Opened(_), SseItem::DecodeError(_)]
        ));
    }

    #[test]
    fn frame_limit_includes_separators_and_unterminated_data() {
        let mut decoder = Decoder::default();
        let mut input = vec![b'x'; MAX_FRAME_BYTES - 2];
        input[0] = b':';
        assert!(decoder.next(&mut input.as_slice()).unwrap().is_none());
        assert!(decoder.next(&mut &b"\n\n"[..]).unwrap().is_none());
        assert!(decoder.buf.is_empty());
        assert!(decoder.next(&mut input.as_slice()).unwrap().is_none());
        assert!(decoder.next(&mut &b"xxx"[..]).is_err());
        assert!(decoder.buf.len() <= MAX_FRAME_BYTES);
    }

    #[test]
    fn duplicate_does_not_rewind_and_gap_ends_the_batch_after_delivery() {
        let input: String = [17, 14, 18, 20, 21]
            .into_iter()
            .map(|n| frame(&envelope(n)))
            .collect();
        let items = read(input.clone(), None);
        assert!(matches!(items.first(), Some(SseItem::Opened(Some(epoch))) if epoch == "run-1"));
        let seqs: Vec<_> = items[1..]
            .iter()
            .map(|item| match item {
                SseItem::Event(queued) => queued.env.seq,
                _ => panic!("unexpected stream item"),
            })
            .collect();
        assert_eq!(seqs, [17, 14, 18, 20]);
        assert!(
            matches!(read(input, Some(12)).as_slice(), [SseItem::Opened(_), SseItem::Event(queued)] if queued.env.seq == 17)
        );
        assert!(matches!(
            read(frame(&envelope(17)), None).as_slice(),
            [
                SseItem::Opened(_),
                SseItem::Event(_),
                SseItem::Disconnected(_)
            ]
        ));
    }

    fn resync(head: u64) -> DaemonEventEnvelope {
        let mut control = envelope(head);
        control.event = EventMsg::ResyncRequired {
            earliest_available_seq: head.saturating_sub(1),
            latest_seq: head,
            reason: "prior_run_diverged".into(),
        };
        control
    }

    #[test]
    fn resync_keeps_the_live_tail_in_order_across_new_heads_and_restarts() {
        for head in [0, 2, 42, 80] {
            let mut reasoning = envelope(head + 1);
            reasoning.event = EventMsg::AgentReasoningDelta {
                delta: "实时片段".into(),
            };
            let expected = [
                resync(head),
                reasoning,
                envelope(head + 2),
                resync(head + 10),
                envelope(head + 11),
            ];
            let items = read(expected.iter().map(frame).collect::<String>(), Some(42));
            assert!(matches!(items.first(), Some(SseItem::Opened(_))));
            assert!(matches!(items.last(), Some(SseItem::Disconnected(_))));
            assert_eq!(items.len(), expected.len() + 2);
            for (item, env) in items[1..].iter().zip(&expected) {
                assert!(matches!(item, SseItem::Event(queued) if &queued.env == env));
            }
        }
    }

    #[test]
    fn live_reasoning_after_resync_obeys_the_same_single_slot_and_byte_budget() {
        let mut input = frame(&resync(8));
        for seq in 9..=520 {
            let mut env = envelope(seq);
            env.event = EventMsg::AgentReasoningDelta {
                delta: "推理片段".into(),
            };
            input.push_str(&frame(&env));
        }
        let timeout = Duration::from_secs(3);
        let (tx, rx) = sync_channel(1);
        let (wake, observed) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            read_stream(
                Box::new(Cursor::new(input.into_bytes())),
                tx,
                Arc::new(StreamStop::default()),
                Some(42),
                None,
                || wake.send(()).unwrap(),
            );
        });
        assert!(matches!(rx.recv_timeout(timeout), Ok(SseItem::Opened(_))));
        observed.recv_timeout(timeout).unwrap();
        observed.recv_timeout(timeout).unwrap();
        // The control frame occupies the only slot until recovery consumes it.
        assert!(matches!(
            observed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        let SseItem::Event(control) = rx.recv_timeout(timeout).unwrap() else {
            panic!("missing resync frame");
        };
        let budget = Arc::clone(&control._permit.budget);
        assert_eq!(control.into_inner(), resync(8));
        for seq in 9..=520 {
            let SseItem::Event(queued) = rx.recv_timeout(timeout).unwrap() else {
                panic!("missing live tail");
            };
            assert!(Arc::ptr_eq(&budget, &queued._permit.budget));
            let env = queued.into_inner();
            assert_eq!(env.seq, seq);
            assert!(matches!(env.event, EventMsg::AgentReasoningDelta { .. }));
        }
        assert!(matches!(
            rx.recv_timeout(timeout),
            Ok(SseItem::Disconnected(_))
        ));
        worker.join().unwrap();
        assert_eq!(budget.used.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ordinary_gap_after_a_lower_resync_still_stops_at_the_first_missing_sequence() {
        let input = [
            resync(2),
            envelope(3),
            envelope(2),
            envelope(5),
            envelope(6),
        ];
        let items = read(input.iter().map(frame).collect::<String>(), Some(42));
        assert_eq!(items.len(), 5);
        for (item, env) in items[1..].iter().zip(&input) {
            assert!(matches!(item, SseItem::Event(queued) if &queued.env == env));
        }
    }

    #[test]
    fn invalid_control_or_malformed_tail_stops_without_exposing_the_payload() {
        let mut control = resync(2);
        for (earliest_available_seq, latest_seq) in [(0, 42), (3, 2)] {
            control.event = EventMsg::ResyncRequired {
                earliest_available_seq,
                latest_seq,
                reason: "PRIVATE".into(),
            };
            assert!(matches!(read(frame(&control), Some(42)).as_slice(),
                [SseItem::Opened(_), SseItem::DecodeError(reason)] if !reason.contains("PRIVATE")));
        }
        let invalid = frame(&envelope(3)).replace("id: 3", "id: PRIVATE");
        let items = read(
            frame(&resync(2)) + &invalid + &frame(&envelope(4)),
            Some(42),
        );
        assert!(matches!(
            items.as_slice(),
            [SseItem::Opened(_), SseItem::Event(queued), SseItem::DecodeError(reason)]
                if queued.env == resync(2) && !reason.contains("PRIVATE")
        ));
    }

    #[test]
    fn cancelling_at_the_resync_frame_discards_the_remaining_chunk() {
        let stop = Arc::new(StreamStop::default());
        let (tx, rx) = sync_channel(4);
        let wakes = Cell::new(0);
        let input = frame(&resync(2)) + &frame(&envelope(3));
        read_stream(
            Box::new(Cursor::new(input.into_bytes())),
            tx,
            Arc::clone(&stop),
            Some(42),
            None,
            || {
                wakes.set(wakes.get() + 1);
                if wakes.get() == 2 {
                    stop.cancel();
                }
            },
        );
        let items: Vec<_> = rx.into_iter().collect();
        assert!(matches!(
            items.as_slice(),
            [SseItem::Opened(_), SseItem::Event(queued)] if queued.env == resync(2)
        ));
        assert_eq!(wakes.get(), 2);
    }

    #[test]
    fn full_byte_budget_resumes_on_dequeue_and_releases_on_receiver_drop() {
        let (tx, rx) = sync_channel(4);
        let reader = thread::spawn(move || {
            let budget = QueueBudget::new();
            let stop = StreamStop::default();
            for seq in 1..=3 {
                let permit = budget.acquire(MAX_FRAME_BYTES, &stop).unwrap();
                tx.send(QueuedEvent {
                    env: envelope(seq),
                    _permit: permit,
                })
                .unwrap();
            }
        });
        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let budget = Arc::clone(&first._permit.budget);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !budget.waiting.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "reader did not pause");
            thread::yield_now();
        }
        assert_eq!(budget.used.load(Ordering::SeqCst), QUEUE_BYTES);
        assert_eq!(first.into_inner().seq, 1);
        let second = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(second.env.seq, 2);
        reader.join().unwrap();
        assert_eq!(budget.used.load(Ordering::SeqCst), QUEUE_BYTES);
        drop(rx);
        assert_eq!(budget.used.load(Ordering::SeqCst), MAX_FRAME_BYTES);
        drop(second);
        assert_eq!(budget.used.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancellation_wakes_a_parked_reader_without_releasing_queue_bytes() {
        let timeout = Duration::from_secs(3);
        let stop = Arc::new(StreamStop::default());
        let reader_stop = Arc::clone(&stop);
        let (permits_tx, permits_rx) = sync_channel(1);
        let (done_tx, done_rx) = sync_channel(1);
        let worker = thread::spawn(move || {
            let _poll = reader_stop.register().unwrap();
            let budget = QueueBudget::new();
            let first = budget.acquire(MAX_FRAME_BYTES, &reader_stop).unwrap();
            let second = budget.acquire(MAX_FRAME_BYTES, &reader_stop).unwrap();
            permits_tx.send((first, second)).unwrap();
            assert!(budget.acquire(1, &reader_stop).is_none());
            done_tx.send(()).unwrap();
        });
        let permits = permits_rx.recv_timeout(timeout).unwrap();
        let budget = Arc::clone(&permits.0.budget);
        let deadline = std::time::Instant::now() + timeout;
        while !budget.waiting.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "reader did not pause");
            thread::yield_now();
        }
        stop.cancel();
        done_rx.recv_timeout(timeout).unwrap();
        worker.join().unwrap();
        assert_eq!(budget.used.load(Ordering::SeqCst), QUEUE_BYTES);
        drop(permits);
        assert_eq!(budget.used.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancellation_breaks_byte_budget_wait_and_failed_send_does_not_wake() {
        let budget = QueueBudget::new();
        let stop = StreamStop::default();
        let _first = budget.acquire(MAX_FRAME_BYTES, &stop).unwrap();
        let _second = budget.acquire(MAX_FRAME_BYTES, &stop).unwrap();
        stop.cancel();
        assert!(budget.acquire(1, &stop).is_none());
        let (tx, rx) = sync_channel(1);
        drop(rx);
        let stop = Arc::new(StreamStop::default());
        read_stream(Box::new(std::io::empty()), tx, stop, None, None, || {
            panic!("failed send woke UI")
        });
    }
}
