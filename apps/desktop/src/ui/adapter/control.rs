//! The pending queue and the desktop lease are authoritative global state.
//! In particular an earlier GET must never undo a newer emergency stop.
use crate::api::dto::{DesktopLeaseResponse, DesktopLeaseState};
use crate::api::{ApiError, Client};
use crate::app::{AppState, Command, ConnPhase, ToastKind, UiHint, apply};
use crate::features::{approvals, system};
use crate::ui::Root;
use crate::ui::settings_view::ServiceCheck;
use std::time::{Duration, Instant};

pub(super) fn poll(root: &mut Root, tx: &mut rune::Tx) -> bool {
    let app = &root.app;
    if app.conn.phase != ConnPhase::Ready || app.conn.resync_pending.is_some()
        || app.client.is_none() || app.is_preview() {
        return false;
    }
    let mut pending = app.approval_read_delay(Instant::now());
    let refresh_approvals = pending == Some(Duration::ZERO);
    let refresh_lease = app.lease_stale && !app.reset_pending;
    if refresh_approvals {
        super::dispatch(root, Command::LoadApprovals);
        // Failing to start the HTTP worker completes synchronously. Arrange
        // its wake here too, since there will be no callback to request a poll.
        pending = root.app.approval_read_delay(Instant::now());
    }
    if let Some(delay) = pending {
        tx.wake_after(delay);
    }
    if refresh_lease {
        super::dispatch(root, Command::LoadLease);
    }
    refresh_approvals || refresh_lease
}

pub(super) fn retire_operations(root: &mut Root) {
    let app = &mut root.app;
    if app.reset_pending {
        app.toast(ToastKind::Warning, "连接已断开，桌面控制请求的结果尚未确认");
    }
    app.lease_operation = app.lease_operation.wrapping_add(1);

    app.reset_pending = false;
    root.ui.reset_ack = None;
}

#[derive(Clone, Copy)]
struct LeaseRead {
    generation: u64,
    request: u64,
}

impl LeaseRead {
    fn new(app: &mut AppState) -> Self {
        app.lease_read_generation = app.lease_read_generation.wrapping_add(1);
        app.lease_stale = false;
        Self { generation: app.lease_generation, request: app.lease_read_generation }
    }

    fn current(&self, app: &AppState) -> bool {
        self.generation == app.lease_generation && self.request == app.lease_read_generation
            && !app.reset_pending && app.conn.resync_pending.is_none()
    }
}

#[derive(Clone, Copy)]
struct LeaseWrite {
    generation: u64,
    operation: u64,
}

impl LeaseWrite {
    fn start(root: &mut Root) -> Option<Self> {
        let app = &mut root.app;
        if root.ui.reset_ack != Some(app.lease_generation)
            || !matches!(&app.lease, DesktopLeaseState::EmergencyStopped { stop_id, .. } if !stop_id.trim().is_empty())
            || app.conn.phase != ConnPhase::Ready || app.conn.resync_pending.is_some()
            || app.lease_stale || app.reset_pending {
            return None;
        }
        root.ui.reset_ack = None;
        app.lease_generation = app.lease_generation.wrapping_add(1);
        app.lease_operation = app.lease_operation.wrapping_add(1);

        app.reset_pending = true;
        Some(Self { generation: app.lease_generation, operation: app.lease_operation })
    }

    fn finish(self, app: &mut AppState, result: Result<DesktopLeaseResponse, ApiError>) -> UiHint {
        if app.lease_operation != self.operation {
            return UiHint::None;
        }

        app.reset_pending = false;
        if app.lease_generation != self.generation {
            // A newer SSE transition or snapshot won the race. Read back
            // when the response disagrees, never replay a write.
            if !result.as_ref().is_ok_and(|r| r.lease == app.lease) {
                app.lease_stale = true;
                if let Err(error) = result {
                    app.toast(ToastKind::Warning, format!("桌面控制结果待核对，{}", error.user_message()));
                }
            }
            return UiHint::Instant;
        }
        let result = result.and_then(|r| {
            if matches!(&r.lease, DesktopLeaseState::Free) {
                Ok(r)
            } else {
                Err(ApiError::Decode("桌面控制结果与请求不一致".into()))
            }
        });
        if result.is_err() {
            app.lease_stale = true;
        }
        if result.as_ref().is_err_and(|e| e.is_conflict() && e.code() == Some("emergency_stop_changed")) {
            app.toast(ToastKind::Warning, "急停状态已变化，请重新检查后再复位");
            return UiHint::Instant;
        }
        apply::reset_emergency_stop(app, result)
    }
}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    match cmd {
        C::RefreshCapabilities => {
            let check = ServiceCheck::current(root);
            if root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some()
                || root.ui.settings.service_check == Some(check) {
                return;
            }
            // One read-only refresh for both panels. A reconnect retires the
            // indicator. Do not compete with a pending desktop lease refresh.
            root.ui.settings.service_check = Some(check);
            let read = LeaseRead {
                generation: root.app.lease_generation,
                request: root.app.lease_read_generation,
            };
            super::root_job(
                root,
                client,
                |c| Ok((system::health(c)?, system::capabilities(c)?)),
                move |root, res| {
                    if ServiceCheck::current(root) != check {
                        return UiHint::None;
                    }
                    root.ui.settings.service_check = None;
                    root.ui.settings.service_failed = res.is_err().then_some(check);
                    let Ok((health, capabilities)) = res else { return UiHint::None };
                    let app = &mut root.app;
                    app.health = Some(health);
                    // A newer SSE transition, stop reset or authoritative GET
                    // outranks the lease embedded in a capability snapshot.
                    if !read.current(app) || app.lease_stale || capabilities.desktop_lease == app.lease {
                        app.capabilities = Some(capabilities);
                        return UiHint::None;
                    }
                    apply::capabilities(app, Ok(capabilities))
                },
            );
        }
        C::RefreshHealth | C::LoadLease => {
            if root.app.reset_pending || root.app.conn.resync_pending.is_some() {
                root.app.lease_stale = true;
                return;
            }
            let read = LeaseRead::new(&mut root.app);
            if matches!(cmd, C::RefreshHealth) {
                super::job(root, client, system::health, move |app, res| {
                    if !read.current(app) { return UiHint::None; }
                    apply::health(app, res)
                });
            } else {
                super::job(root, client, system::lease, move |app, res| {
                    if !read.current(app) { return UiHint::None; }
                    apply::lease(app, res)
                });
            }
        }
        C::ResetEmergencyStop => {
            let DesktopLeaseState::EmergencyStopped { stop_id, .. } = &root.app.lease else { return };
            let expected_stop_id = stop_id.clone();
            let Some(write) = LeaseWrite::start(root) else { return };
            super::spawn_job(root, client, move |client| system::reset_emergency_stop(client, &expected_stop_id),
                move |root, res| write.finish(&mut root.app, res));
        }
        C::LoadApprovals => {
            let Some(request) = root.app.begin_approval_read() else { return };
            super::job(root, client, approvals::list_pending, move |app, res| {
                app.finish_approval_read(request, res)
            });
        }
        C::ResolveApproval { approval_id, req, idem } => {
            let Some(sent) = crate::app::approvals::Decision::begin(&mut root.app, &approval_id, req.decision) else {
                return;
            };
            // A retired stream must not drop the only callback that can
            // release this physical POST. Decision validates its own owner.
            super::spawn_job(root, client,
                move |c| approvals::resolve(c, &approval_id, &req, &idem),
                move |root, result| sent.finish(&mut root.app, result));
        }
        _ => unreachable!("only approval and lease commands are routed here"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{ApprovalsListResponse, DaemonEventEnvelope, EventMsg, EventScope};
    use crate::app::events::apply_event;

    fn stopped(at: u64) -> DesktopLeaseState {
        DesktopLeaseState::EmergencyStopped { stop_id: format!("stop_{at}"), stopped_at_ms: at, previous_holder_work_id: None, reason: "test".into() }
    }

    #[test]
    fn a_new_hotkey_stop_invalidates_the_old_read_ack_and_reset() {
        let mut root = Root::new();
        root.app.conn.phase = ConnPhase::Ready;
        let old = LeaseRead::new(&mut root.app);
        root.app.set_lease(stopped(1));
        assert!(!old.current(&root.app));
        assert!(LeaseWrite::start(&mut root).is_none());
        root.ui.reset_ack = Some(root.app.lease_generation);
        root.app.set_lease(stopped(2));
        assert!(LeaseWrite::start(&mut root).is_none());
        root.ui.reset_ack = Some(root.app.lease_generation);
        let reset = LeaseWrite::start(&mut root).unwrap();
        root.app.set_lease(stopped(3));
        reset.finish(&mut root.app, Ok(DesktopLeaseResponse { lease: DesktopLeaseState::Free }));
        assert_eq!(root.app.lease, stopped(3));
        assert!(root.app.lease_stale && !root.app.reset_pending);
    }

    #[test]
    fn failed_reset_keeps_the_stop_and_requires_a_fresh_lease() {
        let mut root = Root::new();
        root.app.conn.phase = ConnPhase::Ready;
        root.app.set_lease(stopped(1));
        root.ui.reset_ack = Some(root.app.lease_generation);
        let write = LeaseWrite::start(&mut root).unwrap();
        write.finish(&mut root.app, Err(ApiError::Invalid("无法启动后台请求".into())));
        assert!(!root.app.reset_pending && root.app.lease_stale);
        assert_eq!(root.app.lease, stopped(1));
    }

    fn queue(id: &str) -> ApprovalsListResponse {
        ApprovalsListResponse {
            approvals: vec![serde_json::from_value(serde_json::json!({
                "seq": 1, "approval_id": id, "scope_id": "s", "call_id": "c",
                "tool_name": "test", "reason": "", "summary": "", "created_at_ms": 0
            })).unwrap()],
        }
    }

    #[test]
    fn an_unstarted_approval_post_releases_its_lock_without_retiring_the_queue() {
        use crate::api::dto::{ResolveApprovalRequest, ReviewDecision};
        let mut root = Root::new();
        root.app.conn.phase = ConnPhase::Ready;
        root.app.client = Some(Client::new("http://localhost".into(), "test".into()));
        root.app.install_approvals(queue("pending"));
        let generation = root.app.approvals_generation;
        // Unit tests have no installed Rune handle. spawn_job delivers the
        // local failure synchronously, before it can start any network I/O.
        assert!(root.ui.handle.is_none());
        super::super::dispatch(&mut root, Command::ResolveApproval {
            approval_id: "pending".into(),
            req: ResolveApprovalRequest { decision: ReviewDecision::Denied, resolved_by: None },
            idem: "test".into(),
        });
        assert_eq!(root.app.approvals_generation, generation);
        assert_eq!(root.app.approvals, queue("pending").approvals);
        assert!(root.app.approval_queue_ready() && root.app.approval_writes.is_empty());
        assert!(root.app.resolved_approvals.is_empty());
        assert!(root.app.toasts.iter().any(|t| t.message.contains("无法启动后台请求")));
    }

    #[test]
    fn approval_conflict_invalidates_an_older_read_and_waits_for_the_fresh_queue() {
        use crate::api::dto::ReviewDecision;
        use crate::app::approvals::Decision;
        use serde_json::json;
        let mut app = AppState::default();
        app.conn.phase = ConnPhase::Ready;
        app.install_approvals(queue("old"));
        let sent = Decision::begin(&mut app, "old", ReviewDecision::Denied).unwrap();
        let old = app.begin_approval_read().unwrap();
        sent.finish(&mut app, Err(ApiError::Api {
            status: 409,
            code: "approval_already_resolved".into(),
            message: String::new(),
            details: json!({"approval_id":"old"}),
        }));
        app.finish_approval_read(old, Ok(queue("old")));
        assert!(app.approvals.is_empty() && app.approvals_stale && !app.approval_list_in_flight);
        let fresh = app.begin_approval_read().unwrap();
        app.finish_approval_read(fresh, Ok(queue("new")));
        assert_eq!(app.approvals, queue("new").approvals);
        assert!(app.approval_queue_ready() && app.approval_writes.is_empty());
    }

    #[test]
    fn resolved_approvals_stay_resolved_and_an_interrupted_initial_read_is_replaced() {
        let mut app = AppState::default();
        app.conn.phase = ConnPhase::Ready;
        let read = app.begin_approval_read().unwrap();
        let event = |seq, event| DaemonEventEnvelope { seq, ts_ms:0, scope:EventScope::default(), event };
        apply_event(&mut app, event(1, EventMsg::ApprovalRequested {
            approval_id:"p".into(), scope_id:"s".into(), call_id:"c".into(), tool_name:"test".into(),
            reason:String::new(), summary:String::new(),
        }));
        let old_list = queue("p");
        apply_event(&mut app, event(2, EventMsg::ApprovalResolved {
            approval_id:"p".into(), scope_id:"s".into(), call_id:"c".into(),
            decision: crate::api::dto::ReviewDecision::Denied,
        }));
        app.finish_approval_read(read, Ok(old_list));
        assert!(app.approvals.is_empty() && app.approvals_stale && !app.approval_list_in_flight);
    }
}
