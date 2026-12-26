use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use openo1_protocol::PendingApprovalView;
use openo1_protocol::ReviewDecision;
use openo1_tools::ApprovalRequest;
use openo1_tools::ApprovalRequester;
use openo1_tools::PendingApproval;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use uuid::Uuid;

const RECENTLY_RESOLVED_CAPACITY: usize = 512;

/// Optional scope metadata attached to approvals registered under a `scope_id`
/// so Desktop, CLI, and Mobile clients can rehydrate full routing context (PRD §6.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalContext {
    pub work_id: Option<String>,
    pub chat_id: Option<String>,
    pub capability: Option<String>,
}

/// Atomic outcome of resolving a pending approval across concurrent multi-client surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalResolveResult {
    Resolved {
        view: Box<PendingApprovalView>,
        decision: ReviewDecision,
    },
    AlreadyResolved {
        previous_decision: ReviewDecision,
    },
    NotFound,
}

impl ApprovalResolveResult {
    pub const fn is_resolved(&self) -> bool {
        matches!(self, Self::Resolved { .. })
    }
}

struct PendingEntry {
    view: PendingApprovalView,
    tx: oneshot::Sender<ReviewDecision>,
    // Shared with this turn's event bridge. Only implicit cancellations
    // need this path. Explicit answers are closed by the answering task.
    abandoned: Option<mpsc::UnboundedSender<PendingApprovalView>>,
}

impl PendingEntry {
    fn abort(self) {
        let _ = self.tx.send(ReviewDecision::Abort);
        if let Some(observer) = self.abandoned {
            let _ = observer.send(self.view);
        }
    }
}

#[derive(Default)]
struct BrokerState {
    pending: HashMap<String, PendingEntry>,
    scope_contexts: HashMap<String, ApprovalContext>,
    recently_resolved_order: VecDeque<String>,
    recently_resolved: HashMap<String, ReviewDecision>,
}

impl BrokerState {
    fn record_resolved(&mut self, approval_id: String, decision: ReviewDecision) {
        if !self.recently_resolved.contains_key(&approval_id) {
            if self.recently_resolved_order.len() >= RECENTLY_RESOLVED_CAPACITY
                && let Some(evicted) = self.recently_resolved_order.pop_front()
            {
                self.recently_resolved.remove(&evicted);
            }
            self.recently_resolved_order.push_back(approval_id.clone());
        }
        self.recently_resolved.insert(approval_id, decision);
    }
}

type SharedBrokerState = Arc<Mutex<BrokerState>>;

struct PendingApprovalGuard {
    approval_id: String,
    state: SharedBrokerState,
}

impl Drop for PendingApprovalGuard {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let abandoned = guard.pending.remove(&self.approval_id);
        // Once a bridge observed this waiter, its audit row may already be
        // visible. Record the cancellation before cleanup can inspect it.
        if abandoned
            .as_ref()
            .is_some_and(|entry| entry.abandoned.is_some())
        {
            guard.record_resolved(self.approval_id.clone(), ReviewDecision::Abort);
        }
        drop(guard);
        if let Some(entry) = abandoned {
            entry.abort();
        }
    }
}

pub struct ApprovalBroker {
    seq_counter: AtomicU64,
    state: SharedBrokerState,
}

impl Default for ApprovalBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalBroker {
    pub fn new() -> Self {
        Self {
            seq_counter: AtomicU64::new(1),
            state: Arc::new(Mutex::new(BrokerState::default())),
        }
    }

    /// Associates a `scope_id` with routing context (`work_id`, `chat_id`, default `capability`)
    /// so subsequent `ApprovalRequester::register(scope_id, req)` calls populate full views.
    pub fn set_scope_context(&self, scope_id: impl Into<String>, context: ApprovalContext) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.scope_contexts.insert(scope_id.into(), context);
    }

    pub fn clear_scope_context(&self, scope_id: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.scope_contexts.remove(scope_id);
    }

    /// Child dispatches have private scopes, but their approvals belong to
    /// the caller's Work and parent Chat. Never inherit a different Work's
    /// context or a tool-specific capability from the parent.
    pub fn work_scope_context(&self, work_id: &str) -> ApprovalContext {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ApprovalContext {
            work_id: Some(work_id.to_owned()),
            chat_id: guard
                .scope_contexts
                .get(work_id)
                .filter(|ctx| ctx.work_id.as_deref() == Some(work_id))
                .and_then(|ctx| ctx.chat_id.clone()),
            capability: None,
        }
    }

    pub fn register_scoped(&self, scope_id: &str, req: ApprovalRequest) -> PendingApproval {
        let ctx = {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.scope_contexts.get(scope_id).cloned()
        };
        self.register_with_context(scope_id, req, ctx.unwrap_or_default())
    }

    pub fn register_with_context(
        &self,
        scope_id: &str,
        req: ApprovalRequest,
        context: ApprovalContext,
    ) -> PendingApproval {
        let approval_id = format!("appr_{}", Uuid::new_v4().simple());
        let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
        let created_at_ms = now_epoch_ms();
        let capability = context
            .capability
            .or_else(|| infer_capability_from_tool(&req.tool_name).map(str::to_owned));

        let view = PendingApprovalView {
            seq,
            approval_id: approval_id.clone(),
            scope_id: scope_id.to_string(),
            call_id: req.call_id,
            work_id: context.work_id,
            chat_id: context.chat_id,
            capability,
            tool_name: req.tool_name,
            reason: req.reason,
            summary: req.summary,
            created_at_ms,
        };

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.pending.insert(
                approval_id.clone(),
                PendingEntry {
                    view,
                    tx,
                    abandoned: None,
                },
            );
        }
        let guard = PendingApprovalGuard {
            approval_id: approval_id.clone(),
            state: Arc::clone(&self.state),
        };
        PendingApproval::new(approval_id, rx, guard)
    }

    /// Returns all currently pending approvals sorted deterministically by `seq ASC` (FIFO)
    /// for multi-client UI rehydration (`GET /v1/approvals?status=pending`).
    pub fn list_pending(&self) -> Vec<PendingApprovalView> {
        self.list_pending_filtered(None, None)
    }

    /// One live snapshot for a page of already authorized Works. Borrow
    /// only caller-provided IDs and never expose approval payloads to Chat.
    pub fn pending_work_counts<'a>(
        &self,
        chat_id: &str,
        work_ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<&'a str, usize> {
        let mut counts: HashMap<_, _> = work_ids.into_iter().map(|id| (id, 0)).collect();
        if counts.is_empty() {
            return counts;
        }
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in guard.pending.values() {
            if entry.view.chat_id.as_deref() == Some(chat_id)
                && let Some(work) = entry.view.work_id.as_deref()
                && let Some(count) = counts.get_mut(work)
                && !entry.tx.is_closed()
            {
                *count += 1;
            }
        }
        counts
    }

    pub fn list_pending_filtered(
        &self,
        work_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> Vec<PendingApprovalView> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut views: Vec<PendingApprovalView> = guard
            .pending
            .values()
            .filter(|e| {
                work_id.is_none_or(|w| e.view.work_id.as_deref() == Some(w))
                    && chat_id.is_none_or(|c| e.view.chat_id.as_deref() == Some(c))
            })
            .map(|e| e.view.clone())
            .collect();
        drop(guard);
        views.sort_unstable_by_key(|v| v.seq);
        views
    }

    pub fn get_pending(&self, approval_id: &str) -> Option<PendingApprovalView> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.get(approval_id).map(|e| e.view.clone())
    }

    /// Retain the actual delivered decision for audit recovery. A cache miss
    /// conveys no authorization and must never be interpreted as a grant.
    pub fn recent_decision(&self, approval_id: &str) -> Option<ReviewDecision> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recently_resolved
            .get(approval_id)
            .copied()
    }

    /// Attach a cancellation observer once, under the same lock as the
    /// identity check. A delayed or misrouted event cannot recreate a waiter.
    pub fn observe_pending(
        &self,
        approval_id: &str,
        scope_id: &str,
        call_id: &str,
        work_id: Option<&str>,
        chat_id: Option<&str>,
        abandoned: &mpsc::UnboundedSender<PendingApprovalView>,
    ) -> Option<PendingApprovalView> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.pending.get_mut(approval_id)?;
        if entry.abandoned.is_some()
            || entry.view.scope_id != scope_id
            || entry.view.call_id != call_id
            || entry.view.work_id.as_deref() != work_id
            || entry.view.chat_id.as_deref() != chat_id
        {
            return None;
        }
        entry.abandoned = Some(abandoned.clone());
        Some(entry.view.clone())
    }

    /// Atomically resolves a pending approval across concurrent clients.
    /// Exactly one caller receives [`ApprovalResolveResult::Resolved`]; any racing caller
    /// receives [`ApprovalResolveResult::AlreadyResolved`].
    pub fn resolve_atomic(
        &self,
        approval_id: &str,
        decision: ReviewDecision,
    ) -> ApprovalResolveResult {
        // The oneshot send is synchronous. Publish its actual outcome before
        // another resolver can inspect the recent-decision cache. No DB work
        // or observer notifications may run while holding this mutex.
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.pending.remove(approval_id) else {
            return match guard.recently_resolved.get(approval_id) {
                Some(&previous_decision) => {
                    ApprovalResolveResult::AlreadyResolved { previous_decision }
                }
                None => ApprovalResolveResult::NotFound,
            };
        };
        let sent = entry.tx.send(decision).is_ok();
        guard.record_resolved(
            approval_id.to_owned(),
            if sent {
                decision
            } else {
                ReviewDecision::Abort
            },
        );
        drop(guard);
        if sent {
            ApprovalResolveResult::Resolved {
                view: Box::new(entry.view),
                decision,
            }
        } else {
            if let Some(observer) = entry.abandoned {
                let _ = observer.send(entry.view);
            }
            ApprovalResolveResult::NotFound
        }
    }

    pub fn resolve(&self, approval_id: &str, decision: ReviewDecision) -> bool {
        self.resolve_atomic(approval_id, decision).is_resolved()
    }

    /// Resolves strictly by `approval_id` when non-empty; falls back to matching a
    /// unique `call_id` only if `approval_id` was omitted by a legacy caller.
    pub fn resolve_by_approval_or_call(
        &self,
        approval_id: &str,
        call_id: &str,
        decision: ReviewDecision,
    ) -> bool {
        if !approval_id.is_empty() {
            return self.resolve(approval_id, decision);
        }
        let matched_key = {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut matches = guard
                .pending
                .iter()
                .filter(|(_, entry)| entry.view.call_id == call_id)
                .map(|(k, _)| k.clone());
            let first = matches.next();
            let second = matches.next();
            if second.is_some() { None } else { first }
        };
        if let Some(key) = matched_key {
            self.resolve(&key, decision)
        } else {
            false
        }
    }

    pub fn abort_scope(&self, scope_id: &str) -> usize {
        self.drain_matching(|entry| entry.view.scope_id == scope_id)
    }

    /// Work cancellation includes private worker scopes, in one pass. Scope
    /// names from old SQLite rows must never select a new live waiter.
    pub fn abort_scope_and_children(&self, scope_id: &str) -> usize {
        self.drain_matching(|entry| {
            let view = &entry.view;
            view.work_id.as_deref().unwrap_or(&view.scope_id) == scope_id
        })
    }

    /// A closing bridge owns only the requests it actually observed. This
    /// also fences a late close from a later turn reusing the same Chat ID.
    pub fn abort_observed_by(
        &self,
        observer: &mpsc::UnboundedSender<PendingApprovalView>,
    ) -> usize {
        self.drain_matching(|entry| {
            entry
                .abandoned
                .as_ref()
                .is_some_and(|tx| tx.same_channel(observer))
        })
    }

    fn drain_matching(&self, matches: impl Fn(&PendingEntry) -> bool) -> usize {
        let drained: Vec<PendingEntry> = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys: Vec<String> = guard
                .pending
                .iter()
                .filter(|(_, e)| matches(e))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| {
                    let entry = guard.pending.remove(&k)?;
                    guard.record_resolved(k, ReviewDecision::Abort);
                    Some(entry)
                })
                .collect()
        };
        let count = drained.len();
        for entry in drained {
            entry.abort();
        }
        count
    }

    pub fn abort_all(&self) -> usize {
        let drained: Vec<PendingEntry> = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entries: Vec<(String, PendingEntry)> = guard.pending.drain().collect();
            for (k, _) in &entries {
                guard.record_resolved(k.clone(), ReviewDecision::Abort);
            }
            entries.into_iter().map(|(_, e)| e).collect()
        };
        let count = drained.len();
        for entry in drained {
            entry.abort();
        }
        count
    }

    pub fn pending_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .len()
    }
}

impl ApprovalRequester for ApprovalBroker {
    fn register(&self, scope_id: &str, req: ApprovalRequest) -> PendingApproval {
        self.register_scoped(scope_id, req)
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn infer_capability_from_tool(tool_name: &str) -> Option<&'static str> {
    if tool_name.starts_with("desktop_") {
        Some("computer_use")
    } else if tool_name.starts_with("browser_") {
        Some("browser")
    } else if tool_name.starts_with("web_") {
        Some("web")
    } else if matches!(tool_name, "shell_command" | "exec_command") {
        Some("shell")
    } else if matches!(
        tool_name,
        "apply_patch" | "read_file" | "list_dir" | "grep_files"
    ) {
        Some("workspace")
    } else {
        None
    }
}

pub struct ChannelEventEmitter {
    submission_id: String,
    tx: tokio::sync::mpsc::UnboundedSender<openo1_protocol::Event>,
}

impl ChannelEventEmitter {
    pub fn new(
        submission_id: impl Into<String>,
        tx: tokio::sync::mpsc::UnboundedSender<openo1_protocol::Event>,
    ) -> Arc<Self> {
        Arc::new(Self {
            submission_id: submission_id.into(),
            tx,
        })
    }
}

#[async_trait]
impl openo1_tools::EventEmitter for ChannelEventEmitter {
    async fn emit(&self, msg: openo1_protocol::EventMsg) {
        let _ = self.tx.send(openo1_protocol::Event {
            id: self.submission_id.clone(),
            msg,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn approval_broker_has_no_race_cleans_up_on_drop_and_scopes_aborts() {
        let broker = ApprovalBroker::new();
        broker.set_scope_context(
            "worker-1",
            ApprovalContext {
                work_id: Some("work_1".into()),
                chat_id: Some("chat_1".into()),
                capability: None,
            },
        );
        let req1 = ApprovalRequest {
            call_id: "shared_call".to_string(),
            tool_name: "shell_command".to_string(),
            reason: "test".to_string(),
            summary: "cmd1".to_string(),
        };
        let req2 = ApprovalRequest {
            call_id: "shared_call".to_string(),
            tool_name: "desktop_click".to_string(),
            reason: "test".to_string(),
            summary: "cmd2".to_string(),
        };

        // Registered synchronously before any await
        let p1 = broker.register("worker-1", req1);
        let p2 = broker.register("worker-2", req2);
        assert_eq!(broker.pending_count(), 2);
        assert_ne!(p1.approval_id, p2.approval_id);

        // Rehydratable PendingApprovalView preserves FIFO order, context, and inferred capability
        let pending = broker.list_pending();
        assert_eq!(pending.len(), 2);
        assert!(pending[0].seq < pending[1].seq);
        assert_eq!(pending[0].work_id.as_deref(), Some("work_1"));
        assert_eq!(pending[0].chat_id.as_deref(), Some("chat_1"));
        assert_eq!(pending[0].capability.as_deref(), Some("shell"));
        assert_eq!(pending[1].capability.as_deref(), Some("computer_use"));

        // Atomic multi-client resolve: first wins, second receives AlreadyResolved
        let first = broker.resolve_atomic(&p1.approval_id, ReviewDecision::Approved);
        assert!(matches!(
            first,
            ApprovalResolveResult::Resolved {
                decision: ReviewDecision::Approved,
                ..
            }
        ));
        let second = broker.resolve_atomic(&p1.approval_id, ReviewDecision::Denied);
        assert_eq!(
            second,
            ApprovalResolveResult::AlreadyResolved {
                previous_decision: ReviewDecision::Approved
            }
        );
        assert_eq!(p1.receiver.await.unwrap(), ReviewDecision::Approved);
        assert_eq!(broker.pending_count(), 1);

        // Dropping an unresolved PendingApproval immediately cleans up via RAII guard
        let p3 = broker.register(
            "worker-3",
            ApprovalRequest {
                call_id: "c3".to_string(),
                tool_name: "apply_patch".to_string(),
                reason: "test".to_string(),
                summary: "p3".to_string(),
            },
        );
        assert_eq!(broker.pending_count(), 2);
        drop(p3);
        assert_eq!(broker.pending_count(), 1);

        // abort_scope only aborts the target scope
        assert_eq!(broker.abort_scope("worker-other"), 0);
        assert_eq!(broker.pending_count(), 1);
        assert_eq!(broker.abort_scope("worker-2"), 1);
        assert_eq!(p2.receiver.await.unwrap(), ReviewDecision::Abort);
        assert_eq!(broker.pending_count(), 0);
    }
}
