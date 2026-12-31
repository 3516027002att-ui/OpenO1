use super::safety::{outcome, paused};
use super::{conflict, row, single_file};
use crate::api::ApiError;
use crate::api::dto::{WorkDiffFileKind, WorkRollbackOutcome, WorkStatus};
use crate::app::work::writes::Change;
use crate::app::{ConnPhase, ToastKind, apply};
use serde_json::json;

fn failed(work_id: &str, receipt: &WorkRollbackOutcome) -> ApiError {
    ApiError::Api {
        status: 500,
        code: "work_rollback_bookkeeping_failed".into(),
        message: String::new(),
        details: json!({"work_id":work_id, "outcome":receipt}),
    }
}

fn partial(saved: bool) -> ApiError {
    ApiError::Api {
        status: 500,
        code: "work_rollback_partial".into(),
        message: String::new(),
        details: json!({"work_id":"A", "bookkeeping_saved":saved,
            "partial":{"work_id":"A","restored_files":["x"],"deleted_files":[],
                "forced_conflicts":[], "reason":"conflict", "failed_path":"y"}}),
    }
}

#[test]
fn partial_writes_require_a_fresh_review_and_only_a_saved_receipt_can_unlock_the_same_checkpoint() {
    for saved in [true, false] {
        for reason in ["conflict", "io", "fingerprint"] {
            let mut app = paused();
            let mut diff = app.works.diff.clone().unwrap();
            diff.checkpoint_sha256 = Some("a".repeat(64));
            diff.workspace_review_required = true;
            apply::diff(&mut app, Ok(diff.clone()));
            let generation = app.works.rollback_generation();
            let shown = app.review_candidate().unwrap();
            assert!(app.acknowledge_workspace(generation, &shown));
            let request = app.works.rollback_request(generation, None).unwrap();
            let sent = app.begin_work_rollback("A", &request).unwrap();
            let mut error = partial(saved);
            if let ApiError::Api { details, .. } = &mut error {
                details["partial"]["reason"] = json!(reason);
                // A final check can stop on a path which was already written.
                details["partial"]["failed_path"] = match reason {
                    "fingerprint" => json!(null),
                    "io" => json!("x"),
                    _ => json!("y"),
                };
            }
            assert!(!error.is_retryable());
            app.settle_rollback(&sent, Err(error));
            assert!(!app.work_busy("A"));
            assert!(app.works.diff.is_none() && app.works.last_rollback.is_none());
            assert!(app.works.resume_request().reviewed_checkpoint.is_none());
            assert!(!app.acknowledge_workspace(generation, &shown));
            let work = app.selected_work().unwrap();
            let notice = app.works.rollback_notices(work).next().unwrap();
            assert!(notice.outcome.is_none() && !notice.uncertain());
            let receipt = notice.partial().unwrap();
            assert_eq!(receipt.bookkeeping_saved, saved);
            assert_eq!(receipt.partial.restored_files, ["x"]);
            assert_eq!(receipt.unconfirmed, ["y"]);
            assert!(app.toasts.iter().all(|t| t.kind != ToastKind::Success));
            diff.workspace_review_required = false;
            let mut changed = diff.clone();
            changed.checkpoint_sha256 = Some("c".repeat(64));
            apply::diff(&mut app, Ok(changed));
            assert!(app.review_candidate().is_none());
            assert!(!app.can_rollback_work("A"));
            apply::diff(&mut app, Ok(diff));
            app.works
                .verify_uncertain_rollback(app.works.rollback_generation(), "A");
            assert!(!app.can_rollback_work("A"));
            let fresh = app.works.rollback_generation();
            assert!(app.acknowledge_workspace(fresh, &shown));
            assert!(!app.work_busy("A"));
            assert_eq!(app.can_rollback_work("A"), saved);
            if saved {
                let next = app.works.rollback_request(fresh, Some("y")).unwrap();
                let write = app.begin_work_rollback("A", &next).unwrap();
                assert_ne!(sent.key, write.key);
            } else {
                assert!(app.works.rollback_request(fresh, Some("y")).is_none());
                assert!(app.begin_work_rollback("A", &request).is_none());
            }
        }
    }
}

#[test]
fn delayed_force_only_reports_conflicts_actually_overwritten_before_the_stop() {
    for case in [
        "saved",
        "unsaved",
        "missing",
        "altered",
        "extra",
        "duplicate",
        "late_scan",
    ] {
        let mut app = paused();
        let diff = app.works.diff.as_mut().unwrap();
        diff.files[1].kind = WorkDiffFileKind::Created;
        let mut last = diff.files[0].clone();
        last.rel_path = "z".into();
        diff.files.push(last);
        let normal = app
            .works
            .rollback_request(app.works.rollback_generation(), None)
            .unwrap();
        let first = app.begin_work_rollback("A", &normal).unwrap();
        let mut collisions = conflict("A", "x");
        if let ApiError::Api { details, .. } = &mut collisions {
            let mut extra = details["conflicts"][0].clone();
            extra["rel_path"] = json!("z");
            details["conflicts"].as_array_mut().unwrap().push(extra);
        }
        app.settle_rollback(&first, Err(collisions));
        let generation = app.works.rollback_generation();
        app.works.arm(generation);
        let force = app.works.force_request(generation).unwrap();
        let sent = app.begin_work_rollback("A", &force).unwrap();
        let reviewed = force.expected_conflicts.as_ref().unwrap();
        let mut error = partial(case != "unsaved");
        if let ApiError::Api { details, .. } = &mut error {
            let p = &mut details["partial"];
            p["deleted_files"] = json!(["y"]);
            p["failed_path"] = json!("z");
            p["forced_conflicts"] = json!([reviewed[0]]);
            match case {
                "missing" => p["forced_conflicts"] = json!([]),
                "altered" => p["forced_conflicts"][0]["actual_current_sha256"] = json!("other"),
                "extra" => p["forced_conflicts"] = json!(reviewed),
                "duplicate" => p["forced_conflicts"] = json!([reviewed[0], reviewed[0]]),
                "late_scan" => {
                    p["failed_path"] = json!(null);
                    p["reason"] = json!("fingerprint");
                }
                _ => {}
            }
        }
        if case == "unsaved" {
            app.conn.stream_generation += 1;
            app.works.invalidate_requests();
        } else {
            app.works.select("B".into());
            app.works.select("A".into());
        }
        assert!(app.work_busy("A"));
        app.settle_rollback(&sent, Err(error.clone()));
        app.settle_rollback(&sent, Err(error));
        assert!(!app.work_busy("A"));
        assert!(app.works.force_request(generation).is_none());
        assert!(app.works.conflict.is_none() && app.works.last_rollback.is_none());
        let work = app.selected_work().unwrap();
        assert_eq!(app.works.rollback_notices(work).count(), 1);
        let notice = app.works.rollback_notices(work).next().unwrap();
        assert!(notice.outcome.is_none() && !notice.uncertain());
        if matches!(case, "saved" | "unsaved") {
            let receipt = notice.partial().unwrap();
            assert_eq!(receipt.partial.deleted_files, ["y"]);
            assert_eq!(receipt.partial.forced_conflicts, reviewed[..1]);
            assert_eq!(receipt.unconfirmed, ["z"]);
        } else {
            assert!(notice.partial().is_none(), "{case}");
        }
    }
}

#[test]
fn damaged_partial_receipts_never_authorize_another_write_or_claim_unverified_paths() {
    for (field, value) in [
        ("outer", json!("B")),
        ("work_id", json!("B")),
        ("bookkeeping_saved", json!("yes")),
        ("reason", json!("unknown")),
        ("reason", json!("fingerprint")),
        ("failed_path", json!(null)),
        ("failed_path", json!("other")),
        ("restored_files", json!(["x", "x"])),
        ("restored_files", json!([])),
        ("restored_files", json!(["x", "other"])),
        ("deleted_files", json!(["x"])),
        ("deleted_files", json!(["y"])),
        ("new_workspace_fingerprint", json!("fake")),
        ("skipped_already_clean", json!(["y"])),
    ] {
        let mut app = paused();
        let mut diff = app.works.diff.clone().unwrap();
        let request = app
            .works
            .rollback_request(app.works.rollback_generation(), None)
            .unwrap();
        let sent = app.begin_work_rollback("A", &request).unwrap();
        let mut error = partial(true);
        if let ApiError::Api { details, .. } = &mut error {
            match field {
                "outer" => details["work_id"] = value,
                "bookkeeping_saved" => details[field] = value,
                _ => details["partial"][field] = value,
            }
        }
        app.settle_rollback(&sent, Err(error));
        let work = app.selected_work().unwrap();
        let notice = app.works.rollback_notices(work).next().unwrap();
        assert!(!notice.uncertain() && notice.partial().is_none(), "{field}");
        assert_eq!(notice.paths.len(), 2);
        assert!(notice.paths.contains("x") && notice.paths.contains("y"));
        diff.checkpoint_sha256 = Some("f".repeat(64));
        apply::diff(&mut app, Ok(diff));
        app.works
            .verify_uncertain_rollback(app.works.rollback_generation(), "A");
        let shown = app.review_candidate().unwrap();
        assert!(app.acknowledge_workspace(app.works.rollback_generation(), &shown));
        assert!(!app.can_rollback_work("A"));
    }
}

#[test]
fn a_partial_receipt_cannot_lock_a_different_project_or_chat_with_the_same_work_id() {
    let mut app = paused();
    let own = app.selected_work().unwrap().clone();
    let original = app.works.diff.clone().unwrap();
    let request = app
        .works
        .rollback_request(app.works.rollback_generation(), None)
        .unwrap();
    let sent = app.begin_work_rollback("A", &request).unwrap();
    app.works.clear_for_chat();
    app.nav.work_scope_project_only = true;
    app.nav.work_project_id = Some("other".into());
    app.chat.chat_id = None;
    app.works.select("A".into());
    let mut other = own.clone();
    other.project_id = Some("other".into());
    other.parent_chat_id = None;
    app.upsert_work(other.clone());
    apply::diff(&mut app, Ok(original.clone()));
    let generation = app.works.rollback_generation();
    app.settle_rollback(&sent, Err(partial(false)));
    assert_eq!(app.works.rollback_generation(), generation);
    assert_eq!(app.works.diff.as_ref(), Some(&original));
    assert!(app.works.rollback_notices(&other).next().is_none());
    assert!(
        app.works
            .rollback_notices(&own)
            .next()
            .unwrap()
            .partial()
            .is_some()
    );
    assert!(!app.works.review_required(&other));
    assert!(app.works.rollback_request(generation, None).is_some());
    assert!(app.toasts.is_empty());
}

#[test]
fn delayed_receipt_never_replaces_a_different_projects_review_or_diff() {
    let mut app = paused();
    let mut own = app.selected_work().unwrap().clone();
    own.project_id = Some("one".to_owned());
    own.parent_chat_id = None;
    own.updated_at_ms += 1;
    app.chat.chat_id = None;
    app.nav.work_scope_project_only = true;
    app.nav.work_project_id.clone_from(&own.project_id);
    app.upsert_work(own.clone());
    let old = app.works.diff.clone().unwrap();
    let sent = app.begin_work_rollback("A", &single_file()).unwrap();
    app.works.clear_for_chat();
    app.nav.work_project_id = Some("two".into());
    app.works.select("B".into());
    let mut other = row("B", 22);
    other.parent_chat_id = None;
    other.project_id.clone_from(&app.nav.work_project_id);
    other.status = WorkStatus::Paused;
    other.phase = "workspace_review_required".into();
    app.upsert_work(other.clone());
    let mut current = old.clone();
    current.work_id = "B".into();
    current.checkpoint_sha256 = Some("e".repeat(64));
    apply::diff(&mut app, Ok(current.clone()));
    let generation = app.works.rollback_generation();
    assert!(app.acknowledge_workspace(generation, &app.review_candidate().unwrap()));
    app.settle_rollback(&sent, Err(failed("A", &outcome())));
    assert_eq!(app.works.rollback_generation(), generation);
    assert_eq!(app.works.diff.as_ref(), Some(&current));
    assert!(app.works.acknowledged(&other));
    assert!(app.works.rollback_notices(&other).next().is_none());
    assert!(app.toasts.is_empty());
    assert!(app.can_rollback_work("B"));
    app.works.clear_for_chat();
    app.nav.work_project_id = Some("one".into());
    app.works.select("A".into());
    app.upsert_work(own.clone());
    let notice = app.works.rollback_notices(&own).next().unwrap();
    assert_eq!(notice.outcome.as_ref(), Some(&outcome()));
    assert!(notice.message().contains("记录保存失败"));
    apply::diff(&mut app, Ok(old));
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
    let generation = app.works.rollback_generation();
    assert!(app.works.rollback_request(generation, None).is_none());
    assert!(app.works.rollback_request(generation, Some("x")).is_none());
    let independent = app.works.rollback_request(generation, Some("y")).unwrap();
    assert!(app.begin_work_rollback("A", &independent).is_some());
}

#[test]
fn old_selection_and_disconnected_force_keep_the_exact_actions_and_cannot_replay() {
    for disconnect in [true, false] {
        let mut app = paused();
        let diff = app.works.diff.as_mut().unwrap();
        diff.files[1].kind = WorkDiffFileKind::Created;
        let mut z = diff.files[0].clone();
        z.rel_path = "z".into();
        diff.files.push(z);
        let old = diff.clone();
        let normal = app
            .works
            .rollback_request(app.works.rollback_generation(), None)
            .unwrap();
        let first = app.begin_work_rollback("A", &normal).unwrap();
        app.settle_rollback(&first, Err(conflict("A", "x")));
        let generation = app.works.rollback_generation();
        app.works.arm(generation);
        let force = app.works.force_request(generation).unwrap();
        let sent = app.begin_work_rollback("A", &force).unwrap();
        let mut actual = outcome();
        actual.forced_conflicts = force.expected_conflicts.clone().unwrap();
        actual.deleted_files.push("y".into());
        actual.skipped_already_clean.push("z".into());
        if disconnect {
            app.conn.phase = ConnPhase::Offline;
            app.conn.stream_generation += 1;
            app.works.invalidate_requests();
            app.conn.phase = ConnPhase::Ready;
        } else {
            app.works.select("B".into());
            app.works.select("A".into());
        }
        assert!(app.work_busy("A"));
        assert!(app.begin_change("A", &Change::Cancel).is_none());
        assert!(app.begin_work_rollback("A", &normal).is_none());
        app.settle_rollback(&sent, Err(failed("A", &actual)));
        app.settle_rollback(&sent, Err(failed("A", &actual)));
        assert!(!app.work_busy("A"));
        assert!(app.works.diff.is_none() && app.works.conflict.is_none());
        assert!(app.works.last_rollback.is_none());
        assert!(app.toasts.iter().all(|t| t.kind != ToastKind::Success));
        let work = app.selected_work().unwrap().clone();
        assert_eq!(app.works.rollback_notices(&work).count(), 1);
        let notice = app.works.rollback_notices(&work).next().unwrap();
        assert_eq!(notice.outcome.as_ref(), Some(&actual));
        assert!(!notice.uncertain());
        app.works.invalidate_requests();
        app.works.replace_list(vec![work.clone()], true);
        apply::diff(&mut app, Ok(old.clone()));
        app.works
            .verify_uncertain_rollback(app.works.rollback_generation(), "A");
        assert_eq!(app.works.rollback_notices(&work).count(), 1);
        assert!(!app.can_rollback_work("A"));
        assert!(app.begin_work_rollback("A", &normal).is_none());
        assert!(app.begin_work_rollback("A", &force).is_none());
        assert!(app.works.force_request(generation).is_none());
        let mut next = old;
        next.checkpoint_seq = Some(43);
        apply::diff(&mut app, Ok(next));
        assert!(!app.can_rollback_work("A"));
        let mut refreshed = work;
        refreshed.checkpoint_seq = 43;
        apply::work_detail(
            &mut app,
            Ok(crate::api::dto::WorkDetailResponse {
                work: refreshed,
                pending_approvals: Vec::new(),
                independent_workflow: None,
                context_stats: None,
            }),
        );
        assert!(app.can_rollback_work("A"));
    }
}

#[test]
fn damaged_bookkeeping_receipts_show_only_the_submitted_paths_and_stay_blocked() {
    for case in 0..6 {
        let mut app = paused();
        let old = app.works.diff.clone().unwrap();
        let sent = app.begin_work_rollback("A", &single_file()).unwrap();
        let mut receipt = outcome();
        match case {
            1 => receipt.work_id = "B".into(),
            2 => receipt.new_workspace_fingerprint = " ".into(),
            3 => receipt.restored_files.push("other".into()),
            4 => receipt.skipped_already_clean.push("x".into()),
            _ => {}
        }
        let mut failure = failed(if case == 0 { "B" } else { "A" }, &receipt);
        if case == 5
            && let ApiError::Api { details, .. } = &mut failure
        {
            *details = json!({});
        }
        app.settle_rollback(&sent, Err(failure));
        let work = app.selected_work().unwrap();
        let notice = app.works.rollback_notices(work).next().unwrap();
        assert!(notice.outcome.is_none() && notice.paths.contains("x"));
        assert!(notice.message().contains("文件可能已改变"));
        apply::diff(&mut app, Ok(old));
        app.works
            .verify_uncertain_rollback(app.works.rollback_generation(), "A");
        assert!(app.begin_work_rollback("A", &single_file()).is_none());
    }
}

#[test]
fn missing_rollback_receipt_never_authorizes_replay() {
    let mut app = paused();
    let sent = app.begin_work_rollback("A", &single_file()).unwrap();
    let error = ApiError::Api {
        status: 500,
        code: "work_rollback_outcome_unknown".into(),
        message: String::new(),
        details: json!(null),
    };
    assert!(!error.is_retryable());
    app.settle_rollback(&sent, Err(error));
    let work = app.selected_work().unwrap();
    let notice = app.works.rollback_notices(work).next().unwrap();
    assert!(notice.uncertain() && notice.paths.contains("x"));
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
}

#[test]
fn a_late_rollback_invalidates_only_the_recovery_group_that_predates_it() {
    use crate::app::recovery::{Recovery, Snapshots, Status};

    for error in [
        ApiError::Transport("timeout".into()),
        ApiError::Http {
            status: 502,
            body: String::new(),
        },
        failed("A", &outcome()),
    ] {
        let mut app = paused();
        app.chat.chat_id = None;
        let work = app.selected_work().unwrap().clone();
        let original = app.works.diff.clone().unwrap();
        let sent = app.begin_work_rollback("A", &single_file()).unwrap();
        app.conn.phase = ConnPhase::Connecting;
        app.conn.resync_pending = Some(51);
        let old = Recovery::begin(&mut app, 0..0).unwrap();
        let selection = app.works.selection_generation();
        let old_generation = app.works.rollback_generation();
        assert_eq!(old.status(&app), Status::Current);

        // The recovery worker has already fetched the historical Diff.
        app.settle_rollback(&sent, Err(error.clone()));
        assert_eq!(app.works.selection_generation(), selection);
        assert_eq!(old.status(&app), Status::SelectionChanged);
        assert!(app.works.diff.is_none() && app.toasts.is_empty());
        assert!(Recovery::begin(&mut app, 0..0).is_none());

        // The adapter clears the in-flight marker on SelectionChanged.
        app.conn.resync_in_flight = false;
        let fresh = Recovery::begin(&mut app, 0..0).unwrap();
        app.settle_rollback(&sent, Err(error));
        assert_eq!(old.status(&app), Status::Retired);
        assert_eq!(fresh.status(&app), Status::Current);
        fresh.commit(&mut app, Snapshots::work_only(work.clone(), original));
        app.conn.phase = ConnPhase::Ready;
        assert_eq!(app.conn.applied_seq, 51);
        assert!(Recovery::begin(&mut app, 0..0).is_none());
        assert!(app.works.refresh.deadline().is_none() && !app.works.refresh.diff_due());
        assert_eq!(app.works.rollback_notices(&work).count(), 1);
        app.works.verify_uncertain_rollback(old_generation, "A");
        assert!(app.begin_work_rollback("A", &single_file()).is_none());
        assert!(app.toasts.is_empty());
    }
}

#[test]
fn an_unknown_rollback_reads_the_unchanged_work_and_diff_once_before_verification() {
    use crate::api::dto::WorksResponse;
    use crate::app::work::Request;

    for error in [
        ApiError::Transport("timeout".into()),
        ApiError::Http {
            status: 408,
            body: String::new(),
        },
        ApiError::Http {
            status: 503,
            body: String::new(),
        },
        ApiError::Api {
            status: 500,
            code: "work_rollback_outcome_unknown".into(),
            message: String::new(),
            details: json!(null),
        },
    ] {
        for read_ok in [true, false] {
            let mut app = paused();
            let work = app.selected_work().unwrap().clone();
            let original = app.works.diff.clone().unwrap();
            let sent = app.begin_work_rollback("A", &single_file()).unwrap();
            app.settle_rollback(&sent, Err(error.clone()));
            app.settle_rollback(&sent, Err(error.clone()));
            assert_eq!(app.toasts.len(), 1);
            assert_eq!(app.works.rollback_notices(&work).count(), 1);
            assert!(app.works.refresh.deadline().is_some() && !app.works.refresh.diff_due());
            assert!(app.works.diff.is_none() && !app.work_busy("A"));
            let before_read = app.works.rollback_generation();
            app.works.verify_uncertain_rollback(before_read, "A");

            let list = super::request(&mut app.works, Request::List);
            list.apply(
                &mut app,
                Ok(WorksResponse {
                    works: vec![work.clone()],
                }),
                apply::works,
            )
            .unwrap();
            assert!(app.works.refresh.diff_due());
            let diff = super::request(&mut app.works, Request::Diff);
            assert!(!app.works.refresh.diff_due());
            let result = if read_ok {
                Ok(original)
            } else {
                Err(ApiError::Transport("diff unavailable".into()))
            };
            diff.apply(&mut app, result, apply::diff).unwrap();
            assert!(app.works.refresh.deadline().is_none() && !app.works.refresh.diff_due());
            app.works.verify_uncertain_rollback(before_read, "A");
            assert_eq!(app.works.rollback_notices(&work).count(), 1);
            assert!(app.begin_work_rollback("A", &single_file()).is_none());
            let shown = app.works.rollback_generation();
            app.works.verify_uncertain_rollback(shown, "A");
            assert!(!app.work_busy("A"));
            assert_eq!(
                app.works.rollback_notices(&work).count(),
                usize::from(!read_ok)
            );
            assert_eq!(
                app.begin_work_rollback("A", &single_file()).is_some(),
                read_ok
            );
        }
    }
}

#[test]
fn ambiguous_write_requires_verification_after_refresh_without_releasing_bookkeeping_failures() {
    let mut app = paused();
    let original = app.works.diff.clone().unwrap();
    let sent = app.begin_work_rollback("A", &single_file()).unwrap();
    app.settle_rollback(&sent, Err(failed("A", &outcome())));
    apply::diff(&mut app, Ok(original.clone()));
    let req = app
        .works
        .rollback_request(app.works.rollback_generation(), Some("y"))
        .unwrap();
    let next = app.begin_work_rollback("A", &req).unwrap();
    app.settle_rollback(&next, Err(ApiError::Transport("timeout".into())));
    let generation = app.works.rollback_generation();
    app.works.verify_uncertain_rollback(generation, "A");
    apply::diff(&mut app, Ok(original));
    app.works.verify_uncertain_rollback(generation, "A");
    assert!(!app.can_rollback_work("A"));
    let generation = app.works.rollback_generation();
    app.works.verify_uncertain_rollback(generation, "A");
    assert!(app.begin_work_rollback("A", &single_file()).is_none());
    assert!(app.begin_work_rollback("A", &req).is_some());
}
