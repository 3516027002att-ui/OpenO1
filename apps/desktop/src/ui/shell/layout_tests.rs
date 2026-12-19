//! Exercise real Rune layout and hit testing without App, network, global shortcuts or a GPU.

use rune::{Env, KeyEvent, Mods, Runtime, TextEdit};

use super::*;
use crate::api::dto::{ModelBinding, WorkDiffFile, WorkDiffFileKind, WorkDiffSummary, WorkStatus};
use crate::app::{RightTab, state::AttachmentDraft};
use crate::ui::scenes;

// Debug Rune frame recursion needs more stack than a default Windows test worker.
fn headless(test: fn()) {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap_or_else(|err| std::panic::resume_unwind(err));
}

fn settle(rt: &mut Runtime<Root>) {
    rt.frame(1.0 / 60.0);
    rt.settle_all();
    rt.frame(1.0 / 60.0);
}

fn key(rt: &mut Runtime<Root>, key: Key) {
    let ctrl = matches!(key, Key::Command(_));
    rt.key(KeyEvent {
        key,
        mods: Mods {
            ctrl,
            cmd: ctrl,
            ..Mods::default()
        },
    });
    settle(rt);
}

fn rect(rt: &Runtime<Root>, name: &str) -> [f32; 4] {
    rt.presented(name)
        .unwrap_or_else(|| panic!("missing {name} at {:?}", rt.viewport()))
        .0
}

fn inside(rt: &Runtime<Root>, name: &str, parent: &str) {
    let [x, y, w, h] = rect(rt, name);
    let [px, py, pw, ph] = rect(rt, parent);
    assert!(
        w > 0.0
            && h > 0.0
            && x >= px - 0.5
            && y >= py - 0.5
            && x + w <= px + pw + 0.5
            && y + h <= py + ph + 0.5,
        "{name} {:?} outside {parent} {:?} at {:?}",
        [x, y, w, h],
        [px, py, pw, ph],
        rt.viewport()
    );
}

fn reachable(rt: &Runtime<Root>, name: &str) {
    inside(rt, name, "root");
    let [x, y, w, h] = rect(rt, name);
    let hit = rt
        .element_at_with(
            x + w / 2.0,
            y + h / 2.0,
            rune::Pick::new().interactive(true),
        )
        .unwrap_or_else(|| panic!("no live hit for {name} at {:?}", rt.viewport()));
    assert!(
        hit.path().split('/').any(|part| part == name),
        "{name} covered by {}",
        hit.path()
    );
}

fn check_chat(rt: &Runtime<Root>, action: &str) {
    let [x, _, w, _] = rect(rt, "stage");
    assert!(w >= tokens::STAGE_MIN_W - 0.5, "stage width {w}");
    assert!((x + w - rect(rt, "compress")[0]).abs() < 0.5);
    for control in [
        "composer-input",
        "composer-model",
        "composer-effort",
        "composer-tier",
        action,
    ] {
        inside(rt, control, "composer");
    }
    for control in ["composer-input", action, "stage-panel", "estop-button"] {
        reachable(rt, control);
    }
    let warnings = rt.overflow_warnings();
    assert!(warnings.is_empty(), "{:?} at {:?}", warnings, rt.viewport());
}

#[test]
fn both_breakpoints_and_four_point_gap_fit_at_each_dpi() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.ui.composer = TextEdit::new("保留草稿");
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        settle(&mut rt);
        rt.click("composer-input");
        for scale in [1.0, 1.5, 2.0] {
            for width in [
                1040.0, 1099.0, 1100.0, 1179.0, 1180.0, 1183.0, 1184.0, 1280.0,
            ] {
                rt.set_viewport((width, 680.0), scale);
                settle(&mut rt);
                check_chat(&rt, "composer-send");
                assert_eq!(rt.presented_focus_key(), Some("composer-input"));
                assert_eq!(rt.state.ui.composer.text, "保留草稿");
                let strip = rect(&rt, "compress");
                assert_eq!(
                    strip[2],
                    if width < 1180.0 {
                        tokens::COMPRESS_ICON_W
                    } else {
                        tokens::COMPRESS_W
                    }
                );
                inside(&rt, "compress-collapse", "compress");
                inside(&rt, "sidebar-footer", "sidebar");
                if width < 1100.0 {
                    assert!(rt.presented("right-tabs").is_none());
                    assert!((strip[0] + strip[2] - width).abs() < 0.5);
                } else {
                    inside(&rt, "right", "panes");
                    for name in ["right-work", "right-diff", "right-approvals"] {
                        inside(&rt, name, "right");
                    }
                }
            }
        }
        rt.set_viewport(tokens::WINDOW_MIN, 1.5);
        settle(&mut rt);
        reachable(&rt, "outline-node_preview_0005");
        rt.click("outline-node_preview_0005");
        assert_eq!(
            rt.state.app.chat.scroll_to_node.as_deref(),
            Some("node_preview_0005")
        );
    });
}

#[test]
fn drawer_keyboard_pointer_and_resizing_preserve_preferences_and_draft() {
    headless(|| {
        let mut root = Root::new();
        scenes::chat_long(&mut root);
        root.ui.composer = TextEdit::new("未发送");
        root.app.prefs.right_collapsed = true;
        root.app.works.select("work_preview".into());
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.5));
        settle(&mut rt);
        // Interrupt an opening drawer at 100 ms. Never dispatch emergency stop.
        rt.click("stage-panel");
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
            reachable(&rt, "estop-button");
            reachable(&rt, "composer-stop");
        }
        key(&mut rt, Key::Escape);
        assert!(rt.presented("right-drawer").is_none());
        check_chat(&rt, "composer-stop");
        rt.click("stage-panel");
        settle(&mut rt);
        check_chat(&rt, "composer-stop");
        inside(&rt, "right-drawer", "panes");
        let [x, _, w, _] = rect(&rt, "compress");
        assert!((x + w - rect(&rt, "right-drawer")[0]).abs() < 0.5);
        assert!(rt.presented("sidebar-footer").is_none());
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        rt.click("right-approvals");
        settle(&mut rt);
        // Role queries include anonymous nodes, but Rune's presented()
        // selector requires an authored key even for a full inspection path.
        for (name, action) in [
            ("批准", "approve"),
            ("本会话批准", "approve-session"),
            ("拒绝", "deny"),
            ("中止", "abort"),
        ] {
            let buttons = rt.find_all_by_role("button", name);
            assert_eq!(buttons.len(), 1, "{name}");
            let button = &buttons[0];
            let selector = format!("approval-apr_preview-{action}");
            assert_eq!(button.key.as_deref(), Some(selector.as_str()));
            assert!(button.focusable && !button.disabled && !button.inert, "{name}");
            inside(&rt, &selector, "right-drawer");
            inside(&rt, &selector, "approvals-tab");
            let [x, y, w, h] = button.rect;
            let hit = rt
                .element_at_with(
                    x + w / 2.0,
                    y + h / 2.0,
                    rune::Pick::new().interactive(true),
                )
                .unwrap();
            assert_eq!(hit.path(), button.path, "{name}");
        }
        rt.click("drawer-close");
        settle(&mut rt);
        assert!(rt.presented("right-tabs").is_none());
        inside(&rt, "sidebar-footer", "sidebar");
        rt.click("composer-input");
        key(&mut rt, Key::Command('\\'));
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Approvals);
        inside(&rt, "right-approvals", "right-drawer");
        key(&mut rt, Key::Escape);
        assert!(!rt.state.ui.right_drawer_open);
        rt.update(|root, _| root.app.prefs.display.reduce_motion = true);
        settle(&mut rt);
        rt.click("stage-panel");
        // Reduced motion uses only opacity. Its first frame is already in position.
        let [x, _, w, _] = rect(&rt, "right-drawer");
        assert!((x + w - rt.viewport().0).abs() < 0.5);
        key(&mut rt, Key::Escape);
        rt.click("compress-collapse");
        settle(&mut rt);
        assert!(rt.presented("compress-lines").is_none());
        rt.set_viewport(tokens::WINDOW_SIZE, 2.0);
        settle(&mut rt);
        assert!(rt.presented("right-tabs").is_none());
        assert!(rt.presented("compress-lines").is_none());
        key(&mut rt, Key::Command('\\'));
        inside(&rt, "right-tabs", "right");
        key(&mut rt, Key::Command('b'));
        assert!(rt.state.app.prefs.sidebar_collapsed);
        rt.click("chrome-sidebar");
        rt.click("stage-navigation");
        settle(&mut rt);
        check_chat(&rt, "composer-stop");
        assert_eq!(rt.state.app.works.selected.as_deref(), Some("work_preview"));
        assert_eq!(rt.state.ui.composer.text, "未发送");
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        assert!(!rt.state.app.prefs.compress_collapsed);
    });
}

#[test]
fn long_identifiers_and_scrollable_drafts_keep_controls_reachable_at_ui_zoom() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        let preview = root.app.preview.as_mut().unwrap();
        let mut chat = preview.chats[0].clone();
        for i in 0..40 {
            chat.id = format!("extra-{i}");
            preview.chats.push(chat.clone());
        }
        preview.title = "超长会话名".repeat(80);
        root.app.chat.branch_id = Some("branch".repeat(60));
        root.app.lease = DesktopLeaseState::Held {
            lease_id: "lease".into(),
            holder_work_id: "work".repeat(80),
            holder_worker_id: None,
            approval_id: None,
            acquired_at_ms: 0,
            expires_at_ms: 1,
        };
        root.app.models.bindings.push(ModelBinding {
            role: "chat".into(),
            provider_id: "test".into(),
            model_id: "model".repeat(80),
            reasoning_effort: None,
            temperature_bps: None,
            max_output_tokens: None,
            updated_at_ms: 0,
        });
        root.ui.composer = TextEdit::new("多行草稿\n".repeat(12));
        root.app.composer.error = Some("error".repeat(300));
        root.app.composer.attachments = (0..20)
            .map(|draft_id| AttachmentDraft {
                draft_id,
                artifact_id: None,
                name: format!("{}.txt", "attachment".repeat(36)),
                mime: "text/plain".into(),
                byte_len: 24,
                width: None,
                height: None,
                uploading: false,
                error: None,
            })
            .collect();
        // 1375 x 850 window points become 1100 x 680 layout points.
        let mut rt = Runtime::new(
            root,
            |root, cx| {
                cx.zoom(1.25);
                view(root, cx)
            },
            (1375.0, 850.0),
            Env::new(false, 1.5),
        );
        settle(&mut rt);
        assert_eq!(rt.viewport(), (1100.0, 680.0));
        check_chat(&rt, "composer-send");
        for name in ["composer-extras", "sidebar-scroll", "composer-error"] {
            assert!(
                rt.scroll_max_f64(name).unwrap().1 > 0.0,
                "no scroll range on {name}"
            );
            rt.update(|_, tx| tx.scroll_to_bottom_instant(name));
        }
        settle(&mut rt);
        inside(&rt, "composer-att-19", "composer-extras");
        inside(&rt, "chat-extra-39", "sidebar-scroll");
        inside(&rt, "sidebar-footer", "sidebar");
        check_chat(&rt, "composer-send");
    });
}

#[test]
fn diff_paths_lines_and_rollback_fit_docked_and_in_drawer() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        // A detached fixture with no client. Only inspect the rollback button.
        let mut work = root.app.preview.take().unwrap().works.remove(0);
        work.status = WorkStatus::Completed;
        root.app.conn.phase = ConnPhase::Ready;
        root.app.works.select(work.id.clone());
        root.app.nav.right_tab = RightTab::Diff;
        root.app.works.diff = Some(WorkDiffSummary {
            work_id: work.id.clone(),
            checkpoint_seq: Some(3),
            checkpoint_sha256: None,
            workspace_review_required: false,
            files: vec![WorkDiffFile {
                rel_path: format!("lib/{}.rs", "module".repeat(32)),
                kind: WorkDiffFileKind::Modified,
                rollback_eligible: true,
                before_artifact_id: Some("before".into()),
                after_artifact_id: Some("after".into()),
                before_sha256: Some("b".repeat(64)),
                after_sha256: Some("a".repeat(64)),
                additions: 1,
                deletions: 1,
                is_binary: false,
                unified_diff: format!("@@ -1 +1 @@\n-old\n+{}", "line".repeat(180)),
            }],
            total_additions: 1,
            total_deletions: 1,
        });
        root.app.works.list.push(work);
        root.ui.right_drawer_open = true;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 2.0));
        for (width, pane) in [(1040.0, "right-drawer"), (1100.0, "right")] {
            rt.set_viewport((width, 680.0), 2.0);
            settle(&mut rt);
            let warnings = rt.overflow_warnings();
            assert!(warnings.is_empty(), "{warnings:?}");
            inside(&rt, "diff-summary", pane);
            inside(&rt, "diff-file-path", pane);
            inside(&rt, "diff-file-counts", pane);
            inside(&rt, "diff-file-rollback", pane);
            assert!(rect(&rt, "diff-file-path")[3] > 30.0);
            assert!(rect(&rt, "diff-body")[3] > 100.0);
            reachable(&rt, "diff-file-rollback");
            reachable(&rt, "estop-button");
            rt.update(|root, tx| {
                let mut diff = root.app.works.diff.take().unwrap();
                diff.workspace_review_required = true;
                diff.checkpoint_sha256 = Some("b".repeat(64));
                crate::app::apply::diff(&mut root.app, Ok(diff));
                tx.instant();
            });
            settle(&mut rt);
            assert!(rt.presented("diff-file-rollback").is_none());
            inside(&rt, "work-review-digest", pane);
            inside(&rt, "acknowledge-work-review", pane);
            reachable(&rt, "acknowledge-work-review");
            assert!(rt.overflow_warnings().is_empty(), "{:?}", rt.overflow_warnings());
            rt.click("acknowledge-work-review");
            settle(&mut rt);
            assert!(rt.presented("acknowledge-work-review").is_none());
            reachable(&rt, "diff-file-rollback");
            assert!(rt.state.app.works.resume_request().reviewed_checkpoint.is_some());
        }
    });
}
