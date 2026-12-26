//! Global approval queue. Only a broker snapshot owns FIFO order, capability
//! and routing. An SSE request is an invalidation, never an actionable row.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::api::ApiError;
#[cfg(test)]
use crate::api::Client;
use crate::api::dto::{
    ApprovalResolution, ApprovalsListResponse, EventMsg, EventScope, PendingApprovalView,
    ReviewDecision,
};
use crate::app::state::{DaemonIdentity, PendingWrite};
use crate::app::{AppState, ConnPhase, ToastKind, UiHint, apply};

/// A stream disconnect retires the receipt, not the blocking HTTP request.
/// Keep the lock until that request returns, even across a fresh pending GET.
#[derive(Debug)]
pub struct ApprovalWrite {
    request: PendingWrite,
    daemon: DaemonIdentity,
    retired: bool,
}

// Bound retained strings as well as the number of scopes per GET. Exceeding
// either budget invalidates this read instead of evicting a possible match.
const MAX_TERMINAL_SCOPES: usize = 128;
const MAX_SCOPE_BYTES: usize = 512;

/// Set only after an unsuccessful pending-list GET. No timer runs while
/// the broker snapshot is healthy, even if a decision is still outstanding.
#[derive(Debug, Clone, Copy)]
pub(super) struct ApprovalRetry {
    at: Instant,
    delay: Duration,
}

#[derive(Debug, Default)]
pub(super) struct ApprovalRead {
    request: u64,
    generation: u64,
    works: HashSet<String>,
    chats: HashSet<String>,
}

impl ApprovalRead {
    fn remember(&mut self, scope: &EventScope) -> bool {
        let count = self.works.len() + self.chats.len();
        let (seen, id) = if let Some(work) = scope.work_id.as_deref() {
            (&mut self.works, work)
        } else if let Some(chat) = scope.chat_id.as_deref() {
            (&mut self.chats, chat)
        } else {
            // Without a Work or Chat there is no related approval scope.
            return true;
        };
        if id.len() > MAX_SCOPE_BYTES {
            return false;
        }
        if seen.contains(id) {
            return true;
        }
        count < MAX_TERMINAL_SCOPES && seen.insert(id.to_owned())
    }

    fn contains(&self, row: &PendingApprovalView) -> bool {
        match &row.work_id {
            Some(work) => self.works.contains(work),
            None => row
                .chat_id
                .as_ref()
                .is_some_and(|id| self.chats.contains(id)),
        }
    }
}

impl AppState {
    pub(super) fn approval_read_failed(&mut self, error: &ApiError) {
        self.approval_list_failed = true;
        // A GET can fail before the worker starts or while decoding a partial
        // response. A permanent HTTP refusal or an oversized list needs action.
        if error.is_retryable()
            || error.status() == Some(408)
            || matches!(error, ApiError::Decode(_) | ApiError::Invalid(_))
        {
            let delay = self.approval_retry.map_or(Duration::from_secs(1), |retry| {
                (retry.delay * 2).min(Duration::from_secs(60))
            });
            self.approval_retry = Some(ApprovalRetry {
                at: Instant::now() + delay,
                delay,
            });
        } else {
            self.approval_retry = None;
        }
    }

    /// A fresh invalidation can preempt backoff. Manual refresh uses
    /// begin_approval_read directly and shares the same single-flight guard.
    pub(crate) fn approval_read_delay(&self, now: Instant) -> Option<Duration> {
        if self.approval_list_in_flight
            || self.conn.phase != ConnPhase::Ready
            || self.conn.resync_pending.is_some()
        {
            return None;
        }
        if self.approvals_stale {
            return Some(Duration::ZERO);
        }
        self.approval_retry
            .map(|retry| retry.at.saturating_duration_since(now))
    }

    pub(crate) fn begin_approval_read(&mut self) -> Option<u64> {
        if self.approval_list_in_flight
            || self.conn.resync_pending.is_some()
            || self.conn.phase != ConnPhase::Ready
        {
            return None;
        }
        let request = self.next_operation();
        self.approval_read = ApprovalRead {
            request,
            generation: self.approvals_generation,
            ..Default::default()
        };
        self.approvals_stale = false;
        self.approval_list_in_flight = true;
        Some(request)
    }

    pub(crate) fn finish_approval_read(
        &mut self,
        request: u64,
        result: Result<ApprovalsListResponse, ApiError>,
    ) -> UiHint {
        // A retired GET must not release the lock of a later read, even
        // when the two reads saw the same queue generation.
        if !self.approval_list_in_flight || self.approval_read.request != request {
            return UiHint::None;
        }
        self.approval_list_in_flight = false;
        let read = std::mem::take(&mut self.approval_read);
        if read.generation != self.approvals_generation {
            self.approvals_stale = true;
            return UiHint::None;
        }
        if (!read.works.is_empty() || !read.chats.is_empty())
            && result
                .as_ref()
                .is_ok_and(|list| list.approvals.iter().any(|row| read.contains(row)))
        {
            self.refresh_approvals();
            return UiHint::None;
        }
        apply::approvals(self, result)
    }

    pub fn refresh_approvals(&mut self) {
        self.approval_changed();
        self.approvals_stale = true;
    }

    pub fn close_approval(&mut self, id: &str) {
        self.approval_changed();
        self.approvals.retain(|row| row.approval_id != id);
    }

    pub fn install_approvals(&mut self, list: ApprovalsListResponse) {
        self.approvals_generation = self.approvals_generation.wrapping_add(1);
        self.approval_list_in_flight = false;
        self.approval_read = ApprovalRead::default();
        self.approvals_stale = false;
        self.approval_list_failed = false;
        self.approval_retry = None;
        self.approvals = list.approvals;
    }

    pub fn approval_busy(&self, id: &str) -> bool {
        self.approval_writes
            .get(id)
            .is_some_and(|write| write.daemon.same_daemon(self))
    }

    pub fn retire_approval_requests(&mut self) {
        self.refresh_approvals();
        self.approval_list_in_flight = false;
        self.approval_read = ApprovalRead::default();
        self.approval_list_failed = false;
        self.approval_retry = None;
        // A resolution event can beat the POST receipt. Warn once for a
        // visible pending card, even if the stream repeatedly disconnects.
        let uncertain = self.approvals.iter().any(|row| {
            self.approval_writes
                .get(&row.approval_id)
                .is_some_and(|write| !write.retired && write.daemon.same_daemon(self))
        });
        for write in self.approval_writes.values_mut() {
            write.retired = true;
        }
        if uncertain {
            self.toast(ToastKind::Warning, "审批结果尚未确认，连接恢复后请重新核对");
        }
    }

    pub fn approval_queue_ready(&self) -> bool {
        self.conn.phase == ConnPhase::Ready
            && self.conn.resync_pending.is_none()
            && !self.approval_list_in_flight
            && !self.approvals_stale
            && !self.approval_list_failed
    }

    // Older daemons may drop a waiter on scope disposal without an individual
    // resolution. Only re-read related scopes, including inactive chats. A
    // child turn ending cannot close a sibling's approval by itself.
    pub fn observe_approval_boundary(&mut self, scope: &EventScope, event: &EventMsg) {
        let terminal = match event {
            EventMsg::TurnComplete { .. } | EventMsg::TurnAborted { .. } => true,
            EventMsg::WorkerLifecycle { status, .. } => {
                matches!(status.as_str(), "completed" | "failed" | "cancelled")
            }
            EventMsg::WorkStateChanged { work_id, status } => {
                scope.work_id.as_ref() == Some(work_id)
                    && matches!(
                        status.as_str(),
                        "completed" | "failed" | "cancelled" | "interrupted_resumable" | "paused"
                    )
            }
            EventMsg::OrchestrationPhaseChanged { run_id, reason, .. } => {
                reason == "work_state_changed" && scope.work_id.as_ref() == Some(run_id)
            }
            _ => false,
        };
        if !terminal {
            return;
        }
        // A row may still be in transit. Remember only this GET's terminal
        // scopes so an unrelated busy Work cannot starve the entire queue.
        let visible = self
            .approvals
            .iter()
            .any(|row| match scope.work_id.as_ref() {
                Some(id) => row.work_id.as_ref() == Some(id),
                None => {
                    row.work_id.is_none() && scope.chat_id.is_some() && scope.chat_id == row.chat_id
                }
            });
        if visible
            || (self.approval_list_in_flight
                && !self.approvals_stale
                && !self.approval_read.remember(scope))
        {
            self.refresh_approvals();
        }
    }
}

/// Retain the identity from the card even if SSE removes it before HTTP
/// completes. Worker-local call IDs and private scope IDs are not Work IDs.
pub struct Decision {
    operation: u64,
    id: String,
    decision: ReviewDecision,
    scope_id: String,
    call_id: String,
    work_id: Option<String>,
    chat_id: Option<String>,
}

impl Decision {
    pub fn begin(app: &mut AppState, id: &str, decision: ReviewDecision) -> Option<Self> {
        if app.is_preview() || !app.approval_queue_ready() || app.approval_busy(id) {
            return None;
        }
        let row = app.approvals.iter().find(|row| row.approval_id == id)?;
        let sent = Self {
            id: id.to_owned(),
            decision,
            scope_id: row.scope_id.clone(),
            call_id: row.call_id.clone(),
            work_id: row.work_id.clone(),
            chat_id: row.chat_id.clone(),
            operation: app.next_operation(),
        };
        app.approval_writes.insert(
            id.to_owned(),
            ApprovalWrite {
                request: PendingWrite {
                    operation: sent.operation,
                    stream: app.conn.stream_generation,
                    resync: app.conn.resync_generation,
                },
                daemon: DaemonIdentity::capture(app),
                retired: false,
            },
        );
        Some(sent)
    }

    fn matches(&self, receipt: &ApprovalResolution) -> bool {
        receipt.approval_id == self.id
            && receipt.decision == self.decision
            && receipt
                .scope_id
                .as_ref()
                .is_none_or(|id| id == &self.scope_id)
            && receipt
                .call_id
                .as_ref()
                .is_none_or(|id| id == &self.call_id)
            && receipt
                .work_id
                .as_ref()
                .is_none_or(|id| Some(id) == self.work_id.as_ref())
            && receipt
                .chat_id
                .as_ref()
                .is_none_or(|id| Some(id) == self.chat_id.as_ref())
    }

    // A newer broker snapshot may have superseded this card. An absent row
    // is normal if the SSE resolution arrived before the POST receipt.
    fn still_matches_queue(&self, app: &AppState) -> bool {
        app.approvals
            .iter()
            .find(|row| row.approval_id == self.id)
            .is_none_or(|row| {
                row.scope_id == self.scope_id
                    && row.call_id == self.call_id
                    && row.work_id == self.work_id
                    && row.chat_id == self.chat_id
            })
    }

    fn matches_error(&self, status: u16, details: &serde_json::Value) -> bool {
        // Broker conflicts identify the approval directly. Storage errors
        // and 404s use the typed entity/id pair. Reject any contradictory
        // secondary identity, even when the primary one is correct.
        let id = self.id.as_str();
        let broker = status == 409 && details["approval_id"].as_str() == Some(id);
        let typed =
            details["entity"].as_str() == Some("approval") && details["id"].as_str() == Some(id);
        (broker || typed)
            && [
                ("approval_id", Some(id)),
                ("entity", Some("approval")),
                ("id", Some(id)),
                ("scope_id", Some(self.scope_id.as_str())),
                ("call_id", Some(self.call_id.as_str())),
                ("work_id", self.work_id.as_deref()),
                ("chat_id", self.chat_id.as_deref()),
            ]
            .into_iter()
            .all(|(key, expected)| {
                details
                    .get(key)
                    .is_none_or(|value| expected.is_some_and(|s| value.as_str() == Some(s)))
            })
    }

    pub fn finish(
        &self,
        app: &mut AppState,
        result: Result<ApprovalResolution, ApiError>,
    ) -> UiHint {
        let Some(write) = app
            .approval_writes
            .get(&self.id)
            .filter(|write| write.request.operation == self.operation)
        else {
            return UiHint::None;
        };
        let same_daemon = write.daemon.same_daemon(app);
        let retired = write.retired
            || !write.request.current(&app.conn)
            || app.conn.phase != ConnPhase::Ready
            || app.conn.resync_pending.is_some();
        app.approval_writes.remove(&self.id);
        if !same_daemon {
            return UiHint::None;
        }
        if retired {
            // The reconnect GET may have preceded delivery. Retire that
            // snapshot too, without applying the old decision or auth error.
            app.refresh_approvals();
            return UiHint::Instant;
        }
        if matches!(result, Err(ApiError::Invalid(_))) {
            // Local preparation or worker startup failed before any POST.
            return apply::approval_resolved(app, result);
        }
        let result = match result {
            Ok(receipt) if self.matches(&receipt) && self.still_matches_queue(app) => Ok(receipt),
            Ok(_) => Err(ApiError::Decode("审批回执与提交内容不一致".into())),
            Err(ApiError::Api {
                status,
                ref code,
                ref details,
                ..
            }) if (status == 404 && code == "not_found")
                || (status == 409 && code == "approval_already_resolved") =>
            {
                if self.matches_error(status, details) && self.still_matches_queue(app) {
                    // close_approval already invalidates the older GET.
                    app.close_approval(&self.id);
                    app.approvals_stale = true;
                    return apply::approval_resolved(app, result);
                }
                app.refresh_approvals();
                app.toast(
                    ToastKind::Warning,
                    "无法核实审批回执，正在重新核对待审批队列",
                );
                return UiHint::None;
            }
            Err(error) => Err(error),
        };
        // Even a GET already running may predate the write. Invalidate it and
        // require a fresh snapshot before another decision, never retry a POST.
        if result.is_err() {
            app.refresh_approvals();
        }
        apply::approval_resolved(app, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::DaemonEventEnvelope;
    use crate::app::events::apply_event;
    use serde_json::json;

    fn row(id: &str, work: &str, seq: u64) -> PendingApprovalView {
        PendingApprovalView {
            approval_id: id.into(),
            seq,
            scope_id: format!("boost-worker:{work}"),
            call_id: "same-call".into(),
            work_id: Some(work.into()),
            chat_id: Some(format!("chat-{work}")),
            capability: Some("workspace".into()),
            tool_name: "write_file".into(),
            summary: String::new(),
            reason: String::new(),
            created_at_ms: 1,
        }
    }

    fn ready() -> AppState {
        let mut app = AppState::default();
        app.conn.phase = ConnPhase::Ready;
        app.chat.select(Some("chat-a".into()), Some("main".into()));
        app.install_approvals(ApprovalsListResponse {
            approvals: vec![row("first", "a", 1), row("second", "b", 2)],
        });
        app
    }

    fn receipt() -> ApprovalResolution {
        ApprovalResolution {
            approval_id: "second".into(),
            decision: ReviewDecision::Denied,
            call_id: Some("same-call".into()),
            scope_id: Some("boost-worker:b".into()),
            work_id: Some("b".into()),
            chat_id: Some("chat-b".into()),
        }
    }

    #[test]
    fn late_request_cannot_reopen_a_resolved_worker_or_borrow_event_fifo_order() {
        let mut app = ready();
        let envelope = |seq, event| DaemonEventEnvelope {
            seq,
            ts_ms: 400,
            scope: EventScope {
                work_id: Some("b".into()),
                chat_id: Some("chat-b".into()),
                ..Default::default()
            },
            event,
        };
        let requested = || EventMsg::ApprovalRequested {
            approval_id: "second".into(),
            call_id: "same-call".into(),
            scope_id: "boost-worker:b".into(),
            reason: "test".into(),
            summary: "test".into(),
            tool_name: "write_file".into(),
        };
        apply_event(
            &mut app,
            envelope(
                1000,
                EventMsg::ApprovalResolved {
                    approval_id: "second".into(),
                    call_id: "same-call".into(),
                    scope_id: "boost-worker:b".into(),
                    decision: ReviewDecision::Denied,
                },
            ),
        );
        apply_event(&mut app, envelope(1001, requested()));
        assert!(app.approvals_stale);
        assert_eq!(app.approvals, [row("first", "a", 1)]);
        assert_eq!(app.conn.applied_seq, 1001);
        assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_none());
    }

    #[test]
    fn unrelated_work_and_same_call_ids_do_not_share_locks_or_resolutions() {
        let mut app = ready();
        let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
        assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_none());
        assert!(Decision::begin(&mut app, "first", ReviewDecision::Approved).is_some());
        app.close_approval("second");
        sent.finish(&mut app, Ok(receipt()));
        assert_eq!(app.resolved_approvals, [receipt()]);
        assert_eq!(app.approvals, [row("first", "a", 1)]);
        assert!(app.approval_busy("first") && !app.approval_busy("second"));
        app.close_approval("first");
        app.retire_approval_requests();
        assert!(app.toasts.is_empty());
    }

    #[test]
    fn mismatched_receipts_invalidate_an_older_get_without_touching_either_worker() {
        for field in ["id", "decision", "scope", "call", "work", "chat"] {
            let mut app = ready();
            let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
            app.begin_approval_read().unwrap();
            let prior = app.approvals_generation;
            let mut response = receipt();
            match field {
                "id" => response.approval_id = "first".into(),
                "decision" => response.decision = ReviewDecision::Approved,
                "scope" => response.scope_id = Some("b".into()),
                "call" => response.call_id = Some("other".into()),
                "work" => response.work_id = Some("a".into()),
                _ => response.chat_id = Some("chat-a".into()),
            }
            sent.finish(&mut app, Ok(response));
            assert!(app.approvals_stale && app.approvals_generation != prior);
            assert!(app.resolved_approvals.is_empty() && app.approvals.len() == 2);
            assert!(Decision::begin(&mut app, "second", ReviewDecision::Denied).is_none());
        }
    }

    #[test]
    fn conflict_and_expiry_require_consistent_error_identity() {
        for (status, details, closed) in [
            (409, json!({"approval_id":"second"}), true),
            (
                409,
                json!({"entity":"approval","id":"second","reason":"expired"}),
                true,
            ),
            (
                409,
                json!({"approval_id":"second","entity":"approval","id":"second"}),
                true,
            ),
            (409, json!(null), false),
            (409, json!({}), false),
            (409, json!({"previous_decision":"denied"}), false),
            (409, json!({"id":"second"}), false),
            (409, json!({"approval_id":null}), false),
            (409, json!({"approval_id":7}), false),
            (409, json!({"approval_id":"first"}), false),
            (409, json!({"approval_id":"second","id":"first"}), false),
            (409, json!({"approval_id":"second","id":null}), false),
            (409, json!({"approval_id":"second","entity":"work"}), false),
            (409, json!({"approval_id":"second","work_id":"a"}), false),
            (404, json!({"entity":"approval","id":"second"}), true),
            (404, json!({"entity":"work","id":"second"}), false),
            (
                404,
                json!({"entity":"approval","id":"second","approval_id":"first"}),
                false,
            ),
            (404, json!({"entity":"approval","id":"first"}), false),
            (404, json!({"id":"second"}), false),
            (404, json!({}), false),
        ] {
            let mut app = ready();
            let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
            let generation = app.approvals_generation;
            let code = if status == 409 {
                "approval_already_resolved"
            } else {
                "not_found"
            };
            sent.finish(
                &mut app,
                Err(ApiError::Api {
                    status,
                    code: code.into(),
                    message: String::new(),
                    details: details.clone(),
                }),
            );
            assert_eq!(
                app.approvals.len(),
                if closed { 1 } else { 2 },
                "{status} {details}"
            );
            assert_eq!(app.approvals[0], row("first", "a", 1));
            assert!(app.approvals_stale && app.approvals_generation != generation);
            assert!(app.resolved_approvals.is_empty() && app.approval_writes.is_empty());
            assert!(Decision::begin(&mut app, "first", ReviewDecision::Approved).is_none());
            let message = &app.toasts.first().unwrap().message;
            assert_eq!(message.contains("无法核实"), !closed);
            assert!(!message.contains("其他客户端"));
        }
    }

    #[test]
    fn a_late_decision_cannot_remove_a_new_owner_from_a_newer_snapshot() {
        for result in [
            Ok(receipt()),
            Err(ApiError::Api {
                status: 409,
                code: "approval_already_resolved".into(),
                message: String::new(),
                details: json!({"approval_id":"second"}),
            }),
        ] {
            let mut app = ready();
            let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
            app.install_approvals(ApprovalsListResponse {
                approvals: vec![row("second", "c", 2)],
            });
            sent.finish(&mut app, result);
            assert_eq!(app.approvals, [row("second", "c", 2)]);
            assert!(app.approvals_stale && app.approval_writes.is_empty());
            assert!(app.resolved_approvals.is_empty());
        }
    }

    #[test]
    fn a_recovered_queue_cannot_reopen_a_post_that_has_not_returned() {
        for result in [
            Ok(receipt()),
            Err(ApiError::Http {
                status: 401,
                body: String::new(),
            }),
            Err(ApiError::Transport("timeout".into())),
        ] {
            let mut app = ready();
            app.client = Some(Client::new("http://localhost".into(), "same".into()));
            let old = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
            app.retire_approval_requests();
            app.conn.stream_generation += 1;
            app.retire_approval_requests();
            assert_eq!(app.toasts.len(), 1);
            app.client = Some(Client::new("http://localhost".into(), "same".into()));
            let queue = || ApprovalsListResponse {
                approvals: vec![row("first", "a", 1), row("second", "b", 2)],
            };
            app.install_approvals(queue());
            assert!(app.approval_busy("second"));
            assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_none());
            let _other = Decision::begin(&mut app, "first", ReviewDecision::Approved).unwrap();
            let generation = app.approvals_generation;
            old.finish(&mut app, result);
            assert_eq!(app.conn.phase, ConnPhase::Ready);
            assert_eq!(app.toasts.len(), 1);
            assert!(app.approvals_stale && app.approvals_generation != generation);
            assert_eq!(app.approvals, queue().approvals);
            assert!(app.resolved_approvals.is_empty());
            assert!(app.approval_busy("first") && !app.approval_busy("second"));
            assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_none());

            app.install_approvals(queue());
            let _new = Decision::begin(&mut app, "second", ReviewDecision::Approved).unwrap();
            old.finish(&mut app, Ok(receipt()));
            assert!(app.approval_busy("second") && app.approval_queue_ready());
            assert_eq!(app.approvals, queue().approvals);
        }
    }

    #[test]
    fn an_old_daemon_cannot_settle_the_new_daemons_card_or_its_lock() {
        for (changed_client, newer_write) in [(true, false), (true, true), (false, true)] {
            let mut app = ready();
            app.client = Some(Client::new("http://localhost".into(), "old".into()));
            app.conn.stream_epoch = Some("first".into());
            let old = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
            app.retire_approval_requests();
            app.conn.resync_generation += 1;
            if changed_client {
                app.client = Some(Client::new("http://localhost".into(), "new".into()));
            } else {
                app.conn.stream_epoch = Some("other".into());
            }
            app.install_approvals(ApprovalsListResponse {
                approvals: vec![row("second", "c", 1)],
            });
            assert!(!app.approval_busy("second"));
            if newer_write {
                assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_some());
            }
            let generation = app.approvals_generation;
            old.finish(
                &mut app,
                Err(ApiError::Http {
                    status: 401,
                    body: String::new(),
                }),
            );
            assert_eq!(app.approvals_generation, generation);
            assert!(app.approval_queue_ready());
            assert_eq!(app.approval_busy("second"), newer_write);
            assert_eq!(app.approvals, [row("second", "c", 1)]);
            assert!(app.resolved_approvals.is_empty() && app.toasts.len() == 1);
        }
    }

    #[test]
    fn recovery_retirement_and_failed_snapshot_keep_old_cards_inert() {
        let mut app = ready();
        let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
        app.retire_approval_requests();
        sent.finish(&mut app, Ok(receipt()));
        assert!(app.resolved_approvals.is_empty() && app.approval_writes.is_empty());
        assert!(
            app.toasts
                .iter()
                .any(|toast| toast.message.contains("尚未确认"))
        );
        assert!(Decision::begin(&mut app, "second", ReviewDecision::Denied).is_none());
        app.approvals_stale = false;
        apply::approvals(&mut app, Err(ApiError::Transport("failed".into())));
        assert!(!app.approval_queue_ready() && app.approval_list_failed && !app.approvals_stale);
        app.install_approvals(ApprovalsListResponse {
            approvals: vec![row("first", "a", 1)],
        });
        assert!(app.approval_queue_ready());
        assert!(Decision::begin(&mut app, "second", ReviewDecision::Denied).is_none());
    }

    #[test]
    fn failed_approval_get_recovers_without_another_event_or_replaying_a_decision() {
        let mut app = ready();
        let sent = Decision::begin(&mut app, "second", ReviewDecision::Denied).unwrap();
        sent.finish(&mut app, Err(ApiError::Transport("lost receipt".into())));
        assert_eq!(app.approval_read_delay(Instant::now()), Some(Duration::ZERO));
        let notices = app.toasts.len();
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            let request = app.begin_approval_read().unwrap();
            assert_eq!(app.approval_read_delay(Instant::now()), None);
            assert!(app.begin_approval_read().is_none());
            app.finish_approval_read(request, Err(ApiError::Transport("timeout".into())));
            let retry = app.approval_retry.unwrap();
            assert_eq!(retry.delay, Duration::from_secs(seconds));
            let before = retry.at - Duration::from_millis(1);
            assert_eq!(app.approval_read_delay(before), Some(Duration::from_millis(1)));
            assert_eq!(app.approval_read_delay(retry.at), Some(Duration::ZERO));
            assert!(Decision::begin(&mut app, "second", ReviewDecision::Approved).is_none());
            assert!(app.approval_writes.is_empty() && app.resolved_approvals.is_empty());
            assert_eq!(app.toasts.len(), notices + 1);
        }
        let request = app.begin_approval_read().unwrap();
        app.finish_approval_read(
            request,
            Ok(ApprovalsListResponse {
                approvals: vec![row("first", "a", 1)],
            }),
        );
        assert!(app.approval_queue_ready());
        assert_eq!(app.approval_read_delay(Instant::now()), None);
        assert_eq!(app.approvals, [row("first", "a", 1)]);
        assert!(app.approval_writes.is_empty() && app.resolved_approvals.is_empty());
    }

    #[test]
    fn approval_backoff_yields_to_events_and_cannot_cross_daemon_or_auth_boundaries() {
        let mut app = ready();
        let read = app.begin_approval_read().unwrap();
        app.finish_approval_read(read, Err(ApiError::Decode("partial".into())));
        let retry = app.approval_retry.unwrap();
        app.conn.resync_pending = Some(2);
        assert_eq!(app.approval_read_delay(retry.at), None);
        app.conn.resync_pending = None;
        app.conn.phase = ConnPhase::Offline;
        assert_eq!(app.approval_read_delay(retry.at), None);
        app.conn.phase = ConnPhase::Ready;
        app.refresh_approvals();
        assert_eq!(app.approval_read_delay(retry.at - retry.delay), Some(Duration::ZERO));
        let old = app.begin_approval_read().unwrap();
        app.clear_daemon_transients();
        assert!(app.approval_retry.is_none() && app.approvals.is_empty());
        let new = app.begin_approval_read().unwrap();
        app.finish_approval_read(old, Err(ApiError::Transport("late".into())));
        assert!(app.approval_retry.is_none() && app.approval_list_in_flight);
        let http = |status| ApiError::Http { status, body: String::new() };
        app.finish_approval_read(new, Err(http(503)));
        assert_eq!(app.approval_retry.unwrap().delay, Duration::from_secs(1));
        let manual = app.begin_approval_read().unwrap();
        app.finish_approval_read(manual, Err(http(401)));
        assert_eq!(app.conn.phase, ConnPhase::Unauthorized);
        assert!(app.approval_retry.is_none() && !app.approval_queue_ready());
    }

    #[test]
    fn cancellation_rechecks_the_global_queue_without_dropping_siblings() {
        let mut app = ready();
        let event = |id: &str| EventMsg::WorkStateChanged {
            work_id: id.into(),
            status: "cancelled".into(),
        };
        let scope = EventScope {
            work_id: Some("b".into()),
            ..Default::default()
        };
        app.observe_approval_boundary(&scope, &event("a"));
        assert!(!app.approvals_stale);
        let read = app.begin_approval_read().unwrap();
        app.observe_approval_boundary(&scope, &event("b"));
        assert!(app.approvals_stale && app.approvals.len() == 2);
        app.finish_approval_read(read, Ok(ApprovalsListResponse { approvals: vec![] }));
        assert!(app.approvals_stale && app.approvals.len() == 2);

        // An initial read has no visible matches. Reject it if the returned
        // rows include a Work that ended while the response was in transit.
        app.approvals.clear();
        let read = app.begin_approval_read().unwrap();
        app.observe_approval_boundary(&scope, &event("b"));
        assert!(!app.approvals_stale && !app.approval_queue_ready());
        let queue = ApprovalsListResponse {
            approvals: vec![row("pending", "b", 1)],
        };
        app.finish_approval_read(read, Ok(queue.clone()));
        assert!(app.approvals.is_empty() && app.approvals_stale);
        let fresh = app.begin_approval_read().unwrap();
        app.finish_approval_read(fresh, Ok(queue));
        assert!(app.approval_queue_ready() && app.approvals.len() == 1);
    }

    fn end_turn(app: &mut AppState, work: Option<&str>, chat: &str) {
        app.observe_approval_boundary(
            &EventScope {
                work_id: work.map(str::to_owned),
                chat_id: Some(chat.into()),
                ..Default::default()
            },
            &EventMsg::TurnAborted {
                turn_id: "done".into(),
                reason: crate::api::dto::TurnAbortReason::Interrupted,
            },
        );
    }

    #[test]
    fn unrelated_terminals_do_not_starve_the_queue_or_merge_chat_and_work_scopes() {
        let mut app = ready();
        let mut chat = row("chat", "owner", 2);
        chat.work_id = None;
        let queue = ApprovalsListResponse {
            approvals: vec![row("first", "a", 1), chat],
        };
        for seq in 1..=3 {
            let read = app.begin_approval_read().unwrap();
            assert!(app.begin_approval_read().is_none());
            end_turn(&mut app, None, "chat-a");
            end_turn(&mut app, None, "a");
            apply_event(
                &mut app,
                DaemonEventEnvelope {
                    seq,
                    ts_ms: 0,
                    scope: EventScope {
                        work_id: Some("chat-owner".into()),
                        chat_id: Some("chat-owner".into()),
                        ..Default::default()
                    },
                    event: EventMsg::WorkerLifecycle {
                        run_id: "chat-owner".into(),
                        worker_id: "worker".into(),
                        archetype: "test".into(),
                        status: "completed".into(),
                        phase: String::new(),
                        summary: None,
                    },
                },
            );
            app.finish_approval_read(read, Ok(queue.clone()));
            assert_eq!(app.approvals, queue.approvals);
            assert!(app.approval_queue_ready());
        }
        app.approvals.clear();
        let read = app.begin_approval_read().unwrap();
        end_turn(&mut app, None, "chat-owner");
        app.finish_approval_read(read, Ok(queue));
        assert!(app.approvals.is_empty() && app.approvals_stale);
    }

    #[test]
    fn retired_or_failed_reads_cannot_release_another_read_or_share_its_boundaries() {
        let mut app = ready();
        let old = app.begin_approval_read().unwrap();
        end_turn(&mut app, Some("fresh"), "other");
        app.retire_approval_requests();
        let failed = app.begin_approval_read().unwrap();
        app.finish_approval_read(
            old,
            Err(ApiError::Http {
                status: 401,
                body: String::new(),
            }),
        );
        assert!(app.approval_list_in_flight && app.conn.phase == ConnPhase::Ready);
        end_turn(&mut app, Some("fresh"), "other");
        app.finish_approval_read(failed, Err(ApiError::Transport("failed".into())));
        assert!(app.approval_list_failed && !app.approvals_stale);
        assert!(!app.approval_queue_ready() && !app.approval_list_in_flight);

        let manual = app.begin_approval_read().unwrap();
        app.finish_approval_read(failed, Ok(ApprovalsListResponse { approvals: vec![] }));
        assert!(app.approval_list_in_flight && app.approvals.len() == 2);
        let fresh = ApprovalsListResponse {
            approvals: vec![row("third", "fresh", 3)],
        };
        app.finish_approval_read(manual, Ok(fresh.clone()));
        app.finish_approval_read(old, Ok(ApprovalsListResponse { approvals: vec![] }));
        assert!(app.approval_queue_ready() && !app.approval_list_failed);
        assert_eq!(app.approvals, fresh.approvals);
    }

    #[test]
    fn terminal_tracking_is_bounded_and_overflow_discards_only_the_current_get() {
        let mut app = ready();
        let read = app.begin_approval_read().unwrap();
        for n in 0..MAX_TERMINAL_SCOPES {
            end_turn(&mut app, None, &n.to_string());
        }
        end_turn(&mut app, None, "0");
        assert!(!app.approvals_stale);
        end_turn(&mut app, Some("overflow"), "0");
        assert!(app.approvals_stale && app.approval_read.works.is_empty());
        app.finish_approval_read(read, Ok(ApprovalsListResponse { approvals: vec![] }));
        assert!(app.approvals_stale && app.approvals.len() == 2);
        let next = app.begin_approval_read().unwrap();
        end_turn(&mut app, None, &"x".repeat(MAX_SCOPE_BYTES + 1));
        assert!(app.approvals_stale && app.approval_read.chats.is_empty());
        app.finish_approval_read(next, Ok(ApprovalsListResponse { approvals: vec![] }));
        let fresh = app.begin_approval_read().unwrap();
        app.finish_approval_read(fresh, Ok(ApprovalsListResponse { approvals: vec![] }));
        assert!(app.approval_queue_ready() && app.approvals.is_empty());
    }
}
