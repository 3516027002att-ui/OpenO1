use super::{Request, conflict, request, row, selected, single_file};
use crate::api::ApiError;
use crate::api::dto::{
    ResumeWorkRequest, ReviewedCheckpoint, RollbackWorkRequest, WorkDiffSummary, WorkResponse,
    WorkStatus,
};
use crate::app::work::writes::Change;
use crate::app::{AppState, ConnPhase, ToastKind, apply};
use serde_json::json;

fn stopped(source: u8, status: WorkStatus) -> AppState {
    let mut app = selected();
    let mut work = row("A", 11);
    work.checkpoint_seq = 41;
    work.checkpoint_sha256 = Some("a".repeat(64));
    work.status = status;
    let mut diff = app.works.diff.take().unwrap();
    diff.checkpoint_sha256 = Some("b".repeat(64));
    match source {
        0 => work.phase = "workspace_review_required".into(),
        1 => {
            work.result = Some(json!({"workspace_review_required":true,"checkpoint_synced":false}))
        }
        2 => diff.workspace_review_required = true,
        4 => work.phase = "rollback_review_required".into(),
        _ => {}
    }
    app.upsert_work(work);
    apply::diff(&mut app, Ok(diff));
    app
}

fn confirm(app: &mut AppState) -> ReviewedCheckpoint {
    let shown = app.review_candidate().unwrap();
    assert!(app.acknowledge_workspace(app.works.rollback_generation(), &shown));
    shown
}

#[test]
fn each_review_signal_requires_an_explicit_ack_of_the_actual_disk_checkpoint() {
    for status in [WorkStatus::Paused, WorkStatus::InterruptedResumable] {
        for source in [0, 1, 2, 4] {
            let mut app = stopped(source, status);
            let work = app.selected_work().unwrap();
            assert_eq!(work.checkpoint_unsynced(), source == 1);
            assert!(app.works.review_required(work));
            assert!(!app.can_change_work("A", &Change::Resume(Default::default())));
            assert!(!app.can_rollback_work("A"));
            assert!(
                app.works
                    .rollback_request(app.works.rollback_generation(), None)
                    .is_none()
            );
            let mut forged = app.review_candidate().unwrap();
            let req = ResumeWorkRequest {
                reviewed_checkpoint: Some(forged.clone()),
                ..Default::default()
            };
            assert!(
                app.begin_change("A", &Change::Resume(req.clone()))
                    .is_none()
            );
            let mut rollback = single_file();
            rollback.reviewed_checkpoint = Some(forged.clone());
            assert!(app.begin_work_rollback("A", &rollback).is_none());
            forged.sha256 = "a".repeat(64);
            assert!(!app.acknowledge_workspace(app.works.rollback_generation(), &forged));
            let ack = confirm(&mut app);
            assert_eq!(ack.seq, 42);
            assert_eq!(ack.sha256, "b".repeat(64));
            assert_eq!(app.works.resume_request(), req);
            assert!(app.can_rollback_work("A"));
            assert!(app.begin_work_rollback("A", &single_file()).is_none());
            rollback.reviewed_checkpoint = Some(forged);
            assert!(app.begin_work_rollback("A", &rollback).is_none());
            assert!(app.begin_change("A", &Change::Resume(req)).is_some());
            assert!(app.works.resume_request().reviewed_checkpoint.is_none());
        }
    }
}

#[test]
fn rollback_and_explicit_force_keep_the_reviewed_checkpoint_across_a_cas_conflict() {
    let mut app = stopped(2, WorkStatus::Paused);
    let ack = confirm(&mut app);
    let req = app
        .works
        .rollback_request(app.works.rollback_generation(), Some("x"))
        .unwrap();
    assert_eq!(req.reviewed_checkpoint.as_ref(), Some(&ack));
    let sent = app.begin_work_rollback("A", &req).unwrap();
    assert!(app.settle_work_write(&sent));
    apply::rollback(&mut app, Err(conflict("A", "x")));
    let generation = app.works.rollback_generation();
    assert!(app.works.force_request(generation).is_none());
    app.works.arm(generation);
    let mut force = app.works.force_request(generation).unwrap();
    assert_eq!(force.reviewed_checkpoint.take(), Some(ack.clone()));
    assert!(app.begin_work_rollback("A", &force).is_none());
    force.reviewed_checkpoint = Some(ack);
    assert!(app.begin_work_rollback("A", &force).is_some());
}

#[test]
fn a_force_prompt_never_survives_a_changed_checkpoint_or_file_hash() {
    for case in 0..3 {
        let mut app = stopped(3, WorkStatus::Paused);
        let sent = app.begin_work_rollback("A", &single_file()).unwrap();
        app.settle_rollback(&sent, Err(conflict("A", "x")));
        let generation = app.works.rollback_generation();
        app.works.arm(generation);
        let prior = app.works.force_request(generation).unwrap();
        let current = app.works.diff.as_mut().unwrap();
        match case {
            0 => current.checkpoint_sha256 = Some("c".repeat(64)),
            1 => current.files[0].before_sha256 = Some("stale".into()),
            _ => current.files[0].after_sha256 = Some("stale".into()),
        }
        assert!(app.works.force_request(generation).is_none());
        assert!(app.begin_work_rollback("A", &prior).is_none());
    }
}

#[test]
fn a_failed_work_with_a_persisted_partial_rollback_has_a_reviewable_checkpoint_but_cannot_resume() {
    let mut app = stopped(4, WorkStatus::Failed);
    assert!(app.selected_work().unwrap().workspace_fingerprint.is_none());
    assert!(app.selected_work().unwrap().needs_review());
    assert!(!app.can_rollback_work("A"));
    let claim = confirm(&mut app);
    assert!(!app.can_change_work("A", &Change::Resume(app.works.resume_request())));
    let request = app
        .works
        .rollback_request(app.works.rollback_generation(), Some("x"))
        .unwrap();
    assert_eq!(request.reviewed_checkpoint, Some(claim));
    assert!(app.begin_work_rollback("A", &request).is_some());

    let mut app = stopped(4, WorkStatus::Failed);
    confirm(&mut app);
    app.works
        .apply_phase("A", 20, "workspace_review_required".into());
    assert!(app.works.resume_request().reviewed_checkpoint.is_none());
    assert!(app.review_candidate().is_none());
    assert!(!app.can_rollback_work("A"));
}

#[test]
fn review_refuses_failed_work_and_unbound_or_regressed_snapshots() {
    for case in 0..8 {
        let mut app = stopped(
            0,
            if case == 0 {
                WorkStatus::Failed
            } else {
                WorkStatus::Paused
            },
        );
        let diff = app.works.diff.as_mut().unwrap();
        match case {
            0 => {}
            1 => diff.checkpoint_seq = None,
            2 => diff.checkpoint_seq = Some(40),
            3 => diff.checkpoint_seq = Some(41),
            4 => diff.checkpoint_sha256 = None,
            5 => diff.checkpoint_sha256 = Some("1".repeat(63)),
            6 => diff.checkpoint_sha256 = Some("g".repeat(64)),
            _ => diff.work_id = "B".into(),
        }
        assert!(app.review_candidate().is_none());
        assert!(!app.can_rollback_work("A"));
        assert!(!app.can_change_work("A", &Change::Resume(Default::default())));
    }
    let mut app = stopped(0, WorkStatus::Paused);
    let diff = app.works.diff.as_mut().unwrap();
    diff.checkpoint_seq = Some(41);
    diff.checkpoint_sha256 = Some("a".repeat(64));
    assert_eq!(confirm(&mut app).seq, 41);
}

#[test]
fn stale_controls_cannot_restore_review_after_reload_recovery_or_state_change() {
    for case in 0..6 {
        let mut app = stopped(2, WorkStatus::Paused);
        let before = app.works.rollback_generation();
        let ack = confirm(&mut app);
        let mut old = app.works.diff.clone().unwrap();
        old.workspace_review_required = false;
        match case {
            0 => {
                request(&mut app.works, Request::Diff);
                apply::diff(&mut app, Ok(old));
            }
            1 => {
                request(&mut app.works, Request::Detail);
                app.works.detail_loading = false;
            }
            2 => {
                app.conn.phase = ConnPhase::Offline;
                app.works.invalidate_requests();
                app.conn.phase = ConnPhase::Ready;
            }
            3 => {
                app.works.select("B".into());
                app.works.select("A".into());
                apply::diff(&mut app, Ok(old));
            }
            4 => app.works.persisted("A"),
            _ => {
                let mut next = app.selected_work().unwrap().clone();
                next.updated_at_ms += 1;
                next.status = WorkStatus::InterruptedResumable;
                app.works.replace_list(vec![next], false);
            }
        }
        assert!(!app.acknowledge_workspace(before, &ack));
        assert!(app.works.resume_request().reviewed_checkpoint.is_none());
        assert!(!app.can_change_work("A", &Change::Resume(Default::default())));
        assert!(!app.can_rollback_work("A"));
    }
}

#[test]
fn rejected_resume_and_rollback_require_fresh_review_even_on_an_old_diff_response() {
    for rollback in [false, true] {
        for code in ["work_workspace_review_required", "work_checkpoint_changed"] {
            let mut app = stopped(
                if code == "work_checkpoint_changed" {
                    0
                } else {
                    3
                },
                WorkStatus::Paused,
            );
            if code == "work_checkpoint_changed" {
                confirm(&mut app);
            }
            let old = app.works.diff.clone().unwrap();
            let error = ApiError::Api {
                status: 409,
                code: code.into(),
                message: String::new(),
                details: json!({}),
            };
            if rollback {
                let req = app
                    .works
                    .rollback_request(app.works.rollback_generation(), None)
                    .unwrap();
                let sent = app.begin_work_rollback("A", &req).unwrap();
                assert!(app.settle_work_write(&sent));
                apply::rollback(&mut app, Err(error));
            } else {
                let resume = Change::Resume(app.works.resume_request());
                let sent = app.begin_change("A", &resume).unwrap();
                app.settle_change(&sent, Err(error));
            }
            assert!(app.works.diff.is_none() && app.works.diff_error.is_some());
            apply::diff(&mut app, Ok(old));
            assert!(!app.can_rollback_work("A"));
            assert!(!app.can_change_work("A", &Change::Resume(Default::default())));
            confirm(&mut app);
            assert!(app.can_rollback_work("A"));
        }
    }
}

#[test]
fn legacy_payloads_stay_readable_and_do_not_opt_in_to_review_or_drift() {
    let diff: WorkDiffSummary = serde_json::from_value(json!({
        "work_id":"A", "files":[], "total_additions":0, "total_deletions":0
    }))
    .unwrap();
    assert!(diff.checkpoint_sha256.is_none() && !diff.workspace_review_required);
    let resume: ResumeWorkRequest = serde_json::from_value(json!({})).unwrap();
    let rollback: RollbackWorkRequest = serde_json::from_value(json!({})).unwrap();
    assert!(!resume.allow_workspace_drift);
    for body in [
        serde_json::to_value(resume).unwrap(),
        serde_json::to_value(rollback).unwrap(),
    ] {
        assert!(body.get("reviewed_checkpoint").is_none());
    }
}

#[test]
fn review_waits_for_fresh_detail_and_diff_after_a_persisted_event() {
    use crate::api::dto::WorkDetailResponse;
    let mut app = stopped(1, WorkStatus::Paused);
    let old = app.works.diff.clone().unwrap();
    let work = app.selected_work().unwrap().clone();
    confirm(&mut app);
    let prior = request(&mut app.works, Request::Diff);
    app.works.persisted("A");
    assert!(!prior.current(&app));
    assert!(app.review_candidate().is_none());
    request(&mut app.works, Request::Detail);
    apply::work_detail(&mut app, Err(ApiError::Decode("bad row".into())));
    apply::diff(&mut app, Ok(old));
    assert!(app.review_candidate().is_none());
    request(&mut app.works, Request::Detail);
    apply::work_detail(
        &mut app,
        Ok(WorkDetailResponse {
            work,
            pending_approvals: vec![],
            independent_workflow: None,
            context_stats: None,
        }),
    );
    confirm(&mut app);
    app.works.persisted("A");
    assert!(app.review_candidate().is_none());
    assert!(!app.can_rollback_work("A"));
}

#[test]
fn cancellation_may_leave_a_partial_workspace_paused_for_review() {
    let mut app = selected();
    let sent = app.begin_change("A", &Change::Cancel).unwrap();
    let mut work = row("A", 22);
    work.status = WorkStatus::Paused;
    work.phase = "workspace_review_required".into();
    app.settle_change(&sent, Ok(WorkResponse { work }));
    assert!(app.selected_work().unwrap().needs_review());
    assert!(
        app.toasts
            .iter()
            .all(|toast| toast.kind != ToastKind::Error)
    );
}
