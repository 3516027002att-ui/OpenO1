use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use openo1_core::{ApprovalBroker, ApprovalResolveResult};
use openo1_protocol::DaemonEventEnvelope;
use openo1_protocol::Event;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::PendingApprovalView;
use openo1_protocol::ReviewDecision;
use openo1_storage::EventReplayFilter;
use openo1_storage::Storage;
use openo1_storage::StorageResult;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::broadcast;
use tokio::sync::mpsc;

use crate::error::RuntimeResult;
use crate::lifecycle::TaskPermit;

pub const DEFAULT_EVENT_RING_CAPACITY: usize = 8_192;
const BROADCAST_CHANNEL_CAPACITY: usize = 4_096;
const EVENT_WRITE_GAP: &str = "durable event log write failed; refresh snapshots";

/// Callback invoked for every `EventMsg` passing through [`EventBus::spawn_event_bridge`].
pub type EventObserver = Box<dyn FnMut(&EventMsg) + Send + 'static>;
pub(crate) type ScopedEventObserver = Box<dyn FnMut(&EventScope, &EventMsg) + Send + 'static>;

/// Subscription / replay scope filter matching `GET /v1/events?project_id=&chat_id=&work_id=`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFilter {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub work_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

impl EventFilter {
    pub fn matches_scope(&self, scope: &EventScope) -> bool {
        scope.matches_filter(
            self.project_id.as_deref(),
            self.chat_id.as_deref(),
            self.work_id.as_deref(),
        )
    }

    fn matches_envelope(&self, env: &DaemonEventEnvelope) -> bool {
        is_global_control_event(&env.event) || self.matches_scope(&env.scope)
    }
}

/// Global control events (`resync_required`, `desktop_lease_changed`) always bypass
/// `project_id` / `chat_id` / `work_id` SSE scope filters so client UI banners react
/// immediately to stream lag or desktop emergency stop.
fn is_global_control_event(event: &EventMsg) -> bool {
    matches!(
        event,
        EventMsg::ResyncRequired { .. } | EventMsg::DesktopLeaseChanged { .. }
    )
}

/// Replay result returned by [`EventBus::replay_since`] and [`EventBus::open_stream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReplayBatch {
    pub events: Vec<DaemonEventEnvelope>,
    /// Populated with a synthetic `EventMsg::ResyncRequired` envelope when the client cursor
    /// fell behind the ring buffer start or is ahead of the current stream head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync_required: Option<DaemonEventEnvelope>,
    pub earliest_available_seq: u64,
    pub latest_seq: u64,
}

/// A replay snapshot for streaming consumers. Keep SQLite results owned and
/// share ring entries with live subscribers until each reader consumes them.
pub struct SharedEventReplay {
    prefix: EventReplayBatch,
    ring: Vec<Arc<DaemonEventEnvelope>>,
}

impl SharedEventReplay {
    fn from_owned(prefix: EventReplayBatch) -> Self {
        Self {
            prefix,
            ring: Vec::new(),
        }
    }

    fn into_owned(mut self) -> EventReplayBatch {
        self.prefix
            .events
            .extend(self.ring.into_iter().map(Arc::unwrap_or_clone));
        self.prefix
    }

    pub fn latest_seq(&self) -> u64 {
        self.prefix.latest_seq
    }

    /// A synthetic recovery event is delivered instead of any partial replay.
    pub fn into_events(self) -> impl Iterator<Item = Arc<DaemonEventEnvelope>> {
        self.prefix
            .resync_required
            .into_iter()
            .chain(self.prefix.events)
            .map(Arc::new)
            .chain(self.ring)
    }
}

/// Live filtered subscription over [`EventBus`].
pub struct EventSubscription {
    rx: broadcast::Receiver<Arc<DaemonEventEnvelope>>,
    filter: EventFilter,
    bus: Arc<EventBus>,
    /// The replay snapshot (or lag notification) already covered this prefix.
    through_seq: u64,
}

impl EventSubscription {
    /// Receives the next matching live event envelope.
    /// If the subscriber lagged behind the broadcast channel, synthesizes an explicit
    /// `EventMsg::ResyncRequired` envelope so the SSE client can cleanly re-fetch snapshots.
    pub async fn recv(&mut self) -> Option<DaemonEventEnvelope> {
        self.recv_shared().await.map(Arc::unwrap_or_clone)
    }

    /// Same filtering and lag recovery as [`Self::recv`], sharing the payload
    /// with the broadcast channel, ring and other readers.
    pub async fn recv_shared(&mut self) -> Option<Arc<DaemonEventEnvelope>> {
        loop {
            match self.rx.recv().await {
                Ok(env) => {
                    if env.seq > self.through_seq && self.filter.matches_envelope(&env) {
                        return Some(env);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let (earliest, latest) = self.bus.seq_bounds();
                    self.through_seq = latest;
                    return Some(Arc::new(DaemonEventEnvelope {
                        seq: latest,
                        ts_ms: now_epoch_ms(),
                        scope: EventScope::default(),
                        event: EventMsg::ResyncRequired {
                            earliest_available_seq: earliest,
                            latest_seq: latest,
                            reason: format!(
                                "live subscriber lagged by {skipped} events; resync snapshot required"
                            ),
                        },
                    }));
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

struct RingState {
    ring: VecDeque<Arc<DaemonEventEnvelope>>,
    // Use the storage namespace directly. No registration gap on create
    // and no window for late events to enter SQLite after deletion.
    chats: openo1_storage::ChatsRepo,
    capacity: usize,
    latest_seq: u64,
    /// SQLite `MAX(seq)` observed at daemon startup (boundary between historical DB events and live ring).
    boot_db_latest_seq: u64,
    /// A cursor without an epoch cannot prove which instance issued it.
    has_previous_epoch: bool,
    /// A failed durable publication invalidates every earlier snapshot cursor,
    /// including filtered streams and requests needing a SQLite prefix.
    last_write_gap: u64,
    evicted_any: bool,
}

impl RingState {
    fn new(
        capacity: usize,
        initial_seq: u64,
        has_previous_epoch: bool,
        chats: openo1_storage::ChatsRepo,
    ) -> Self {
        let cap = capacity.max(64);
        Self {
            ring: VecDeque::with_capacity(cap.min(16_384)),
            chats,
            capacity: cap,
            latest_seq: initial_seq,
            boot_db_latest_seq: initial_seq,
            has_previous_epoch,
            last_write_gap: 0,
            evicted_any: false,
        }
    }

    fn push_event(
        &mut self,
        ts_ms: u64,
        scope: EventScope,
        event: EventMsg,
    ) -> Arc<DaemonEventEnvelope> {
        self.latest_seq = self.latest_seq.saturating_add(1);
        let env = Arc::new(DaemonEventEnvelope {
            seq: self.latest_seq,
            ts_ms,
            scope,
            event,
        });
        if self.ring.len() >= self.capacity {
            self.ring.pop_front();
            self.evicted_any = true;
        }
        let replay = if self.temporary(env.scope.chat_id.as_deref()) {
            Self::live_only_marker(&env)
        } else {
            Arc::clone(&env)
        };
        self.ring.push_back(replay);
        env
    }

    fn temporary(&self, chat_id: Option<&str>) -> bool {
        chat_id.is_some_and(|id| self.chats.is_temporary_id(id))
    }

    // An empty reasoning delta is the existing internal gap marker. It never
    // goes on the wire. Preserve the scope so unrelated replays can continue.
    fn live_only_marker(env: &DaemonEventEnvelope) -> Arc<DaemonEventEnvelope> {
        Arc::new(DaemonEventEnvelope {
            seq: env.seq,
            ts_ms: env.ts_ms,
            scope: env.scope.clone(),
            event: EventMsg::AgentReasoningDelta {
                delta: String::new(),
            },
        })
    }

    fn earliest_ring_seq(&self) -> Option<u64> {
        self.ring.front().map(|e| e.seq)
    }

    fn push_write_gap(&mut self) -> Arc<DaemonEventEnvelope> {
        let latest_seq = self.latest_seq.saturating_add(1);
        self.last_write_gap = latest_seq;
        self.push_event(
            now_epoch_ms(),
            EventScope::default(),
            EventMsg::ResyncRequired {
                earliest_available_seq: latest_seq,
                latest_seq,
                reason: EVENT_WRITE_GAP.into(),
            },
        )
    }
}

/// Hybrid persistent + bounded in-memory ring [`EventBus`].
///
/// - Durable state events persist to SQLite `event_log(seq)` via `Storage::works().append_event_then(...)`
///   and enter the in-memory ring buffer with strictly monotonic `DaemonEventEnvelope.seq`.
/// - Streaming deltas bypass SQLite. Normal message text can replay from the bounded ring.
///   Reasoning and temporary chat events go only to live subscribers.
pub struct EventBus {
    storage: Storage,
    /// Public identity of this in-memory sequence space, independent of auth.
    epoch: String,
    /// Serializes durable SQLite event appends so SQLite commit order matches ring/broadcast order.
    durable_publish_gate: Arc<AsyncMutex<()>>,
    // Per-ID ordering precedes durable publication. Never hold the registry
    // across an await. Unrelated approvals can deliver before SQLite recovers.
    approvals: StdMutex<ApprovalState>,
    state: Arc<StdMutex<RingState>>,
    tx: broadcast::Sender<Arc<DaemonEventEnvelope>>,
}

impl EventBus {
    pub async fn new(storage: Storage, ring_capacity: usize) -> RuntimeResult<Arc<Self>> {
        let (latest_db_seq, has_previous_epoch) = storage.works().begin_event_epoch().await?;
        let (tx, _) = broadcast::channel(BROADCAST_CHANNEL_CAPACITY);
        let chats = storage.chats().clone();
        Ok(Arc::new(Self {
            storage,
            epoch: uuid::Uuid::new_v4().simple().to_string(),
            durable_publish_gate: Arc::new(AsyncMutex::new(())),
            approvals: StdMutex::new(ApprovalState::default()),
            state: Arc::new(StdMutex::new(RingState::new(
                ring_capacity,
                latest_db_seq,
                has_previous_epoch,
                chats,
            ))),
            tx,
        }))
    }

    /// Ephemeral deltas never enter SQLite. Only normal message text can be replayed.
    pub const fn is_ephemeral_delta(event: &EventMsg) -> bool {
        matches!(
            event,
            EventMsg::AgentMessageDelta { .. } | EventMsg::AgentReasoningDelta { .. }
        )
    }

    pub fn latest_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest_seq
    }

    /// Pair this with the last applied cursor, never with an uncommitted read.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn seq_bounds(&self) -> (u64, u64) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let earliest = guard
            .earliest_ring_seq()
            .unwrap_or(guard.boot_db_latest_seq.min(guard.latest_seq));
        (earliest, guard.latest_seq)
    }

    /// Broadcast deltas live and persist durable state events to SQLite.
    /// A failed append returns and broadcasts a global recovery envelope.
    /// Business state may already be committed, so do not retry the operation.
    pub async fn publish(&self, scope: EventScope, event: EventMsg) -> DaemonEventEnvelope {
        if Self::is_ephemeral_delta(&event) {
            return self.publish_ephemeral(scope, event);
        }
        if scope.chat_id.is_some() {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.temporary(scope.chat_id.as_deref()) {
                return self.broadcast_live(state, scope, event);
            }
        }

        let gate = Arc::clone(&self.durable_publish_gate).lock_owned().await;
        let state = Arc::clone(&self.state);
        let tx = self.tx.clone();
        // The bounded writer owns the gate through commit and broadcast, even
        // when the HTTP handler or task waiting for this receipt disappears.
        let env = self
            .storage
            .works()
            .append_event_then(scope, event, move |result| {
                let _gate = gate;
                Self::deliver_receipt(&state, &tx, result)
            })
            .await;
        env.as_ref().clone()
    }

    fn deliver_receipt(
        state: &StdMutex<RingState>,
        tx: &broadcast::Sender<Arc<DaemonEventEnvelope>>,
        result: StorageResult<DaemonEventEnvelope>,
    ) -> Arc<DaemonEventEnvelope> {
        if result.is_err() {
            tracing::warn!("durable event write failed; requiring snapshot recovery");
        }
        let mut guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let env = match result {
            Ok(row) => guard.push_event(row.ts_ms, row.scope, row.event),
            Err(_) => guard.push_write_gap(),
        };
        let _ = tx.send(Arc::clone(&env));
        env
    }

    fn approvals(&self) -> std::sync::MutexGuard<'_, ApprovalState> {
        self.approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) async fn order_approval(self: &Arc<Self>, id: &str) -> ApprovalPublisher {
        let id: Arc<str> = Arc::from(id);
        let (gate, request_gate) = {
            let mut state = self.approvals();
            let slot = state.active.entry(Arc::clone(&id)).or_default();
            slot.users += 1;
            (Arc::clone(&slot.gate), Arc::clone(&slot.request_gate))
        };
        // Register before waiting. Cancellation during lock acquisition must
        // release this reference too, even for an unknown HTTP request ID.
        let mut publisher = ApprovalPublisher {
            bus: Arc::clone(self),
            id,
            guard: None,
            request_gate,
        };
        publisher.guard = Some(gate.lock_owned().await);
        publisher
    }

    /// Called after the broker has synchronously cancelled this scope's live
    /// waiters. An answer may have won before its request ever reached SQLite.
    pub(crate) async fn wait_for_approval_receipts(&self, scope_id: &str) {
        let gates: Vec<_> = self
            .approvals()
            .active
            .values()
            .filter(|slot| slot.scope.as_deref() == Some(scope_id))
            .map(|slot| (Arc::clone(&slot.gate), Arc::clone(&slot.request_gate)))
            .collect();
        for (gate, request_gate) in gates {
            drop(gate.lock().await);
            drop(request_gate.lock().await);
        }
    }

    /// Make a single pass at scope exit or shutdown. A failed audit never
    /// triggers an unbounded retry loop on the live publication path.
    pub(crate) async fn repair_approval_audits(self: &Arc<Self>, scope_id: Option<&str>) {
        let ids: Vec<_> = self
            .approvals()
            .repairs
            .iter()
            .filter(|entry| {
                scope_id.is_none_or(|id| {
                    let view = &entry.view;
                    view.work_id.as_deref().unwrap_or(&view.scope_id) == id
                })
            })
            .map(|entry| entry.view.approval_id.clone())
            .collect();
        for id in ids {
            self.order_approval(&id).await.repair().await;
        }
    }

    pub(crate) fn approval_audit_failures(&self) -> (usize, usize) {
        let state = self.approvals();
        (state.repairs.len(), state.discarded)
    }

    /// Synchronously publishes a non-durable (or callback-originated) event into the ring and broadcast.
    pub fn publish_ephemeral(&self, scope: EventScope, event: EventMsg) -> DaemonEventEnvelope {
        if matches!(&event, EventMsg::AgentReasoningDelta { delta } if delta.is_empty()) {
            let latest_seq = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .latest_seq;
            return DaemonEventEnvelope {
                seq: latest_seq,
                ts_ms: now_epoch_ms(),
                scope,
                event,
            };
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.broadcast_live(state, scope, event)
    }

    fn broadcast_live(
        &self,
        mut guard: std::sync::MutexGuard<'_, RingState>,
        scope: EventScope,
        event: EventMsg,
    ) -> DaemonEventEnvelope {
        let env = guard.push_event(now_epoch_ms(), scope, event);
        let _ = self.tx.send(Arc::clone(&env));
        drop(guard);
        env.as_ref().clone()
    }

    /// Subscribes to live filtered events starting from the current stream head.
    pub fn subscribe(self: &Arc<Self>, filter: EventFilter) -> EventSubscription {
        EventSubscription {
            rx: self.tx.subscribe(),
            filter,
            bus: Arc::clone(self),
            through_seq: 0,
        }
    }

    /// Zero-gap stream opener: subscribes to the broadcast channel BEFORE snapshotting/replaying
    /// `since_seq` so no concurrent publish between replay and live streaming can ever be missed.
    pub async fn open_stream(
        self: &Arc<Self>,
        since_seq: Option<u64>,
        filter: EventFilter,
    ) -> RuntimeResult<(EventReplayBatch, EventSubscription)> {
        self.open_stream_with_epoch(since_seq, None, filter).await
    }

    /// An epoch qualifies the cursor, not the connection. Subscribing before
    /// the replay decision also covers events published during recovery.
    pub async fn open_stream_with_epoch(
        self: &Arc<Self>,
        since_seq: Option<u64>,
        cursor_epoch: Option<&str>,
        filter: EventFilter,
    ) -> RuntimeResult<(EventReplayBatch, EventSubscription)> {
        let (batch, sub) = self
            .open_shared_stream_with_epoch(since_seq, cursor_epoch, filter)
            .await?;
        Ok((batch.into_owned(), sub))
    }

    /// Subscribe before replay, then exclude the entire snapshot prefix from the
    /// subscription, even when the snapshot could only emit a resync notice.
    pub async fn open_shared_stream_with_epoch(
        self: &Arc<Self>,
        since_seq: Option<u64>,
        cursor_epoch: Option<&str>,
        mut filter: EventFilter,
    ) -> RuntimeResult<(SharedEventReplay, EventSubscription)> {
        let mut sub = self.subscribe(filter.clone());
        let batch = match since_seq {
            Some(cursor) => {
                if filter.limit.is_none() {
                    let ring_cap = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .capacity;
                    filter.limit = Some(ring_cap);
                }
                self.replay_since_with_epoch(cursor, cursor_epoch, filter)
                    .await?
            }
            None => {
                let (earliest, latest) = self.seq_bounds();
                SharedEventReplay::from_owned(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: None,
                    earliest_available_seq: earliest,
                    latest_seq: latest,
                })
            }
        };
        sub.through_seq = batch.latest_seq();
        Ok((batch, sub))
    }

    /// Replays events strictly after `since_seq` honoring `filter`.
    /// Emits `resync_required = Some(DaemonEventEnvelope { event: EventMsg::ResyncRequired { .. } })`
    /// if the client fell behind the ring buffer start or holds a stale future cursor across restart.
    pub async fn replay_since(
        &self,
        since_seq: u64,
        filter: EventFilter,
    ) -> RuntimeResult<EventReplayBatch> {
        self.replay_since_with_epoch(since_seq, None, filter)
            .await
            .map(SharedEventReplay::into_owned)
    }

    async fn replay_since_with_epoch(
        &self,
        since_seq: u64,
        cursor_epoch: Option<&str>,
        filter: EventFilter,
    ) -> RuntimeResult<SharedEventReplay> {
        let max_limit = filter.limit.unwrap_or(1_000).clamp(1, 16_384);

        enum ReplayDecision {
            Ready(Box<EventReplayBatch>),
            ReadyFromRing {
                events: Vec<Arc<DaemonEventEnvelope>>,
                earliest_available_seq: u64,
                latest_seq: u64,
            },
            NeedSqlite {
                boot_db_latest: u64,
                latest_seq: u64,
                ring_tail: Vec<Arc<DaemonEventEnvelope>>,
            },
        }

        let decision = {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let latest_seq = guard.latest_seq;
            let earliest_ring = guard.earliest_ring_seq();

            let live_only_gap = |earliest_available_seq| {
                SharedEventReplay::from_owned(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: Some(DaemonEventEnvelope {
                        seq: latest_seq,
                        ts_ms: now_epoch_ms(),
                        scope: EventScope::default(),
                        event: EventMsg::ResyncRequired {
                            earliest_available_seq,
                            latest_seq,
                            reason: "live-only event gap; refresh snapshots".into(),
                        },
                    }),
                    earliest_available_seq,
                    latest_seq,
                })
            };

            // Compare epochs before comparing numbers. An old bus may have
            // assigned today's exact head (or a later ring seq) to a delta.
            // Within this epoch the boot head is a valid snapshot cursor,
            // including while no event has yet been published. The normal
            // ring eviction, replay limit and future-cursor checks still apply.
            let incompatible_cursor = match cursor_epoch {
                Some(epoch) => epoch != self.epoch || since_seq < guard.boot_db_latest_seq,
                None => {
                    // A previous run can have emitted arbitrarily many
                    // non-durable events above the SQLite boot boundary.
                    // Explicit zero still asks for available history.
                    since_seq > 0 && guard.has_previous_epoch
                }
            };
            if since_seq < guard.last_write_gap {
                let earliest = guard
                    .last_write_gap
                    .max(earliest_ring.unwrap_or(latest_seq));
                return Ok(SharedEventReplay::from_owned(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: Some(DaemonEventEnvelope {
                        seq: latest_seq,
                        ts_ms: now_epoch_ms(),
                        scope: EventScope::default(),
                        event: EventMsg::ResyncRequired {
                            earliest_available_seq: earliest,
                            latest_seq,
                            reason: EVENT_WRITE_GAP.into(),
                        },
                    }),
                    earliest_available_seq: earliest,
                    latest_seq,
                }));
            } else if incompatible_cursor {
                let earliest = earliest_ring.unwrap_or(latest_seq);
                let resync = DaemonEventEnvelope {
                    seq: latest_seq,
                    ts_ms: now_epoch_ms(),
                    scope: EventScope::default(),
                    event: EventMsg::ResyncRequired {
                        earliest_available_seq: earliest,
                        latest_seq,
                        reason: "cursor does not belong to this event stream; full snapshot resync required".to_owned(),
                    },
                };
                ReplayDecision::Ready(Box::new(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: Some(resync),
                    earliest_available_seq: earliest,
                    latest_seq,
                }))
            } else if since_seq == latest_seq {
                ReplayDecision::Ready(Box::new(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: None,
                    earliest_available_seq: earliest_ring.unwrap_or(latest_seq),
                    latest_seq,
                }))
            } else if since_seq > latest_seq {
                let earliest = earliest_ring.unwrap_or(guard.boot_db_latest_seq.min(latest_seq));
                let resync = DaemonEventEnvelope {
                    seq: latest_seq,
                    ts_ms: now_epoch_ms(),
                    scope: EventScope::default(),
                    event: EventMsg::ResyncRequired {
                        earliest_available_seq: earliest,
                        latest_seq,
                        reason: format!(
                            "client cursor since_seq={since_seq} is ahead of current stream head {latest_seq} (daemon may have restarted)"
                        ),
                    },
                };
                ReplayDecision::Ready(Box::new(EventReplayBatch {
                    events: Vec::new(),
                    resync_required: Some(resync),
                    earliest_available_seq: earliest,
                    latest_seq,
                }))
            } else if let Some(ring_start) = earliest_ring {
                if since_seq.saturating_add(1) >= ring_start {
                    // Fast path: every event after `since_seq` (both durable & deltas) is in RAM!
                    // Binary search O(log R) over the sorted VecDeque slices.
                    let available = usize::try_from(latest_seq - since_seq).unwrap_or(usize::MAX);
                    let mut out =
                        Vec::with_capacity(max_limit.min(available).min(guard.ring.len()));
                    let mut truncated = false;
                    let (s1, s2) = guard.ring.as_slices();
                    let idx1 = s1.partition_point(|e| e.seq <= since_seq);
                    let idx2 = s2.partition_point(|e| e.seq <= since_seq);
                    for env in s1[idx1..].iter().chain(&s2[idx2..]) {
                        if !filter.matches_envelope(env) {
                            continue;
                        }
                        if matches!(&env.event, EventMsg::AgentReasoningDelta { delta } if delta.is_empty()) {
                            return Ok(live_only_gap(ring_start));
                        }
                        if out.len() >= max_limit {
                            truncated = true;
                            break;
                        }
                        out.push(Arc::clone(env));
                    }
                    if truncated {
                        let resync = DaemonEventEnvelope {
                            seq: latest_seq,
                            ts_ms: now_epoch_ms(),
                            scope: EventScope::default(),
                            event: EventMsg::ResyncRequired {
                                earliest_available_seq: ring_start,
                                latest_seq,
                                reason: format!(
                                    "replay window from since_seq={since_seq} exceeds max_limit={max_limit}; full snapshot resync required"
                                ),
                            },
                        };
                        ReplayDecision::Ready(Box::new(EventReplayBatch {
                            events: Vec::new(),
                            resync_required: Some(resync),
                            earliest_available_seq: ring_start,
                            latest_seq,
                        }))
                    } else {
                        ReplayDecision::ReadyFromRing {
                            events: out,
                            earliest_available_seq: ring_start,
                            latest_seq,
                        }
                    }
                } else if guard.evicted_any {
                    // Client fell behind the live memory ring buffer start -> explicit resync!
                    let resync = DaemonEventEnvelope {
                        seq: latest_seq,
                        ts_ms: now_epoch_ms(),
                        scope: EventScope::default(),
                        event: EventMsg::ResyncRequired {
                            earliest_available_seq: ring_start,
                            latest_seq,
                            reason: format!(
                                "client cursor since_seq={since_seq} fell behind live ring buffer start {ring_start}"
                            ),
                        },
                    };
                    ReplayDecision::Ready(Box::new(EventReplayBatch {
                        events: Vec::new(),
                        resync_required: Some(resync),
                        earliest_available_seq: ring_start,
                        latest_seq,
                    }))
                } else {
                    // Ring has not evicted since boot; client asks for pre-boot durable events.
                    let ring_tail: Vec<Arc<DaemonEventEnvelope>> = guard
                        .ring
                        .iter()
                        .filter(|e| e.seq > guard.boot_db_latest_seq && filter.matches_envelope(e))
                        .take(max_limit + 1)
                        .cloned()
                        .collect();
                    if ring_tail.iter().any(|env| {
                        matches!(&env.event, EventMsg::AgentReasoningDelta { delta } if delta.is_empty())
                    }) {
                        return Ok(live_only_gap(ring_start));
                    }
                    ReplayDecision::NeedSqlite {
                        boot_db_latest: guard.boot_db_latest_seq,
                        latest_seq,
                        ring_tail,
                    }
                }
            } else {
                // Ring is currently empty (fresh boot with durable history in SQLite).
                ReplayDecision::NeedSqlite {
                    boot_db_latest: guard.boot_db_latest_seq,
                    latest_seq,
                    ring_tail: Vec::new(),
                }
            }
        };

        match decision {
            ReplayDecision::Ready(batch) => Ok(SharedEventReplay::from_owned(*batch)),
            ReplayDecision::ReadyFromRing {
                events,
                earliest_available_seq,
                latest_seq,
            } => Ok(SharedEventReplay {
                prefix: EventReplayBatch {
                    events: Vec::new(),
                    resync_required: None,
                    earliest_available_seq,
                    latest_seq,
                },
                ring: events,
            }),
            ReplayDecision::NeedSqlite {
                boot_db_latest,
                latest_seq,
                ring_tail,
            } => {
                let mut events = Vec::new();
                let mut cursor = since_seq;
                let mut earliest_available_seq = 0u64;
                let mut truncated = false;

                loop {
                    let req_limit =
                        (max_limit.saturating_add(1).saturating_sub(events.len())).clamp(1, 1_000);
                    let page = self
                        .storage
                        .works()
                        .replay_events(
                            cursor,
                            EventReplayFilter {
                                project_id: filter.project_id.clone(),
                                chat_id: filter.chat_id.clone(),
                                work_id: filter.work_id.clone(),
                                limit: req_limit,
                            },
                        )
                        .await?;

                    if cursor == since_seq || page.resync_required {
                        earliest_available_seq = page.earliest_available_seq;
                        if page.resync_required {
                            let resync = DaemonEventEnvelope {
                                seq: latest_seq,
                                ts_ms: now_epoch_ms(),
                                scope: EventScope::default(),
                                event: EventMsg::ResyncRequired {
                                    earliest_available_seq: page.earliest_available_seq,
                                    latest_seq,
                                    reason: format!(
                                        "incomplete durable event_log after since_seq={since_seq} (earliest={})",
                                        page.earliest_available_seq
                                    ),
                                },
                            };
                            return Ok(SharedEventReplay::from_owned(EventReplayBatch {
                                events: Vec::new(),
                                resync_required: Some(resync),
                                earliest_available_seq: page.earliest_available_seq,
                                latest_seq,
                            }));
                        }
                    }

                    let page_len = page.events.len();
                    let last_seq = page.events.last().map(|e| e.seq);
                    let mut reached_boot_boundary = false;
                    for env in page.events {
                        if env.seq > boot_db_latest {
                            reached_boot_boundary = true;
                            break;
                        }
                        if events.len() >= max_limit {
                            truncated = true;
                            break;
                        }
                        events.push(env);
                    }

                    if truncated || reached_boot_boundary || page_len < req_limit {
                        break;
                    }
                    match last_seq {
                        Some(seq) if seq > cursor && seq < boot_db_latest => {
                            cursor = seq;
                        }
                        _ => break,
                    }
                }

                if truncated || events.len() + ring_tail.len() > max_limit {
                    let resync = DaemonEventEnvelope {
                        seq: latest_seq,
                        ts_ms: now_epoch_ms(),
                        scope: EventScope::default(),
                        event: EventMsg::ResyncRequired {
                            earliest_available_seq,
                            latest_seq,
                            reason: format!(
                                "replay window from since_seq={since_seq} exceeds max_limit={max_limit}; full snapshot resync required"
                            ),
                        },
                    };
                    return Ok(SharedEventReplay::from_owned(EventReplayBatch {
                        events: Vec::new(),
                        resync_required: Some(resync),
                        earliest_available_seq,
                        latest_seq,
                    }));
                }

                Ok(SharedEventReplay {
                    prefix: EventReplayBatch {
                        events,
                        resync_required: None,
                        earliest_available_seq,
                        latest_seq,
                    },
                    ring: ring_tail,
                })
            }
        }
    }

    /// Convert engine events to scoped publications. The returned handle is a
    /// drain waiter. Detaching or aborting it cannot cancel an admitted write.
    pub fn spawn_event_bridge(
        self: &Arc<Self>,
        base_scope: EventScope,
        approval_broker: Arc<ApprovalBroker>,
        on_event: Option<EventObserver>,
    ) -> (mpsc::UnboundedSender<Event>, tokio::task::JoinHandle<()>) {
        self.spawn_tracked_event_bridge(
            base_scope,
            approval_broker,
            on_event.map(|mut cb| {
                Box::new(move |_: &EventScope, msg: &EventMsg| cb(msg)) as ScopedEventObserver
            }),
            None,
        )
    }

    pub(crate) fn spawn_tracked_event_bridge(
        self: &Arc<Self>,
        base_scope: EventScope,
        approval_broker: Arc<ApprovalBroker>,
        mut on_event: Option<ScopedEventObserver>,
        permit: Option<TaskPermit>,
    ) -> (mpsc::UnboundedSender<Event>, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
        let bus = Arc::clone(self);
        let bridge = tokio::spawn(async move {
            let _permit = permit;
            // One notification per registered waiter at most. Never await a
            // still-live waiter when the producer closes: the turn itself is
            // waiting for this bridge to finish before cleaning up its scope.
            let (abandoned, mut cancellations) = mpsc::unbounded_channel::<PendingApprovalView>();
            loop {
                let ev = tokio::select! {
                    biased;
                    Some(view) = cancellations.recv() => {
                        bus.order_approval(&view.approval_id).await.abort(view, base_scope.project_id.clone(), "waiter_cancelled").await;
                        continue;
                    }
                    ev = rx.recv() => match ev {
                        Some(ev) => ev,
                        None => break,
                    }
                };
                let scope = resolve_event_scope(&base_scope, &ev);
                if let Some(ref mut cb) = on_event {
                    cb(&scope, &ev.msg);
                }
                match &ev.msg {
                    EventMsg::ApprovalRequested {
                        approval_id,
                        scope_id,
                        call_id,
                        ..
                    } => {
                        let publisher = bus.order_approval(approval_id).await;
                        if let Some(view) = publisher.observe(
                            &approval_broker,
                            &base_scope,
                            scope_id,
                            call_id,
                            &abandoned,
                        ) {
                            publisher
                                .commit(view, base_scope.project_id.clone(), None)
                                .await;
                        }
                    }
                    // Only a successful broker decision or a cancellation can
                    // produce a terminal approval receipt.
                    EventMsg::ApprovalResolved { .. } => {}
                    _ => {
                        bus.publish(scope, ev.msg).await;
                    }
                }
            }
            if abandoned.strong_count() > 1 {
                approval_broker.abort_observed_by(&abandoned);
            }
            drop(abandoned);
            while let Some(view) = cancellations.recv().await {
                bus.order_approval(&view.approval_id)
                    .await
                    .abort(view, base_scope.project_id.clone(), "waiter_cancelled")
                    .await;
            }
        });
        let drained = tokio::spawn(async move {
            bridge.await.expect("event bridge terminated unexpectedly");
        });
        (tx, drained)
    }
}

fn resolve_event_scope(base_scope: &EventScope, ev: &Event) -> EventScope {
    let mut scope = base_scope.clone();
    if let EventMsg::WorkerLifecycle { worker_id, .. } = &ev.msg {
        scope.worker_id = Some(worker_id.clone());
    } else if scope.worker_id.is_none()
        && matches!(
            ev.msg,
            EventMsg::ToolCallBegin { .. }
                | EventMsg::ToolCallEnd { .. }
                | EventMsg::PlanUpdate(_)
                | EventMsg::AgentReasoning { .. }
                | EventMsg::WorkContextStats(_)
        )
        && let Some(work) = scope.work_id.as_deref()
        && let Some(worker) = ev
            .id
            .strip_prefix(work)
            .and_then(|suffix| suffix.strip_prefix(':'))
            .filter(|worker| !worker.trim().is_empty())
    {
        // WorkerSupervisor sends tool/plan events through
        // ChannelEventEmitter with submission_id=run:worker.
        // A bare run ID belongs to the solo Work agent.
        scope.worker_id = Some(worker.to_owned());
    }
    scope
}

// Separate from the broker's recent-decision cache. Normal traffic cannot
// evict an unrecorded decision. Limit retained string allocations as well as
// entry count because tool summaries and actor strings are variable length.
const MAX_APPROVAL_REPAIRS: usize = 128;
const MAX_APPROVAL_REPAIR_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct ApprovalState {
    // Only owners and queued callers occupy entries. BTreeMap also releases
    // nodes after a burst of unrelated or unknown IDs.
    active: BTreeMap<Arc<str>, ApprovalSlot>,
    repairs: VecDeque<Arc<ApprovalRepair>>,
    discarded: usize,
}

#[derive(Default)]
struct ApprovalSlot {
    gate: Arc<AsyncMutex<()>>,
    // The bridge gives up the decision lock once it owns this one. A slow
    // request append orders its terminal event, never the broker delivery.
    request_gate: Arc<AsyncMutex<()>>,
    users: usize,
    scope: Option<String>,
}

impl ApprovalState {
    fn track_scope(&mut self, view: &PendingApprovalView) {
        let scope = view.work_id.as_ref().unwrap_or(&view.scope_id);
        self.active
            .get_mut(view.approval_id.as_str())
            .expect("registered approval")
            .scope = Some(scope.clone());
    }
}

struct ApprovalRepair {
    view: PendingApprovalView,
    decision: ReviewDecision,
    actor: Option<String>,
}

impl ApprovalRepair {
    fn bytes(&self) -> usize {
        let v = &self.view;
        [
            Some(&v.approval_id),
            Some(&v.scope_id),
            Some(&v.call_id),
            v.work_id.as_ref(),
            v.chat_id.as_ref(),
            v.capability.as_ref(),
            Some(&v.tool_name),
            Some(&v.reason),
            Some(&v.summary),
            self.actor.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(String::capacity)
        .sum()
    }

    fn enqueue(self, state: &mut ApprovalState) {
        let queue = &mut state.repairs;
        let bytes = self.bytes();
        if bytes > MAX_APPROVAL_REPAIR_BYTES {
            state.discarded = state.discarded.saturating_add(1);
            tracing::error!("approval audit exceeds the repair memory limit");
            return;
        }
        let mut total = bytes + queue.iter().map(|entry| entry.bytes()).sum::<usize>();
        // A retry holds a second reference while SQLite is busy. If those
        // entries alone leave too little room, eviction cannot admit this
        // receipt and would needlessly lose recoverable audits.
        if total > MAX_APPROVAL_REPAIR_BYTES {
            let pinned = queue
                .iter()
                .filter(|entry| Arc::strong_count(entry) > 1)
                .map(|entry| entry.bytes())
                .sum::<usize>();
            if pinned + bytes > MAX_APPROVAL_REPAIR_BYTES {
                state.discarded = state.discarded.saturating_add(1);
                tracing::error!("approval audit repair memory in use");
                return;
            }
        }
        while queue.len() >= MAX_APPROVAL_REPAIRS || total > MAX_APPROVAL_REPAIR_BYTES {
            // A second owner is a repair in flight. It must remain discoverable
            // while the ordering gate is released for SQLite.
            let Some(index) = queue.iter().position(|entry| Arc::strong_count(entry) == 1) else {
                state.discarded = state.discarded.saturating_add(1);
                tracing::error!("all approval audit repair slots in use");
                return;
            };
            total -= queue[index].bytes();
            queue.remove(index);
            state.discarded = state.discarded.saturating_add(1);
            tracing::error!("approval audit repair queue full; oldest receipt evicted");
        }
        queue.push_back(Arc::new(self));
    }
}

/// Acquired before observing, answering or expiring a request. A terminal
/// decision keeps its guard through the receipt and first audit-only repair.
pub(crate) struct ApprovalPublisher {
    bus: Arc<EventBus>,
    id: Arc<str>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    request_gate: Arc<AsyncMutex<()>>,
}

impl Drop for ApprovalPublisher {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut state = self.bus.approvals();
        let slot = state.active.get_mut(&self.id).expect("registered approval");
        slot.users -= 1;
        if slot.users == 0 {
            state.active.remove(&self.id);
        }
    }
}

impl ApprovalPublisher {
    fn observe(
        &self,
        broker: &ApprovalBroker,
        scope: &EventScope,
        scope_id: &str,
        call_id: &str,
        abandoned: &mpsc::UnboundedSender<PendingApprovalView>,
    ) -> Option<PendingApprovalView> {
        let mut state = self.bus.approvals();
        let view = broker.observe_pending(
            &self.id,
            scope_id,
            call_id,
            scope.work_id.as_deref(),
            scope.chat_id.as_deref(),
            abandoned,
        )?;
        state.track_scope(&view);
        Some(view)
    }

    /// Couple the synchronous delivery and its owning scope so cleanup can
    /// never observe a removed waiter without its in-flight receipt.
    pub(crate) fn resolve(
        &self,
        broker: &ApprovalBroker,
        decision: ReviewDecision,
    ) -> ApprovalResolveResult {
        let mut state = self.bus.approvals();
        let result = broker.resolve_atomic(&self.id, decision);
        if let ApprovalResolveResult::Resolved { view, .. } = &result {
            state.track_scope(view);
        }
        result
    }

    pub(crate) fn awaiting_repair(&self) -> Option<ReviewDecision> {
        self.bus
            .approvals()
            .repairs
            .iter()
            .find(|entry| entry.view.approval_id == self.id.as_ref())
            .map(|entry| entry.decision)
    }

    /// Only this method takes a second reference. A dropped retry future
    /// therefore automatically releases its claim without removing the audit.
    pub(crate) async fn repair(self) {
        let entry = {
            let state = self.bus.approvals();
            let Some(entry) = state
                .repairs
                .iter()
                .find(|entry| entry.view.approval_id == self.id.as_ref())
            else {
                return;
            };
            if Arc::strong_count(entry) > 1 {
                return;
            }
            Arc::clone(entry)
        };
        let bus = Arc::clone(&self.bus);
        drop(self);
        let result = bus
            .storage
            .works()
            .record_approval_decision(entry.view.clone(), entry.decision, entry.actor.clone())
            .await;
        if result.is_ok() {
            bus.approvals()
                .repairs
                .retain(|item| !Arc::ptr_eq(item, &entry));
        } else {
            tracing::error!("approval audit repair still unavailable");
        }
    }

    pub(crate) async fn abort(
        self,
        view: PendingApprovalView,
        project_id: Option<String>,
        source: &str,
    ) {
        self.bus.approvals().track_scope(&view);
        self.commit(
            view,
            project_id,
            Some((ReviewDecision::Abort, Some(source.into()))),
        )
        .await;
    }

    pub(crate) async fn commit(
        mut self,
        view: PendingApprovalView,
        project_id: Option<String>,
        answer: Option<(ReviewDecision, Option<String>)>,
    ) {
        // A delayed observer must never replace a delivered receipt or emit a
        // second write gap for the same unrecorded decision.
        debug_assert_eq!(self.id.as_ref(), view.approval_id);
        if self.awaiting_repair().is_some() {
            return;
        }
        // The request owns this lock before it yields the decision lock.
        // A concurrent answer can now wake its tool, but cannot write its
        // terminal event before the request finishes.
        let _request = self.request_gate.lock().await;
        if answer.is_none() {
            drop(self.guard.take());
        }
        let bus = &self.bus;
        // The live broker already owns pending requests and arbitrates their
        // terminal decisions. Keep per-request ordering but bypass both the
        // event log and the durable approval audit for temporary chats.
        if view.chat_id.is_some() {
            let state = bus
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.temporary(view.chat_id.as_deref()) {
                let scope = EventScope {
                    project_id,
                    chat_id: view.chat_id,
                    work_id: view.work_id,
                    worker_id: None,
                };
                let event = match answer {
                    None => EventMsg::ApprovalRequested {
                        approval_id: view.approval_id,
                        scope_id: view.scope_id,
                        call_id: view.call_id,
                        tool_name: view.tool_name,
                        reason: view.reason,
                        summary: view.summary,
                    },
                    Some((decision, _)) => EventMsg::ApprovalResolved {
                        approval_id: view.approval_id,
                        scope_id: view.scope_id,
                        call_id: view.call_id,
                        decision,
                    },
                };
                bus.broadcast_live(state, scope, event);
                return;
            }
        }
        let gate = Arc::clone(&bus.durable_publish_gate).lock_owned().await;
        let state = Arc::clone(&bus.state);
        let tx = bus.tx.clone();
        let repair = answer
            .as_ref()
            .map(|(decision, actor)| (view.clone(), *decision, actor.clone()));
        let failed = bus
            .storage
            .works()
            .append_approval_then(view, project_id, answer, move |result| {
                let _gate = gate;
                let failed = result.is_err();
                // A duplicate committed no change. Never allocate a ring
                // sequence for it or publish a second terminal event.
                if let Some(receipt) = result.transpose() {
                    EventBus::deliver_receipt(&state, &tx, receipt);
                }
                failed
            })
            .await;
        if failed
            && let Some((view, decision, actor)) = repair
            && bus
                .storage
                .works()
                .record_approval_decision(view.clone(), decision, actor.clone())
                .await
                .is_err()
        {
            tracing::error!("approval audit repair failed; never retry an executed tool");
            ApprovalRepair {
                view,
                decision,
                actor,
            }
            .enqueue(&mut bus.approvals());
        }
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod approval_tests;
#[cfg(test)]
mod persistence_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn scope(project_id: &str) -> EventScope {
        EventScope {
            project_id: Some(project_id.to_owned()),
            ..EventScope::default()
        }
    }

    #[tokio::test]
    async fn work_history_keeps_worker_identity_and_public_messages_only() {
        use openo1_protocol::WorkHistoryKind;

        let dir = tempdir().unwrap();
        let storage = Storage::open_in_dir(dir.path()).unwrap();
        let work = storage.works()
            .create_work(serde_json::from_str(r#"{"prompt":"test"}"#).unwrap()).await.unwrap();
        let scope = EventScope { work_id: Some(work.id.clone()), ..Default::default() };
        let bus = EventBus::new(storage.clone(), 64).await.unwrap();
        let (tx, drain) = bus.spawn_event_bridge(scope, Arc::new(ApprovalBroker::new()), None);
        let tool = || EventMsg::ToolCallEnd {
            call_id: "same-id".into(),
            tool_name: "read_file".into(),
            success: true,
            duration_ms: 20,
            output_preview: "private output".into(),
            display_meta: None,
        };
        for (id, msg) in [
            (work.id.clone(), EventMsg::AgentReasoningDelta { delta: "private".into() }),
            (work.id.clone(), EventMsg::AgentMessageDelta { delta: "partial".into() }),
            (format!("{}:reader", work.id), tool()),
            (work.id.clone(), tool()),
            (work.id.clone(), EventMsg::AgentMessage { message: "delivered".into(), role: Some(openo1_protocol::TimelineTextRole::Answer) }),
            (work.id.clone(), EventMsg::AgentMessage { message: "public".into(), role: None }),
        ] {
            tx.send(Event { id, msg }).unwrap();
        }
        drop(tx);
        drain.await.unwrap();
        let page = storage.works().work_history(&work.id, None, 3).await.unwrap();
        assert_eq!(page.events.len(), 3);
        assert!(page.events[0].worker_id.is_none());
        assert!(matches!(&page.events[1].kind, WorkHistoryKind::AgentMessage { message, role } if message == "delivered" && role.as_deref() == Some("answer")));
        assert!(matches!(&page.events[2].kind, WorkHistoryKind::AgentMessage { message, role } if message == "public" && role.is_none()));
        let prior = storage.works().work_history(&work.id, page.next_before, 2).await.unwrap();
        assert_eq!(prior.events.len(), 1);
        assert_eq!(prior.events[0].worker_id.as_deref(), Some("reader"));
        assert_eq!(prior.events[0].kind, page.events[0].kind);
        assert!(prior.next_before.is_none());
        assert!(!serde_json::to_string(&(prior, page)).unwrap().contains("private"));
    }

    #[tokio::test]
    async fn replay_and_live_subscription_keep_order_and_scope_filtering() {
        let dir = tempdir().expect("temporary storage directory");
        let storage = Storage::open_in_dir(dir.path()).expect("open storage");
        let bus = EventBus::new(storage, 64).await.expect("create event bus");
        let filter = EventFilter {
            project_id: Some("project-a".to_owned()),
            ..EventFilter::default()
        };
        let mut subscription = bus.subscribe(filter.clone());

        let durable = bus
            .publish(
                scope("project-a"),
                EventMsg::Warning {
                    message: "durable".to_owned(),
                },
            )
            .await;
        let skipped = bus.publish_ephemeral(
            scope("project-b"),
            EventMsg::AgentMessageDelta {
                delta: "filtered".to_owned(),
            },
        );
        let live = bus.publish_ephemeral(
            scope("project-a"),
            EventMsg::AgentMessageDelta {
                delta: "live".to_owned(),
            },
        );

        let replay = bus
            .replay_since(
                0,
                EventFilter {
                    limit: Some(64),
                    ..filter.clone()
                },
            )
            .await
            .expect("replay ring events");
        assert_eq!(
            replay.events.iter().map(|env| env.seq).collect::<Vec<_>>(),
            vec![durable.seq, live.seq]
        );
        assert!(replay.resync_required.is_none());
        assert_eq!(skipped.seq + 1, live.seq);

        let received_durable = subscription.recv().await.expect("durable live event");
        let received_live = subscription.recv().await.expect("ephemeral live event");
        assert_eq!(received_durable.seq, durable.seq);
        assert_eq!(received_live.seq, live.seq);
        assert_eq!(
            received_durable.scope.project_id.as_deref(),
            Some("project-a")
        );
        assert_eq!(received_live.scope.project_id.as_deref(), Some("project-a"));
    }

    #[tokio::test]
    async fn shared_replay_reuses_live_envelopes_and_reports_lag_before_the_tail() {
        let dir = tempdir().unwrap();
        let bus = EventBus::new(Storage::open_in_dir(dir.path()).unwrap(), 64)
            .await
            .unwrap();
        let filter = EventFilter {
            project_id: Some("project-a".to_owned()),
            ..Default::default()
        };
        let mut live = bus.subscribe(filter.clone());
        for project in ["project-b", "project-a"] {
            bus.publish_ephemeral(
                scope(project),
                EventMsg::AgentMessageDelta {
                    delta: project.to_owned(),
                },
            );
        }
        let (replay, mut tail) = bus
            .open_shared_stream_with_epoch(Some(0), Some(bus.epoch()), filter)
            .await
            .unwrap();
        let mut replay = replay.into_events();
        let matching = live.recv_shared().await.unwrap();
        assert_eq!(matching.seq, 2);
        assert!(Arc::ptr_eq(&matching, &replay.next().unwrap()));
        assert!(replay.next().is_none());

        // Even filtered-out events can overrun the live broadcast channel.
        for _ in 0..=BROADCAST_CHANNEL_CAPACITY {
            bus.publish_ephemeral(scope("project-b"), EventMsg::ShutdownComplete);
        }
        bus.publish_ephemeral(
            scope("project-a"),
            EventMsg::AgentReasoningDelta {
                delta: "already covered by recovery".to_owned(),
            },
        );
        let head = bus.latest_seq();
        let control = tail.recv_shared().await.unwrap();
        assert_eq!(control.seq, head);
        assert!(
            matches!(control.event, EventMsg::ResyncRequired { latest_seq, .. } if latest_seq == head)
        );
        // Even matching live events left in the receiver must not reappear
        // once the lag signal has already advanced the cursor through them.
        // A valid resume after the recovery snapshot starts from that exact head.
        let (resumed, mut sub) = bus
            .open_shared_stream_with_epoch(Some(head), Some(bus.epoch()), EventFilter::default())
            .await
            .unwrap();
        assert!(resumed.into_events().next().is_none());
        bus.publish_ephemeral(scope("project-a"), EventMsg::ShutdownComplete);
        assert_eq!(sub.recv_shared().await.unwrap().seq, head + 1);
        assert_eq!(tail.recv_shared().await.unwrap().seq, head + 1);
    }

    #[tokio::test]
    async fn reasoning_replays_from_ring_for_normal_chats_and_stays_live_only_for_temporary_chats() {
        let dir = tempdir().unwrap();
        let storage = Storage::open_in_dir(dir.path()).unwrap();
        let temp_chat = storage
            .chats()
            .create_chat(openo1_storage::CreateChat {
                temporary: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let first = EventBus::new(storage.clone(), 64).await.unwrap();
        let old = first.publish(scope("a"), EventMsg::ShutdownComplete).await;
        let bus = EventBus::new(storage.clone(), 64).await.unwrap();
        let mut live = bus.subscribe(EventFilter::default());
        let persisted_delta = bus
            .publish(
                scope("b"),
                EventMsg::AgentReasoningDelta {
                    delta: "public 实时片段".to_owned(),
                },
            )
            .await;
        assert_eq!(live.recv().await.unwrap(), persisted_delta);
        assert_eq!(storage.works().latest_event_seq().await.unwrap(), old.seq);
        let (replayed, _) = bus
            .open_stream_with_epoch(Some(old.seq), Some(bus.epoch()), EventFilter::default())
            .await
            .unwrap();
        assert!(replayed.resync_required.is_none());
        assert_eq!(replayed.events, [persisted_delta.clone()]);

        let temp_scope = EventScope {
            chat_id: Some(temp_chat.id.clone()),
            ..Default::default()
        };
        let private = bus
            .publish(
                temp_scope,
                EventMsg::AgentReasoningDelta {
                    delta: "private 临时片段".to_owned(),
                },
            )
            .await;
        assert_eq!(live.recv().await.unwrap(), private);
        {
            let guard = bus.state.lock().unwrap();
            assert!(matches!(&guard.ring.back().unwrap().event,
                EventMsg::AgentReasoningDelta { delta } if delta.is_empty()));
        }
        let public = bus.publish_ephemeral(
            scope("a"),
            EventMsg::AgentMessageDelta {
                delta: "public".to_owned(),
            },
        );
        assert_eq!(storage.works().latest_event_seq().await.unwrap(), old.seq);
        for cursor in [0, old.seq] {
            let epoch = (cursor > 0).then_some(bus.epoch());
            let (replay, _) = bus
                .open_shared_stream_with_epoch(Some(cursor), epoch, EventFilter::default())
                .await
                .unwrap();
            let frames: Vec<_> = replay.into_events().collect();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].seq, public.seq);
            assert!(matches!(&frames[0].event, EventMsg::ResyncRequired { .. }));
            let (unaffected, _) = bus
                .open_stream_with_epoch(
                    Some(cursor),
                    epoch,
                    EventFilter {
                        project_id: Some("a".to_owned()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(unaffected.resync_required.is_none());
            assert_eq!(unaffected.events.last(), Some(&public));
            assert_eq!(unaffected.events.len(), if cursor == 0 { 2 } else { 1 });
        }
        let (resumed, _) = bus
            .open_stream_with_epoch(Some(private.seq), Some(bus.epoch()), EventFilter::default())
            .await
            .unwrap();
        assert!(resumed.resync_required.is_none());
        assert_eq!(resumed.events, [public]);
    }

    #[tokio::test]
    async fn replay_reports_resync_when_cursor_fell_behind_evicted_ring() {
        let dir = tempdir().expect("temporary storage directory");
        let storage = Storage::open_in_dir(dir.path()).expect("open storage");
        let bus = EventBus::new(storage, 64).await.expect("create event bus");
        for index in 0..65 {
            bus.publish_ephemeral(
                EventScope::default(),
                EventMsg::AgentMessageDelta {
                    delta: index.to_string(),
                },
            );
        }

        let replay = bus
            .replay_since(
                0,
                EventFilter {
                    limit: Some(64),
                    ..EventFilter::default()
                },
            )
            .await
            .expect("replay ring events");
        assert!(replay.events.is_empty());
        assert_eq!(replay.earliest_available_seq, 2);
        assert!(matches!(
            replay.resync_required.map(|env| env.event),
            Some(EventMsg::ResyncRequired { .. })
        ));
    }

    #[tokio::test]
    async fn epoch_distinguishes_recovered_boot_head_from_old_cursor_even_after_new_events() {
        let dir = tempdir().unwrap();
        let storage = Storage::open_in_dir(dir.path()).unwrap();
        let previous = EventBus::new(storage.clone(), 64).await.unwrap();
        let durable = previous
            .publish(
                EventScope::default(),
                EventMsg::Warning {
                    message: "persisted".into(),
                },
            )
            .await;
        let delta = previous.publish_ephemeral(
            EventScope::default(),
            EventMsg::AgentMessageDelta {
                delta: "ring only".into(),
            },
        );
        let bus = EventBus::new(storage, 64).await.unwrap();
        assert_ne!(bus.epoch(), previous.epoch());
        let head = durable.seq;
        assert_eq!(bus.latest_seq(), head);

        for old_epoch in [None, Some(previous.epoch())] {
            let (stale, _) = bus
                .open_stream_with_epoch(Some(head), old_epoch, EventFilter::default())
                .await
                .unwrap();
            assert!(
                matches!(stale.resync_required.unwrap().event, EventMsg::ResyncRequired { latest_seq, .. } if latest_seq == head)
            );
        }
        let (resumed, mut sub) = bus
            .open_stream_with_epoch(Some(head), Some(bus.epoch()), EventFilter::default())
            .await
            .unwrap();
        assert!(resumed.events.is_empty() && resumed.resync_required.is_none());
        let current = bus.publish_ephemeral(
            EventScope::default(),
            EventMsg::AgentMessageDelta {
                delta: "same number, new epoch".into(),
            },
        );
        assert_eq!(delta.seq, current.seq);
        assert_eq!(sub.recv().await, Some(current.clone()));
        // Even a reused number higher than the SQLite head is ambiguous.
        let legacy = bus
            .replay_since(delta.seq, EventFilter::default())
            .await
            .unwrap();
        assert!(legacy.events.is_empty() && legacy.resync_required.is_some());
        for cursor in [0, head, delta.seq] {
            let (stale, _) = bus
                .open_stream_with_epoch(
                    Some(cursor),
                    Some(previous.epoch()),
                    EventFilter::default(),
                )
                .await
                .unwrap();
            assert!(stale.events.is_empty() && stale.resync_required.is_some());
        }
        // Events published while the client fetched snapshots are replayed.
        let (replay, _) = bus
            .open_stream_with_epoch(Some(head), Some(bus.epoch()), EventFilter::default())
            .await
            .unwrap();
        assert_eq!(replay.events, vec![current]);
        assert!(replay.resync_required.is_none());
        // One client's successful recovery cannot bless the same legacy cursor.
        assert!(
            bus.replay_since(head, EventFilter::default())
                .await
                .unwrap()
                .resync_required
                .is_some()
        );
        for invalid in [head - 1, bus.latest_seq() + 1] {
            let (replay, _) = bus
                .open_stream_with_epoch(Some(invalid), Some(bus.epoch()), EventFilter::default())
                .await
                .unwrap();
            assert!(replay.resync_required.is_some());
        }
    }

    #[tokio::test]
    async fn same_epoch_cannot_skip_eviction_or_replay_limit() {
        let dir = tempdir().unwrap();
        let storage = Storage::open_in_dir(dir.path()).unwrap();
        let bus = EventBus::new(storage, 64).await.unwrap();
        for _ in 0..65 {
            bus.publish_ephemeral(
                EventScope::default(),
                EventMsg::AgentMessageDelta { delta: "x".into() },
            );
        }
        let (earliest, _) = bus.seq_bounds();
        let (ok, _) = bus
            .open_stream_with_epoch(
                Some(earliest - 1),
                Some(bus.epoch()),
                EventFilter::default(),
            )
            .await
            .unwrap();
        assert!(ok.resync_required.is_none());
        assert_eq!(ok.events.len(), 64);
        for (cursor, limit) in [(earliest - 2, None), (earliest - 1, Some(63))] {
            let (bad, _) = bus
                .open_stream_with_epoch(
                    Some(cursor),
                    Some(bus.epoch()),
                    EventFilter {
                        limit,
                        ..EventFilter::default()
                    },
                )
                .await
                .unwrap();
            assert!(bad.events.is_empty() && bad.resync_required.is_some());
        }
    }

    #[tokio::test]
    async fn replay_combines_sqlite_history_with_post_startup_ring_events() {
        let dir = tempdir().expect("temporary storage directory");
        let storage = Storage::open_in_dir(dir.path()).expect("open storage");
        let previous_bus = EventBus::new(storage.clone(), 64)
            .await
            .expect("create previous event bus");
        let durable = previous_bus
            .publish(
                scope("project-a"),
                EventMsg::Warning {
                    message: "persisted".to_owned(),
                },
            )
            .await;

        let bus = EventBus::new(storage, 64)
            .await
            .expect("create restarted bus");
        let live = bus.publish_ephemeral(
            scope("project-a"),
            EventMsg::AgentMessageDelta {
                delta: "after startup".to_owned(),
            },
        );
        let replay = bus
            .replay_since(
                0,
                EventFilter {
                    limit: Some(64),
                    ..EventFilter::default()
                },
            )
            .await
            .expect("replay durable history and ring tail");

        assert_eq!(
            replay.events.iter().map(|env| env.seq).collect::<Vec<_>>(),
            vec![durable.seq, live.seq]
        );
        assert!(replay.resync_required.is_none());
        let (shared, _) = bus
            .open_shared_stream_with_epoch(Some(0), None, EventFilter::default())
            .await
            .unwrap();
        let actual: Vec<_> = shared.into_events().map(Arc::unwrap_or_clone).collect();
        assert_eq!(actual, replay.events);
        let (limited, _) = bus
            .open_shared_stream_with_epoch(
                Some(0),
                None,
                EventFilter {
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut frames = limited.into_events();
        assert!(matches!(
            frames.next().unwrap().event,
            EventMsg::ResyncRequired { .. }
        ));
        assert!(frames.next().is_none());
    }
}
