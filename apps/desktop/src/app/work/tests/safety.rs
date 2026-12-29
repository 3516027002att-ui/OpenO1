use super::{conflict, row, selected, single_file};
use crate::api::ApiError;
use crate::api::dto::{
    DaemonEventEnvelope, EventMsg, EventScope, ResumeWorkRequest, TokenUsage, WorkDiffFileKind,
    WorkResponse, WorkRollbackOutcome, WorkStatus,
};
use crate::app::work::refresh::Refresh;
use crate::app::work::writes::Change;
use crate::app::{AppState, ConnPhase, ToastKind, apply, events};

pub(super) fn paused() -> AppState {
    let mut app = selected();
    let mut work = row("A", 11);
    work.status = WorkStatus::Paused;
    app.upsert_work(work);
    app
}

#[test]
fn locked_pro_only_allows_the_verified_workflow_for_this_selection_and_checkpoint() {
    use crate::api::dto::{OrchestrationProfileKind as Tier, WorkDetailResponse};
    let mut app = paused();
    let mut work = app.selected_work().unwrap().clone();
    work.execution_tier = Tier::Pro;
    work.checkpoint_seq = 42;
    work.checkpoint_sha256 = Some("a".repeat(64));
    let resume = Change::Resume(Default::default());
    for hint in [None, Some(false), Some(true)] {
        apply::work_detail(&mut app, Ok(WorkDetailResponse {
            work: work.clone(), pending_approvals: vec![], independent_workflow: hint, context_stats: None,
        }));
        assert_eq!(app.can_change_work("A", &resume), hint == Some(true));
        assert!(app.can_change_work("A", &Change::Cancel));
        assert!(app.can_rollback_work("A"));
        if hint != Some(true) {
            assert!(app.begin_change("A", &resume).is_none());
        }
    }
    let old = work.clone();
    work.checkpoint_sha256 = Some("b".repeat(64));
    work.updated_at_ms += 1;
    app.upsert_work(work.clone());
    assert!(!app.can_change_work("A", &resume));
    apply::work_detail(&mut app, Ok(WorkDetailResponse {
        work: old, pending_approvals: vec![], independent_workflow: Some(true), context_stats: None,
    }));
    assert!(!app.can_change_work("A", &resume));
    app.works.apply_detail(work, true);
    assert!(app.can_change_work("A", &resume));
    app.works.select("B".into());
    app.works.select("A".into());
    assert!(!app.can_change_work("A", &resume));
}

pub(super) fn outcome() -> WorkRollbackOutcome {
    WorkRollbackOutcome {
        work_id: "A".to_owned(),
        restored_files: vec!["x".into()],
        deleted_files: vec![],
        skipped_already_clean: vec![],
        forced_conflicts: vec![],
        new_workspace_fingerprint: "new".into(),
    }
}

#[test]
fn all_files_are_explicit_and_only_the_diff_checkpoint_authorizes_a_write() {
    let mut app = paused();
    let generation = app.works.rollback_generation();
    let all = app.works.rollback_request(generation, None).unwrap();
    assert_eq!(all.paths, Some(vec!["x".into(), "y".into()]));
    assert_eq!(all.expected_checkpoint_seq, Some(42));
    assert_eq!(app.selected_work().unwrap().checkpoint_seq, 0);
    for i in 0..7 {
        let mut bad = all.clone();
        match i {
            0 => bad.paths = None,
            1 => bad.paths = Some(vec![]),
            2 => bad.paths = Some(vec!["x".into(), "x".into()]),
            3 => bad.paths = Some(vec!["unreviewed".into()]),
            4 => bad.expected_checkpoint_seq = None,
            5 => bad.expected_checkpoint_seq = Some(41),
            _ => bad.expected_conflicts = Some(vec![]),
        }
        assert!(app.begin_work_rollback("A", &bad).is_none());
    }
    app.works.diff.as_mut().unwrap().checkpoint_seq = None;
    assert!(app.works.rollback_request(generation, None).is_none());
    assert!(app.begin_work_rollback("A", &all).is_none());
    assert!(app.works.diff.is_some());
}

#[test]
fn rollback_eligibility_defaults_to_read_only_for_legacy_diff() {
    let mut app = paused();
    let generation = app.works.rollback_generation();
    let mut old = serde_json::to_value(app.works.diff.as_ref().unwrap()).unwrap();
    for file in old["files"].as_array_mut().unwrap() {
        file.as_object_mut().unwrap().remove("rollback_eligible");
        file["unified_diff"] = serde_json::json!("+still visible");
    }
    let legacy = serde_json::from_value(old).unwrap();
    apply::diff(&mut app, Ok(legacy));
    let files = &app.works.diff.as_ref().unwrap().files;
    assert!(files.iter().all(|file| !file.rollback_eligible));
    assert_eq!(files[0].unified_diff, "+still visible");
    assert!(!app.can_rollback_work("A"));
    assert!(app.works.rollback_request(generation, None).is_none());
    let refreshed = app.works.rollback_generation();
    assert!(app.works.rollback_request(refreshed, None).is_none());
    assert!(app.works.rollback_request(refreshed, Some("x")).is_none());
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
}

#[test]
fn rollback_eligibility_rejects_a_mixed_group_without_dropping_paths() {
    let mut app = paused();
    let generation = app.works.rollback_generation();
    let all = app.works.rollback_request(generation, None).unwrap();
    let y = app.works.rollback_request(generation, Some("y")).unwrap();
    app.works.diff.as_mut().unwrap().files[1].rollback_eligible = false;
    assert!(app.can_rollback_work("A"));
    assert!(app.works.rollback_request(generation, None).is_none());
    assert!(app.works.rollback_request(generation, Some("y")).is_none());
    assert!(app.begin_work_rollback("A", &all).is_none());
    assert!(app.begin_work_rollback("A", &y).is_none());
    let x = app.works.rollback_request(generation, Some("x")).unwrap();
    assert_eq!(x, single_file());
    let sent = app.begin_work_rollback("A", &x).unwrap();
    assert!(app.settle_work_write(&sent));
    apply::rollback(&mut app, Err(conflict("A", "x")));
    let generation = app.works.rollback_generation();
    app.works.arm(generation);
    let force = app.works.force_request(generation).unwrap();
    assert_eq!(force.paths, x.paths);
    assert!(app.begin_work_rollback("A", &force).is_some());
}

#[test]
fn rollback_eligibility_rechecks_every_original_target_before_force() {
    for revoke_before_arm in [true, false] {
        let mut app = paused();
        let all = app
            .works
            .rollback_request(app.works.rollback_generation(), None)
            .unwrap();
        let sent = app.begin_work_rollback("A", &all).unwrap();
        assert!(app.settle_work_write(&sent));
        apply::rollback(&mut app, Err(conflict("A", "x")));
        let generation = app.works.rollback_generation();
        assert!(app.works.can_force_rollback(generation));
        if !revoke_before_arm {
            app.works.arm(generation);
        }
        let prior = app.works.force_request(generation);
        assert_eq!(prior.is_some(), !revoke_before_arm);
        // y was part of the original request, even though only x conflicted.
        app.works.diff.as_mut().unwrap().files[1].rollback_eligible = false;
        app.works.arm(generation);
        assert!(!app.works.can_force_rollback(generation));
        assert!(app.works.force_request(generation).is_none());
        if let Some(prior) = prior {
            assert!(app.begin_work_rollback("A", &prior).is_none());
        } else {
            assert!(!app.works.conflict.as_ref().unwrap().armed);
        }
    }
}

#[test]
fn rollback_receipt_must_cover_disjoint_targets_with_the_right_action() {
    for case in 0..8 {
        let mut app = paused();
        app.works.diff.as_mut().unwrap().files[1].kind = WorkDiffFileKind::Created;
        let req = app
            .works
            .rollback_request(app.works.rollback_generation(), None)
            .unwrap();
        let sent = app.begin_work_rollback("A", &req).unwrap();
        assert!(
            app.begin_change("A", &Change::Resume(Default::default()))
                .is_none()
        );
        assert!(app.begin_work_rollback("A", &req).is_none());
        let mut reply = outcome();
        reply.deleted_files.push("y".into());
        match case {
            0 => reply.work_id = "B".into(),
            1 => reply.skipped_already_clean.push("x".into()),
            2 => reply.deleted_files.clear(),
            3 => reply.restored_files.push("extra".into()),
            4 => reply.deleted_files.push("y".into()),
            5 => std::mem::swap(&mut reply.restored_files, &mut reply.deleted_files),
            6 => reply.skipped_already_clean = std::mem::take(&mut reply.deleted_files),
            _ => {}
        }
        assert!(app.settle_work_write(&sent));
        apply::rollback(&mut app, Ok(reply.clone()));
        if case < 6 {
            assert!(app.works.last_rollback.is_none() && app.works.diff.is_none());
            assert!(app.toasts.iter().all(|t| t.kind != ToastKind::Success));
        } else {
            assert_eq!(app.works.last_rollback.as_ref(), Some(&reply));
            assert!(app.works.diff.is_some());
        }
    }
}

#[test]
fn force_binds_every_hash_and_never_survives_changed_preconditions() {
    for case in 0..5 {
        let mut app = paused();
        let original = app.begin_work_rollback("A", &single_file()).unwrap();
        assert!(app.settle_work_write(&original));
        apply::rollback(&mut app, Err(conflict("A", "x")));
        let generation = app.works.rollback_generation();
        app.works.arm(generation);
        let request = app.works.force_request(generation).unwrap();
        let mut tampered = request.clone();
        tampered.expected_conflicts.as_mut().unwrap()[0].actual_current_sha256 = None;
        assert!(app.begin_work_rollback("A", &tampered).is_none());
        tampered = request.clone();
        tampered.paths.as_mut().unwrap().push("y".into());
        assert!(app.begin_work_rollback("A", &tampered).is_none());
        let force = app.begin_work_rollback("A", &request).unwrap();
        assert_ne!(original.key, force.key);
        assert!(app.settle_work_write(&force));
        if case < 2 {
            let mut failure = conflict("A", "x");
            if let ApiError::Api { code, .. } = &mut failure {
                *code = if case == 0 {
                    "work_checkpoint_changed"
                } else {
                    "work_rollback_conflicts_changed"
                }
                .into();
            }
            apply::rollback(&mut app, Err(failure));
            assert!(app.works.diff.is_none() && app.works.diff_error.is_some());
        } else {
            let mut reply = outcome();
            reply.forced_conflicts = request.expected_conflicts.unwrap();
            if case == 2 {
                reply.forced_conflicts[0].actual_current_sha256 = None;
            }
            if case == 3 {
                reply.skipped_already_clean = std::mem::take(&mut reply.restored_files);
            }
            apply::rollback(&mut app, Ok(reply));
            assert_eq!(app.works.last_rollback.is_some(), case == 4);
        }
        assert!(app.works.force_request(generation).is_none());
        assert!(app.works.conflict.is_none());
    }
}

#[test]
fn bookkeeping_failure_clears_review_and_cannot_be_retried_even_if_the_receipt_is_bad() {
    for valid in [true, false] {
        let mut app = paused();
        let first = app.begin_work_rollback("A", &single_file()).unwrap();
        assert!(app.settle_work_write(&first));
        apply::rollback(&mut app, Err(conflict("A", "x")));
        let generation = app.works.rollback_generation();
        app.works.arm(generation);
        let req = app.works.force_request(generation).unwrap();
        let sent = app.begin_work_rollback("A", &req).unwrap();
        let mut receipt = outcome();
        receipt.forced_conflicts = req.expected_conflicts.unwrap();
        if !valid {
            receipt.work_id = "B".into();
        }
        let error = ApiError::Api {
            status: 500,
            code: "work_rollback_bookkeeping_failed".into(),
            message: "bookkeeping failed".into(),
            details: serde_json::json!({ "work_id": "A", "outcome": receipt }),
        };
        assert!(!error.is_retryable());
        assert!(app.settle_work_write(&sent));
        apply::rollback(&mut app, Err(error));
        let message = app.works.diff_error.as_deref().unwrap();
        assert_eq!(message.contains("文件已处理"), valid);
        assert!(message.contains("核对工作区"));
        assert!(app.works.diff.is_none() && app.works.last_rollback.is_none());
        assert!(app.works.force_request(generation).is_none());
        assert!(app.begin_work_rollback("A", &single_file()).is_none());
        assert!(
            app.toasts
                .iter()
                .all(|toast| toast.kind != ToastKind::Success)
        );
    }
}

#[test]
fn change_is_single_flight_and_only_an_unconfirmed_identical_action_reuses_the_key() {
    let mut app = paused();
    let resume = Change::Resume(Default::default());
    let first = app.begin_change("A", &resume).unwrap();
    assert!(app.begin_change("A", &resume).is_none());
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
    app.settle_change(&first, Err(ApiError::Transport("timeout".into())));
    assert!(app.begin_change("A", &resume).is_none());
    let shown = app.change_review("A", &resume).unwrap();
    app.acknowledge_change("A", &Change::Cancel, &shown);
    assert!(app.begin_change("A", &resume).is_none());
    app.acknowledge_change("A", &resume, &shown);
    assert!(!app.work_busy("A"));
    let second = app.begin_change("A", &resume).unwrap();
    assert_eq!(second.key, first.key);
    app.settle_change(&second, Err(ApiError::Decode("invalid".into())));
    let guided = Change::Resume(ResumeWorkRequest {
        inject_guidance: Some("review".into()),
        ..Default::default()
    });
    let third = app.begin_change("A", &guided).unwrap();
    assert_ne!(third.key, second.key);
    app.settle_change(&third, Ok(WorkResponse { work: row("A", 12) }));
    assert_eq!(app.selected_work().unwrap().status, WorkStatus::Running);
    assert!(app.begin_change("A", &guided).is_none());
    let mut next = row("A", 13);
    next.status = WorkStatus::Paused;
    app.upsert_work(next);
    let again = app.begin_change("A", &guided).unwrap();
    assert_ne!(again.key, third.key);
}

#[test]
fn unsent_work_writes_neither_create_nor_erase_an_unknown_change() {
    for rollback in [false, true] {
        let mut app = paused();
        let original = app.works.diff.clone().unwrap();
        let unsent = app.begin_change("A", &Change::Cancel).unwrap();
        app.settle_change(&unsent, Err(ApiError::Invalid("未启动".into())));
        assert!(app.change_review("A", &Change::Cancel).is_none());
        let first = app.begin_change("A", &Change::Cancel).unwrap();
        app.settle_change(&first, Err(ApiError::Transport("断开".into())));
        let review = app.change_review("A", &Change::Cancel).unwrap();
        app.acknowledge_change("A", &Change::Cancel, &review);
        if rollback {
            apply::diff(&mut app, Ok(original));
            let sent = app.begin_work_rollback("A", &single_file()).unwrap();
            app.settle_rollback(&sent, Err(ApiError::Invalid("未启动".into())));
        } else {
            let retry = app.begin_change("A", &Change::Cancel).unwrap();
            app.settle_change(&retry, Err(ApiError::Invalid("未启动".into())));
        }
        app.acknowledge_change("A", &Change::Cancel, &review);
        assert!(app.begin_change("A", &Change::Cancel).is_none());
        let shown = app.change_review("A", &Change::Cancel).unwrap();
        app.acknowledge_change("A", &Change::Cancel, &shown);
        let next = app.begin_change("A", &Change::Cancel).unwrap();
        assert_eq!(next.key, first.key);
    }
}

#[test]
fn a_new_work_revision_invalidates_a_checked_attempt_even_when_status_is_unchanged() {
    let mut app = selected();
    let sent = app.begin_change("A", &Change::Cancel).unwrap();
    app.settle_change(&sent, Err(ApiError::Transport("timeout".into())));
    let first = app.change_review("A", &Change::Cancel).unwrap();
    app.acknowledge_change("A", &Change::Cancel, &first);
    app.upsert_work(row("A", 13));
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    let updated = app.change_review("A", &Change::Cancel).unwrap();
    assert_ne!(updated, first);
    app.acknowledge_change("A", &Change::Cancel, &updated);
    assert_ne!(
        app.begin_change("A", &Change::Cancel).unwrap().key,
        sent.key
    );
}

#[test]
fn a_changed_daemon_requires_another_local_review_and_a_fresh_work_key() {
    for change in [Change::Cancel, Change::Resume(Default::default())] {
        let mut app = paused();
        app.conn.stream_epoch = Some("daemon-a".into());
        app.conn.commit_epoch();
        let sent = app.begin_change("A", &change).unwrap();
        app.settle_change(
            &sent,
            Err(ApiError::Http {
                status: 408,
                body: String::new(),
            }),
        );
        let shown = app.change_review("A", &change).unwrap();
        app.acknowledge_change("A", &change, &shown);
        app.conn.stream_generation += 1;
        app.conn.stream_epoch = Some("daemon-b".into());
        assert!(app.begin_change("A", &change).is_none());
        app.conn.commit_epoch();
        app.acknowledge_change("A", &change, &shown);
        assert!(app.begin_change("A", &change).is_none());
        let current = app.change_review("A", &change).unwrap();
        app.acknowledge_change("A", &change, &current);
        assert!(!app.work_busy("A"));
        assert_ne!(app.begin_change("A", &change).unwrap().key, sent.key);
    }
}

#[test]
fn changes_require_ready_current_selection_and_never_opt_in_to_workspace_drift() {
    let mut app = paused();
    let drift = Change::Resume(ResumeWorkRequest {
        allow_workspace_drift: true,
        ..Default::default()
    });
    assert!(app.begin_change("A", &drift).is_none());
    assert!(app.begin_change("B", &Change::Cancel).is_none());
    app.conn.phase = ConnPhase::Offline;
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    app.conn.phase = ConnPhase::Ready;
    app.conn.resync_pending = Some(7);
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    app.conn.resync_pending = None;
    let mut work = row("A", 15);
    work.status = WorkStatus::Completed;
    app.upsert_work(work);
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    assert!(
        app.begin_change("A", &Change::Resume(Default::default()))
            .is_none()
    );
}

#[test]
fn an_old_selection_or_stream_cannot_settle_a_new_write_or_change_authentication() {
    let mut app = selected();
    let old = app.begin_change("A", &Change::Cancel).unwrap();
    app.works.select("B".into());
    app.works.select("A".into());
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    let unauthorized = ApiError::Http {
        status: 401,
        body: String::new(),
    };
    app.settle_change(&old, Err(unauthorized.clone()));
    assert_eq!(app.conn.phase, ConnPhase::Ready);
    assert!(app.toasts.is_empty());
    app.works.refresh.started(100);
    assert!(app.works.refresh.diff_due());
    let shown = app.change_review("A", &Change::Cancel).unwrap();
    app.acknowledge_change("A", &Change::Cancel, &shown);
    let retry = app.begin_change("A", &Change::Cancel).unwrap();
    assert_eq!(retry.key, old.key);
    app.conn.stream_generation += 1;
    app.works.invalidate_requests();
    app.acknowledge_change("A", &Change::Cancel, &shown);
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    assert!(app.work_busy("A"));
    assert!(app.change_review("A", &Change::Cancel).is_none());
    app.settle_change(&retry, Err(unauthorized.clone()));
    assert!(!app.work_busy("A"));
    let shown = app.change_review("A", &Change::Cancel).unwrap();
    app.acknowledge_change("A", &Change::Cancel, &shown);
    let newest = app.begin_change("A", &Change::Cancel).unwrap();
    assert_ne!(newest.key, old.key);
    app.settle_change(&retry, Err(unauthorized));
    assert!(app.work_busy("A"));
    assert!(app.toasts.is_empty());
    app.settle_change(&newest, Ok(WorkResponse { work: row("B", 88) }));
    assert_eq!(app.conn.phase, ConnPhase::Ready);
    assert_eq!(app.selected_work().unwrap().id, "A");
    assert!(!app.work_busy("A"));
    assert_eq!(app.toasts.last().unwrap().kind, ToastKind::Error);
}

#[test]
fn an_in_flight_resume_excludes_cancel_and_retires_early_recovery_reads() {
    use crate::app::recovery::{Recovery, Status};

    for selected in ["A", "B"] {
        let mut app = paused();
        app.conn.stream_epoch = Some("source".into());
        let resume = Change::Resume(Default::default());
        let original = app.begin_change("A", &resume).unwrap();
        app.conn.stream_generation += 1;
        app.works.invalidate_requests();
        assert!(app.work_busy("A"));
        assert!(!app.work_busy("B"));
        assert!(app.begin_change("A", &Change::Cancel).is_none());
        assert!(app.begin_change("A", &resume).is_none());
        assert!(app.begin_work_rollback("A", &single_file()).is_none());
        app.works.select(selected.into());
        app.conn.resync_pending = Some(72);
        let group = Recovery::begin(&mut app, 0..0).unwrap();
        assert_eq!(group.status(&app), Status::Current);
        app.settle_change(
            &original,
            Ok(WorkResponse {
                work: row("A", 222),
            }),
        );
        assert!(!app.work_busy("A"));
        assert_eq!(group.status(&app), Status::SelectionChanged);
        assert_eq!(app.selected_work().unwrap().id, selected);
        assert!(
            app.works
                .list
                .iter()
                .any(|r| r.id == "A" && r.status == WorkStatus::Paused)
        );
        assert!(app.toasts.is_empty());
        app.conn.resync_in_flight = false;
        let next = Recovery::begin(&mut app, 0..0).unwrap();
        app.settle_change(&original, Err(ApiError::Transport("duplicate".into())));
        assert_eq!(next.status(&app), Status::Current);
    }
}

#[test]
fn late_resume_needs_fresh_detail_even_when_the_list_still_contains_the_work() {
    use crate::app::work::Request;
    use crate::api::dto::WorkDetailResponse;
    let mut app = paused();
    let resume = Change::Resume(Default::default());
    let sent = app.begin_change("A", &resume).unwrap();
    app.conn.stream_generation += 1;
    let early = app.works.begin(Request::Detail, None, Some("chat"), Some("A")).unwrap();
    app.settle_change(&sent, Ok(WorkResponse { work: row("A", 42) }));
    assert!(!early.current(&app));
    assert!(!app.can_change_work("A", &resume));
    assert!(app.can_change_work("A", &Change::Cancel));
    app.works.refresh.started(0);
    app.works.replace_list(app.works.list.clone(), false);
    assert!(app.works.refresh.detail_due());
    assert!(!app.can_change_work("A", &resume));
    app.works.begin(Request::Detail, None, Some("chat"), Some("A")).unwrap();
    apply::work_detail(&mut app, Err(ApiError::Transport("offline".into())));
    assert!(!app.can_change_work("A", &resume));
    app.works.begin(Request::Detail, None, Some("chat"), Some("A")).unwrap();
    apply::work_detail(&mut app, Ok(WorkDetailResponse {
        work: row("A", 42),
        pending_approvals: Vec::new(),
        independent_workflow: None,
        context_stats: None,
    }));
    assert!(!app.works.detail_failed);
    assert_eq!(app.selected_work().unwrap().status, WorkStatus::Running);
    assert!(!app.can_change_work("A", &resume));
}

#[test]
fn a_replaced_daemon_cannot_settle_the_new_work_or_hold_it_busy() {
    use crate::api::Client;
    for token_change in [true, false] {
        let mut app = paused();
        app.client = Some(Client::new("http://localhost".into(), "one".into()));
        app.conn.stream_epoch = Some("one".into());
        let first = app.begin_change("A", &Change::Cancel).unwrap();
        app.conn.stream_generation += 1;
        app.works.invalidate_requests();
        if token_change {
            app.client = Some(Client::new("http://localhost".into(), "two".into()));
        } else {
            app.conn.stream_epoch = Some("two".into());
        }
        assert!(!app.work_busy("A"));
        let new = app
            .begin_change("A", &Change::Resume(Default::default()))
            .unwrap();
        app.settle_change(
            &first,
            Err(ApiError::Http {
                status: 401,
                body: String::new(),
            }),
        );
        assert!(app.work_busy("A"));
        assert!(app.toasts.is_empty());
        app.settle_change(
            &new,
            Ok(WorkResponse {
                work: row("A", 123),
            }),
        );
        assert_eq!(app.selected_work().unwrap().status, WorkStatus::Running);
        assert!(!app.work_busy("A"));
    }
}

#[test]
fn an_unfinished_injection_cannot_follow_a_resume_and_does_not_block_cancel() {
    let mut app = paused();
    let pending = crate::app::state::PendingWrite {
        operation: 12,
        stream: 0,
        resync: 0,
    };
    app.track_injection("A", pending);
    assert!(!app.can_change_work("A", &Change::Resume(Default::default())));
    assert!(app.can_change_work("A", &Change::Cancel));
    app.works.injections.finish("A", pending).unwrap();
    assert!(app.can_change_work("A", &Change::Resume(Default::default())));
}

#[test]
fn bursts_coalesce_and_legacy_final_reads_have_a_hard_stop() {
    let mut r = Refresh::default();
    assert!(r.deadline().is_none());
    for _ in 0..10_000 {
        r.changed();
    }
    assert_eq!(r.deadline(), Some(0));
    r.started(100);
    for _ in 0..10_000 {
        r.changed();
    }
    r.completed(&[], 101);
    assert_eq!(r.deadline(), Some(450));
    r.started(450);
    r.completed(&[], 500);
    assert!(r.deadline().is_none());
    for i in 0..1_000 {
        r.finished_turn(&format!("work-{i}"));
    }
    for _ in 0..3 {
        let next = r.deadline().unwrap();
        r.started(next);
        r.completed(&[], next + 10);
    }
    assert!(r.deadline().is_none());
    r.finished_turn("A");
    r.started(10_000);
    r.completed(&[row("A", 10)], 10_005);
    assert_eq!(r.deadline(), Some(10_705));
    r.persisted("A");
    assert_eq!(r.deadline(), Some(10_350));
    r.started(10_350);
    r.completed(&[], 10_360);
    assert!(r.deadline().is_none());
}

fn emit(app: &mut AppState, parent: &str, id: &str, event: EventMsg) {
    let env = DaemonEventEnvelope {
        seq: app.conn.applied_seq + 1,
        ts_ms: 100,
        scope: EventScope {
            work_id: Some(id.into()),
            chat_id: Some(parent.into()),
            ..Default::default()
        },
        event,
    };
    assert!(events::apply_event(app, env).applied);
}

#[test]
fn project_scoped_writes_require_the_right_owner_even_when_the_work_is_off_page() {
    use crate::api::dto::{WorkDetailResponse, WorksResponse};
    use crate::app::work::Request;
    let mut app = paused();
    app.chat.chat_id = None;
    app.nav.project_id = Some("chat-project".into());
    app.nav.work_scope_project_only = true;
    app.nav.work_project_id = Some("one".into());
    let mut own = row("A", 12);
    own.project_id = Some("one".into());
    own.parent_chat_id = None;
    own.status = WorkStatus::Paused;
    app.upsert_work(own.clone());
    app.works.replace_list(vec![], false);
    assert!(app.can_change_work("A", &Change::Resume(Default::default())));
    assert!(app.can_rollback_work("A"));
    let ticket = app
        .works
        .begin_scoped(Request::Detail, Some("one"), None, true, Some("A"))
        .unwrap();
    assert!(ticket.current(&app));
    let mut foreign = own.clone();
    foreign.project_id = Some("two".into());
    foreign.updated_at_ms = 14;
    apply::work_detail(
        &mut app,
        Ok(WorkDetailResponse {
            work: foreign.clone(),
            pending_approvals: Vec::new(),
            independent_workflow: None,
            context_stats: None,
        }),
    );
    assert_eq!(app.selected_work(), Some(&own));
    apply::works(
        &mut app,
        Ok(WorksResponse {
            works: vec![foreign.clone()],
        }),
    );
    assert!(app.works.list.is_empty() && app.works.error.is_some());
    let event = |seq: u64, project: &str| DaemonEventEnvelope {
        seq,
        ts_ms: 22,
        scope: EventScope {
            project_id: Some(project.into()),
            work_id: Some("A".into()),
            ..Default::default()
        },
        event: EventMsg::WorkStateChanged {
            work_id: "A".into(),
            status: "completed".into(),
        },
    };
    assert!(events::apply_event(&mut app, event(1, "two")).applied);
    assert!(app.works.refresh.deadline().is_none());
    assert!(events::apply_event(&mut app, event(2, "one")).applied);
    assert_eq!(app.conn.applied_seq, 2);
    assert!(app.works.refresh.deadline().is_some());
    app.nav.work_project_id = Some("two".into());
    assert!(!ticket.current(&app));
    assert!(app.selected_work().is_none());
    assert!(app.begin_change("A", &Change::Cancel).is_none());
    assert!(
        app.begin_change("A", &Change::Resume(Default::default()))
            .is_none()
    );
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
    app.works
        .injections
        .switch(Some("two"), None, Some("A"), String::new());
    assert!(!app.injection_target(app.works.selection_generation()));
}

#[test]
fn lifecycle_refresh_is_scoped_and_token_deltas_never_double_count_a_snapshot() {
    let mut app = selected();
    let persisted = EventMsg::WorkStateChanged {
        work_id: "A".into(),
        status: "completed".into(),
    };
    emit(&mut app, "other", "A", persisted.clone());
    emit(&mut app, "chat", "B", persisted.clone());
    let delta = EventMsg::TokenCount(TokenUsage {
        total_tokens: 7,
        ..Default::default()
    });
    emit(&mut app, "chat", "B", delta.clone());
    assert!(app.works.live_usage.is_none());
    for _ in 0..100 {
        emit(&mut app, "chat", "A", delta.clone());
    }
    assert_eq!(app.works.live_usage.unwrap().total_tokens, 700);
    assert!(app.works.refresh.deadline().is_none());
    let mut record = row("A", 20);
    record.usage.total_tokens = 700;
    app.upsert_work(record);
    assert_eq!(app.selected_work().unwrap().usage.total_tokens, 700);
    emit(&mut app, "chat", "A", persisted);
    assert_eq!(app.works.refresh.deadline(), Some(0));
    assert_eq!(app.selected_work().unwrap().status, WorkStatus::Running);
    app.works.refresh.started(100);
    assert!(app.works.refresh.diff_due());
    app.chat.chat_id = None;
    app.works.clear_for_chat();
    emit(
        &mut app,
        "other",
        "A",
        EventMsg::TurnStarted {
            turn_id: "t".into(),
        },
    );
    assert_eq!(app.works.refresh.deadline(), Some(0));
    assert!(app.chat.live.is_none());
}

#[test]
fn compatible_status_events_request_detail_for_a_selection_outside_the_list_page() {
    let mut app = selected();
    let status = |id: &str| EventMsg::OrchestrationPhaseChanged {
        run_id: id.into(),
        from_phase: String::new(),
        to_phase: "completed".into(),
        reason: "work_state_changed".into(),
    };
    emit(&mut app, "chat", "A", status("B"));
    assert!(app.works.refresh.deadline().is_none());
    emit(&mut app, "chat", "A", status("A"));
    assert_eq!(app.selected_work().unwrap().phase, "stored");
    app.works.refresh.started(20);
    app.works.replace_list(vec![row("B", 20)], false);
    assert!(app.works.refresh.detail_due());
    assert!(app.works.refresh.diff_due());
    app.works.select("B".into());
    assert!(!app.works.refresh.detail_due() && !app.works.refresh.diff_due());
}

#[test]
fn a_turn_end_cannot_claim_completion_or_mask_a_later_persisted_result() {
    let mut app = selected();
    emit(
        &mut app,
        "chat",
        "A",
        EventMsg::TurnComplete {
            turn_id: "turn".into(),
            last_agent_message: None,
            usage: TokenUsage::default(),
            tool_calls_count: 0,
        },
    );
    assert_eq!(app.selected_work().unwrap().status, WorkStatus::Running);
    app.works.refresh.started(30);
    app.works.replace_list(vec![row("A", 21)], false);
    assert!(app.works.refresh.deadline().is_some());
    assert!(!app.works.refresh.diff_due());
    let mut done = row("A", 22);
    done.status = WorkStatus::Completed;
    app.works.refresh.started(700);
    app.works.replace_list(vec![done], false);
    assert_eq!(app.selected_work().unwrap().status, WorkStatus::Completed);
    assert!(app.works.refresh.deadline().is_none());
    assert!(app.works.refresh.diff_due());
    assert!(app.chat.live.is_none());
}
