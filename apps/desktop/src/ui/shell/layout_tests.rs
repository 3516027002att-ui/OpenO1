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
    reachable_in(rt, name, name);
}

fn reachable_in(rt: &Runtime<Root>, name: &str, viewport: &str) {
    inside(rt, viewport, "root");
    let [x, y, w, h] = rect(rt, viewport);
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

fn disabled_button(rt: &Runtime<Root>, key: &str, label: &str) {
    let button = rt.find_by_role("button", label).unwrap();
    assert_eq!(button.key.as_deref(), Some(key));
    assert!(button.disabled, "{key} should be disabled without a daemon");
    inside(rt, key, "root");
}

fn centered(rt: &Runtime<Root>, name: &str, parent: &str) {
    inside(rt, name, parent);
    let [x, _, w, _] = rect(rt, name);
    let [px, _, pw, _] = rect(rt, parent);
    assert!(
        (x + w / 2.0 - px - pw / 2.0).abs() <= 1.0,
        "{name} off center in {parent}"
    );
}

fn check_chat_options(rt: &Runtime<Root>) {
    for control in ["composer-model", "composer-effort"] {
        inside(rt, control, "composer");
        reachable(rt, control);
    }
    assert!(rt.presented("composer-tier").is_none());
    assert!(rt.presented("composer-settings").is_none());
}

fn check_chat(rt: &Runtime<Root>, action: &str) {
    let [x, _, w, _] = rect(rt, "stage");
    let [cx, _, cw, _] = rect(rt, "chat-column");
    let [rx, _, rw, _] = rect(rt, "compress");
    assert!(cw >= tokens::STAGE_MIN_W - 0.5, "chat width {cw}");
    assert!((cx + cw - rx).abs() < 0.5);
    assert!((x + w - rx - rw).abs() < 0.5);
    inside(rt, "stage-mode-switcher", "stage-header");
    let [tx, _, tw, _] = rect(rt, "stage-mode-switcher");
    assert!((tx + tw * 0.5 - x - w * 0.5).abs() <= 1.0, "tabs off center at {:?}", rt.viewport());
    inside(rt, "stage-header", "chrome");
    centered(rt, "composer", "chat-column");
    assert!((rect(rt, "composer")[2] - (cw - 32.0).min(768.0)).abs() <= 1.0);
    for control in [
        "composer-viewport",
        "composer-footer",
        "composer-attach",
        action,
    ] {
        inside(rt, control, "composer");
    }
    // Rune lays out every line of the editable document. Its viewport, not
    // the entire document, must stay above the controls at either scroll end.
    let [_, top, _, height] = rect(rt, "composer-viewport");
    assert!(top + height <= rect(rt, "composer-footer")[1] + 0.5);
    reachable_in(rt, "composer-input", "composer-viewport");
    check_chat_options(rt);
    for control in ["stage-panel", "stage-mode-chat", "stage-mode-work"] {
        reachable(rt, control);
    }
    if !rt.state.app.visible_approvals().is_empty() {
        reachable(rt, "chrome-approvals");
        inside(rt, "chrome-approvals", "chrome");
    }
    let label = if action == "composer-stop" {
        "恢复连接后可停止生成"
    } else {
        "发送消息"
    };
    disabled_button(rt, action, label);
    let warnings = rt.overflow_warnings();
    assert!(warnings.is_empty(), "{:?} at {:?}", warnings, rt.viewport());
}

fn check_panel(rt: &Runtime<Root>, pane: &str) {
    inside(rt, pane, "panes");
    inside(rt, "right-tabs", pane);
    for key in [
        "right-work",
        "right-diff",
        "right-approvals",
        "right-editor",
        "drawer-close",
    ] {
        inside(rt, key, "right-header");
        reachable(rt, key);
    }
    let [sx, _, sw, _] = rect(rt, "stage");
    let [px, _, pw, _] = rect(rt, pane);
    assert!((sx + sw - px).abs() < 0.5);
    assert!((px + pw - rt.viewport().0).abs() < 0.5);
    if pane == "right-drawer" {
        assert!(rt.presented("sidebar").is_none());
        let target = (rt.viewport().0 * 0.44).round().clamp(340.0, 520.0);
        assert!((pw - target).abs() < 0.5);
    } else {
        assert!(sw >= 459.5);
        let target = (rt.viewport().0 * 0.36).round().clamp(392.0, 520.0);
        assert!((pw - target.min(rt.viewport().0 - sx - 460.0)).abs() < 0.5);
    }
}

#[test]
fn mode_switch_follows_the_pointer_and_snaps_without_a_second_click() {
    headless(|| {
        let mut rt = Runtime::new(Root::new(), view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);
        for (key, amount, expected) in [
            ("stage-mode-chat", 0.35, Screen::Chat),
            ("stage-mode-chat", 0.86, Screen::Work),
            ("stage-mode-work", -0.35, Screen::Work),
            ("stage-mode-work", -0.86, Screen::Chat),
        ] {
            let [x, y, w, h] = rect(&rt, key);
            let (x, y) = (x + 0.5 * w, y + 0.5 * h);
            let before = rect(&rt, "stage-mode-indicator")[0];
            let start = rt.state.app.nav.screen;
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.frame(1.0 / 60.0);
            for step in 1..=6 {
                rt.pointer_move(x + w * amount * step as f32 / 6.0, y);
                rt.frame(1.0 / 60.0);
            }
            assert_eq!(rt.state.app.nav.screen, start);
            let travel = rect(&rt, "stage-mode-indicator")[0] - before;
            assert!((travel - w * amount).abs() <= 1.5, "pointer {amount}, travel {travel}");
            rt.pointer_up(x + w * amount, y);
            settle(&mut rt);
            assert!(rt.state.ui.shell.mode_drag.is_none());
            assert_eq!(rt.state.app.nav.screen, expected);
            let key = if expected == Screen::Work { "stage-mode-work" } else { "stage-mode-chat" };
            let pill = rect(&rt, "stage-mode-indicator");
            let tab = rect(&rt, key);
            assert!((pill[0] + pill[2] * 0.5 - tab[0] - tab[2] * 0.5).abs() <= 0.5, "{key} {amount}: pill {pill:?} tab {tab:?}");
        }
        rt.click("stage-mode-work");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.screen, Screen::Work);
        rt.click("stage-mode-chat");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.screen, Screen::Chat);
    });
}

#[test]
fn slash_commands_keep_focus_compose_and_never_send_on_completion() {
    headless(|| {
        let mut rt = Runtime::new(Root::new(), view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        settle(&mut rt);
        rt.click("composer-input");
        key(&mut rt, Key::Text("/".into()));
        inside(&rt, "slash-commands", "stage");
        reachable(&rt, "slash-goal");
        key(&mut rt, Key::Down);
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.ui.composer.text, "/goal ");
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
        assert!(rt.state.app.toasts.is_empty());
        key(&mut rt, Key::Text("完成任务".into()));
        rt.click("composer-input-command");
        settle(&mut rt);
        assert_eq!(rt.state.ui.composer.text, "完成任务");
        key(&mut rt, Key::Home);
        key(&mut rt, Key::Text("/".into()));
        key(&mut rt, Key::Tab);
        assert_eq!(rt.state.ui.composer.text, "/plan 完成任务");
        assert_eq!(rt.state.ui.composer.focus, "/plan ".len());
        key(&mut rt, Key::Command('a'));
        key(&mut rt, Key::Text("/p".into()));
        assert!(rt.presented("slash-goal").is_none());
        key(&mut rt, Key::Escape);
        assert!(rt.presented("slash-commands").is_none());
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
        key(&mut rt, Key::Text("lan.txt".into()));
        assert!(rt.presented("slash-commands").is_none());
        rt.click("stage-mode-work");
        settle(&mut rt);
        rt.click("new-work-prompt");
        key(&mut rt, Key::Text("/".into()));
        rt.click("slash-plan");
        settle(&mut rt);
        assert_eq!(rt.state.ui.new_work_prompt.text, "/plan ");
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        assert_eq!(rt.state.ui.composer.text, "/plan.txt");
        inside(&rt, "work-plan-mode", "work-launch");
        assert!(rt.presented("work-tier").is_none() && rt.presented("work-permission").is_none());
        for key in ["work-model", "work-effort", "start-work"] {
            inside(&rt, key, "work-launch");
        }
        key(&mut rt, Key::Command('a'));
        key(&mut rt, Key::Text("　/plan 规划迁移".into()));
        rt.click("new-work-prompt-command");
        settle(&mut rt);
        assert_eq!(rt.state.ui.new_work_prompt.text, "规划迁移");
        assert!(rt.presented("work-plan-mode").is_none());
        reachable(&rt, "work-tier");
        reachable(&rt, "work-permission");
        key(&mut rt, Key::Command('a'));
        key(&mut rt, Key::Text("/g".into()));
        rt.ime(rune::Ime::Preedit("ji".into(), Some((0, 2)), Vec::new()));
        settle(&mut rt);
        key(&mut rt, Key::Enter);
        assert!(rt.state.ui.new_work_prompt.is_composing());
        assert_eq!(rt.state.ui.new_work_prompt.text, "/g");
        rt.ime(rune::Ime::Commit("计".into()));
        settle(&mut rt);
        rt.state.app.prefs.display.send_key = crate::app::state::SendKey::Enter;
        key(&mut rt, Key::Command('a'));
        key(&mut rt, Key::Text("/g".into()));
        key(&mut rt, Key::Tab);
        assert_eq!(rt.state.ui.new_work_prompt.text, "/goal ");
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        key(&mut rt, Key::Command('a'));
        key(&mut rt, Key::Text("/p".into()));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.ui.new_work_prompt.text, "/plan ");
        assert!(crate::ui::slash::missing_body(&rt.state.ui.new_work_prompt.text).is_some());
        assert!(rt.overflow_warnings().is_empty(), "{:?}", rt.overflow_warnings());
    });
}

#[test]
fn panel_requests_respect_live_owner_duplicate_frames_and_unsaved_edits() {
    use crate::api::dto::{DaemonEventEnvelope, EventMsg, EventScope};
    use crate::app::events::apply_event;
    use crate::ui::editor;
    use openo1_protocol::PanelContent;
    headless(|| {
        let mut root = Root::new();
        root.app.chat.chat_id = Some("chat-a".into());
        let frame = |seq, work: bool| DaemonEventEnvelope {
            seq,
            ts_ms: 0,
            scope: EventScope {
                chat_id: Some("chat-a".into()),
                work_id: work.then(|| "work-a".into()),
                ..Default::default()
            },
            event: EventMsg::PanelRequested {
                title: "原稿.md".into(),
                content: PanelContent::Text { text: "收到的内容".into() },
            },
        };
        assert!(apply_event(&mut root.app, frame(1, true)).applied);
        assert!(root.app.next_panel().is_none());
        assert!(apply_event(&mut root.app, frame(2, false)).applied);
        assert!(!apply_event(&mut root.app, frame(2, false)).applied);
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        rt.update(|root, tx| { editor::poll(root, tx); });
        settle(&mut rt);
        assert_eq!(rt.state.ui.editor.tab_count(), 1);
        assert!(rt.state.app.next_panel().is_none());
        assert!(rt.state.app.composer.attachments.is_empty());
        rt.click("input");
        key(&mut rt, Key::Text("保留编辑".into()));
        assert!(apply_event(&mut rt.state.app, frame(3, false)).applied);
        rt.update(|root, tx| { editor::poll(root, tx); });
        settle(&mut rt);
        assert_eq!(rt.state.ui.editor.tab_count(), 1);
        reachable(&rt, "display-open");
        rt.click("display-open");
        settle(&mut rt);
        assert_eq!(rt.state.ui.editor.tab_count(), 2);
        assert!(rt.state.app.next_panel().is_none());
        rt.state.app.nav.screen = Screen::Work;
        rt.state.app.works.select("work-a".into());
        let (request, count) = rt.state.app.next_panel().unwrap();
        assert_eq!(count, 1);
        assert!(!request.automatic);
    });
}

#[test]
fn chat_and_work_use_enter_for_newlines_and_ctrl_enter_for_submission() {
    headless(|| {
        let mut rt = Runtime::new(Root::new(), view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        let submit = KeyEvent {
            key: Key::Enter,
            mods: Mods {
                cmd: true,
                ctrl: true,
                ..Mods::default()
            },
        };
        settle(&mut rt);
        rt.click("composer-input");
        key(&mut rt, Key::Text("第一行".into()));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.ui.composer.text, "第一行\n");
        rt.ime(rune::Ime::Preedit("er".into(), Some((0, 2)), Vec::new()));
        settle(&mut rt);
        assert!(rt.state.ui.composer.is_composing());
        key(&mut rt, Key::Enter);
        rt.key(submit.clone());
        settle(&mut rt);
        assert!(rt.state.ui.composer.is_composing());
        assert_eq!(rt.state.ui.composer.text, "第一行\n");
        assert!(rt.state.app.toasts.is_empty());
        rt.ime(rune::Ime::Commit("二".into()));
        settle(&mut rt);
        // With no daemon only a real submission reaches the connection guard.
        rt.key(submit.clone());
        settle(&mut rt);
        assert_eq!(rt.state.app.toasts.len(), 1);
        assert_eq!(rt.state.ui.composer.text, "第一行\n二");
        assert!(rt.state.app.chat.chat_id.is_none());
        assert!(!adapter::first_turn_pending(&rt.state));
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));

        rt.click("stage-mode-work");
        settle(&mut rt);
        rt.click("new-work-title");
        key(&mut rt, Key::Enter);
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        key(&mut rt, Key::Text("任务说明".into()));
        key(&mut rt, Key::Enter);
        key(&mut rt, Key::Text("交付要求".into()));
        rt.key(submit);
        settle(&mut rt);
        assert_eq!(rt.state.ui.new_work_prompt.text, "任务说明\n交付要求");
        assert!(rt.state.ui.workspace.starting.is_none());
        rt.click("stage-mode-chat");
        settle(&mut rt);
        assert_eq!(rt.state.ui.composer.text, "第一行\n二");
    });
}

#[test]
fn stage_and_inspector_breakpoints_fit_at_each_dpi() {
    headless(|| {
        let root = Root::new();
        assert_eq!(root.app.nav.screen, Screen::Chat);
        assert!(!root.app.prefs.sidebar_collapsed);
        assert!(root.app.prefs.right_collapsed);
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        settle(&mut rt);
        assert_eq!(rect(&rt, "chrome")[3], 52.0);
        assert_eq!(rect(&rt, "stage-header")[3], 52.0);
        assert_eq!(rect(&rt, "sidebar")[2], 248.0);
        inside(&rt, "stage-empty", "stage");
        centered(&rt, "composer", "chat-column");
        check_chat_options(&rt);
        assert!(rt.presented("compress").is_none());
        assert!(rt.presented("right-tabs").is_none());
        assert!(rt.state.app.chat.chat_id.is_none());
        assert!(rt.presented("copy-to-work").is_none());
        rt.update(|root, _| root.ui.composer = TextEdit::new("保留原稿"));
        settle(&mut rt);
        reachable(&rt, "copy-to-work");
        rt.click("copy-to-work");
        settle(&mut rt);
        assert_eq!(rt.state.ui.new_work_prompt.text, "保留原稿");
        assert_eq!(rt.state.ui.composer.text, "保留原稿");
        assert!(rt.state.ui.workspace.starting.is_none());
        assert!(rt.presented("work-budget").is_none());
        inside(&rt, "work-launch", "new-work-form");
        for selector in ["work-tier", "work-model", "work-effort"] {
            inside(&rt, selector, "work-launch");
            reachable(&rt, selector);
        }
        inside(&rt, "start-work", "work-launch");
        assert!(rt.presented("work-tier-menu").is_none());
        reachable(&rt, "work-tier");
        rt.click("work-tier");
        settle(&mut rt);
        inside(&rt, "work-tier-menu", "work-home");
        for tier in ["work-tier-standard", "work-tier-boost"] {
            inside(&rt, tier, "work-tier-menu");
            reachable(&rt, tier);
        }
        inside(&rt, "work-tier-pro", "work-tier-menu");
        assert!(rt.find_by_role("menuitemradio", "Pro，已锁定").unwrap().disabled);
        rt.click("work-tier-pro");
        settle(&mut rt);
        assert_eq!(rt.state.app.prefs.display.work_execution_tier, crate::api::dto::OrchestrationProfileKind::Standard);
        assert!(rt.presented("work-tier-menu").is_some());
        key(&mut rt, Key::End);
        assert_ne!(rt.presented_focus_key(), Some("work-tier-pro"));
        rt.click("work-tier-boost");
        settle(&mut rt);
        assert!(rt.presented("work-tier-menu").is_none());
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        assert_eq!(rt.state.ui.new_work_prompt.text, "保留原稿");
        assert_eq!(rt.state.app.prefs.display.work_execution_tier, crate::api::dto::OrchestrationProfileKind::Boost);
        for (trigger, menu) in [("work-model", "work-model-menu"), ("work-effort", "work-effort-menu")] {
            rt.click(trigger);
            settle(&mut rt);
            inside(&rt, menu, "work-home");
            key(&mut rt, Key::Escape);
            assert!(rt.presented(menu).is_none());
            assert_eq!(rt.state.ui.new_work_prompt.text, "保留原稿");
        }
        key(&mut rt, Key::Command('\\'));
        for selector in ["work-tier", "work-model", "work-effort", "start-work"] {
            inside(&rt, selector, "work-launch");
        }
        let [x, _, width, _] = rect(&rt, "stage");
        let [left, _, tabs, _] = rect(&rt, "stage-mode-switcher");
        assert!((left + tabs * 0.5 - x - width * 0.5).abs() <= 1.0);
        key(&mut rt, Key::Command('\\'));
        rt.click("stage-mode-chat");
        settle(&mut rt);
        assert!(rt.presented("copy-to-work").is_none());
        assert_eq!(rt.state.ui.composer.text, "保留原稿");
        rt.update(|root, _| {
            scenes::shell(root);
            root.ui.composer = TextEdit::new("保留草稿");
        });
        settle(&mut rt);
        rt.click("composer-input");
        let dock = 248.0 + 460.0 + 392.0;
        for scale in [1.0, 1.5, 2.0] {
            for width in [
                900.0,
                1040.0,
                1179.0,
                1180.0,
                dock - 1.0,
                dock,
                dock + 4.0,
                1280.0,
                1600.0,
            ] {
                rt.set_viewport((width, 680.0), scale);
                settle(&mut rt);
                check_chat(&rt, "composer-send");
                assert_eq!(rt.presented_focus_key(), Some("composer-input"));
                assert_eq!(rt.state.ui.composer.text, "保留草稿");
                assert_eq!(
                    rect(&rt, "compress")[2],
                    if width < 1180.0 {
                        tokens::COMPRESS_ICON_W
                    } else {
                        tokens::COMPRESS_W
                    }
                );
                inside(&rt, "compress-collapse", "compress");
                inside(&rt, "sidebar-footer", "sidebar");
                assert_eq!(rect(&rt, "sidebar")[2], 248.0);
                assert!(rt.presented("right-tabs").is_none());
                key(&mut rt, Key::Command('\\'));
                check_chat(&rt, "composer-send");
                if width < dock {
                    check_panel(&rt, "right-drawer");
                    assert_eq!(rect(&rt, "compress")[2], tokens::COMPRESS_ICON_W);
                } else {
                    check_panel(&rt, "right");
                    inside(&rt, "sidebar-footer", "sidebar");
                    assert_eq!(rect(&rt, "sidebar")[2], 248.0);
                }
                assert!(!rt.state.app.prefs.sidebar_collapsed);
                assert_eq!(rt.presented_focus_key(), Some("composer-input"));
                key(&mut rt, Key::Command('\\'));
                assert!(rt.presented("right-tabs").is_none());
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
fn approval_entry_tracks_the_exact_chat_and_work_without_navigating_away() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.chat.chat_id = Some("chat_preview".into());
        let work_id = format!("work_{}", "b".repeat(32));
        let preview = root.app.preview.as_mut().unwrap();
        preview.works[0].id = work_id.clone();
        preview.approvals[0].work_id = Some(work_id.clone());
        let node = preview.nodes.last_mut().unwrap();
        node.tool_calls = vec![serde_json::json!({
            "tool_name": "spawn_work", "success": true, "work_id": work_id,
        })];
        let work = &root.app.visible_works()[0];
        assert_eq!(workdesk::display_status(&root, work), WorkStatus::WaitingApproval);
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.5));
        settle(&mut rt);
        reachable(&rt, "chrome-approvals");
        assert!(rt.find_by_role("button", "1 项待审批").is_ok());
        rt.click("chrome-approvals");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Approvals);
        inside(&rt, "approval-apr_preview", "approvals-tab");
        assert_eq!(rt.state.app.nav.screen, Screen::Chat);
        rt.update(|root, _| {
            root.app.prefs.right_collapsed = true;
            let p = root.app.preview.as_mut().unwrap();
            p.approvals[0].chat_id = Some("another_chat".into());
        });
        settle(&mut rt);
        assert!(rt.find_all_by_role("button", "1 项待审批").is_empty());
        let root = &rt.state;
        assert_eq!(workdesk::display_status(root, &root.app.visible_works()[0]), WorkStatus::Running);
        reachable(&rt, "chrome-approvals");
        rt.update(|root, _| root.app.preview.as_mut().unwrap().approvals.clear());
        settle(&mut rt);
        assert!(rt.presented("chrome-approvals").is_none());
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
        // Reverse the drawer while it is still entering. The transport is
        // intentionally absent, so the stop affordance must stay disabled.
        rt.click("stage-panel");
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
            inside(&rt, "composer-stop", "composer");
            disabled_button(&rt, "composer-stop", "恢复连接后可停止生成");
            reachable(&rt, "composer-input");
        }
        key(&mut rt, Key::Escape);
        assert!(rt.presented("right-drawer").is_none());
        check_chat(&rt, "composer-stop");
        rt.click("stage-panel");
        settle(&mut rt);
        check_chat(&rt, "composer-stop");
        check_panel(&rt, "right-drawer");
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        rt.click("right-diff");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Diff);
        inside(&rt, "diff-tab", "right-drawer");
        rt.click("right-approvals");
        settle(&mut rt);
        for (name, action) in [
            ("允许一次", "approve"),
            ("本会话允许", "approve-session"),
            ("拒绝", "deny"),
            ("中止", "abort"),
        ] {
            let selector = format!("approval-apr_preview-{action}");
            disabled_button(&rt, &selector, name);
            inside(&rt, &selector, "right-drawer");
            inside(&rt, &selector, "approvals-tab");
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
        assert!(rt.state.app.prefs.right_collapsed);
        rt.update(|root, _| root.app.prefs.display.reduce_motion = true);
        settle(&mut rt);
        rt.click("stage-panel");
        // The reduced-motion transition fades in at the final position.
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
        check_panel(&rt, "right");
        key(&mut rt, Key::Command('b'));
        assert!(rt.state.app.prefs.sidebar_collapsed);
        assert!(rt.presented("sidebar").is_none());
        rt.click("chrome-sidebar");
        rt.click("stage-navigation");
        settle(&mut rt);
        check_chat(&rt, "composer-stop");
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        assert!(!rt.state.app.prefs.compress_collapsed);
        rt.click("stage-mode-work");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.screen, Screen::Work);
        inside(&rt, "stage-mode-switcher", "chrome");
        inside(&rt, "work-home", "stage");
        inside(&rt, "new-work-prompt", "work-home");
        reachable(&rt, "new-work-prompt");
        disabled_button(&rt, "start-work", "启动后台任务");
        assert!(rt.presented("composer").is_none());
        assert!(rt.presented("compress").is_none());
        rt.update(|root, _| root.ui.new_work_prompt = TextEdit::new("待启动"));
        key(&mut rt, Key::Command('1'));
        assert_eq!(rt.state.app.nav.screen, Screen::Chat);
        check_chat(&rt, "composer-stop");
        key(&mut rt, Key::Command('2'));
        assert_eq!(rt.state.app.nav.screen, Screen::Work);
        assert_eq!(rt.state.ui.new_work_prompt.text, "待启动");
        disabled_button(&rt, "start-work", "启动后台任务");
        rt.click("stage-mode-chat");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.screen, Screen::Chat);
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Approvals);
        assert_eq!(rt.state.app.works.selected.as_deref(), Some("work_preview"));
        assert_eq!(rt.state.ui.composer.text, "未发送");
        assert!(rt.state.app.chat.chat_id.is_none());
        assert!(rt.state.ui.workspace.starting.is_none());
        check_chat(&rt, "composer-stop");
        rt.set_viewport(tokens::WINDOW_MIN, 1.0);
        settle(&mut rt);
        check_panel(&rt, "right-drawer");
        check_chat(&rt, "composer-stop");
        key(&mut rt, Key::Command('b'));
        assert!(rt.state.app.prefs.right_collapsed);
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        inside(&rt, "sidebar-footer", "sidebar");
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
                inline_text: None,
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
        inside(&rt, "lease", "root");
        // Errors and attachments now share a bounded scroll viewport.
        assert!(rect(&rt, "composer-error")[3] > rect(&rt, "composer-extras")[3]);
        assert!(rect(&rt, "composer-input")[3] > rect(&rt, "composer-viewport")[3]);
        for name in ["composer-viewport", "composer-extras", "sidebar-scroll"] {
            assert!(
                rt.scroll_max_f64(name).unwrap().1 > 0.0,
                "no scroll range on {name}"
            );
            rt.update(|_, tx| tx.scroll_to_bottom_instant(name));
        }
        settle(&mut rt);
        assert_eq!(rt.scroll_at_bottom("composer-viewport"), Some(true));
        inside(&rt, "composer-att-19", "composer-extras");
        inside(&rt, "chat-extra-39", "sidebar-scroll");
        inside(&rt, "sidebar-footer", "sidebar");
        check_chat(&rt, "composer-send");
    });
}

#[test]
fn diff_paths_lines_and_rollback_fit_docked_and_in_drawer() {
    headless(|| {
        let path = format!("lib/{}.rs", "module".repeat(32));
        let path_key = format!("diff-file-path-{path}");
        let counts_key = format!("diff-file-counts-{path}");
        let rollback_key = format!("diff-file-rollback-{path}");
        // Review hints survive Diff reloads. Each layout must start unreviewed.
        for (width, pane) in [(900.0, "right-drawer"), (1280.0, "right")] {
            let mut root = Root::new();
            scenes::shell(&mut root);
            // Review is local. The lack of a daemon client must suppress actual writes.
            let mut work = root.app.preview.take().unwrap().works.remove(0);
            work.status = WorkStatus::Completed;
            root.app.conn.phase = ConnPhase::Ready;
            root.app.prefs.right_collapsed = false;
            root.app.works.select(work.id.clone());
            root.app.nav.right_tab = RightTab::Diff;
            let diff = WorkDiffSummary {
                work_id: work.id.clone(),
                checkpoint_seq: Some(3),
                checkpoint_sha256: None,
                workspace_review_required: false,
                files: vec![WorkDiffFile {
                    rel_path: path.clone(),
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
            };
            root.app.works.list.push(work);
            crate::app::apply::diff(&mut root.app, Ok(diff));
            let mut rt = Runtime::new(root, view, (width, 680.0), Env::new(false, 2.0));
            settle(&mut rt);
            let warnings = rt.overflow_warnings();
            assert!(warnings.is_empty(), "{warnings:?}");
            inside(&rt, "diff-summary", pane);
            check_panel(&rt, pane);
            inside(&rt, &path_key, pane);
            inside(&rt, &counts_key, pane);
            assert!(rect(&rt, &path_key)[3] > 30.0);
            assert!(rect(&rt, "diff-body")[3] > 100.0);
            assert!(rt.presented("acknowledge-work-review").is_none());
            assert!(rt.presented(&rollback_key).is_none());
            assert!(rt.find_all_by_role("button", "全部回滚").is_empty());
            reachable(&rt, "stage-panel");
            rt.update(|root, tx| {
                let mut diff = root.app.works.diff.take().unwrap();
                diff.workspace_review_required = true;
                diff.checkpoint_sha256 = Some("b".repeat(64));
                crate::app::apply::diff(&mut root.app, Ok(diff));
                tx.instant();
            });
            settle(&mut rt);
            assert!(rt.presented(&rollback_key).is_none());
            inside(&rt, "work-review-digest", pane);
            inside(&rt, "acknowledge-work-review", pane);
            reachable(&rt, "acknowledge-work-review");
            let works = &rt.state.app.works;
            assert!(
                works
                    .rollback_request(works.rollback_generation(), Some(&path))
                    .is_none()
            );
            assert!(
                rt.overflow_warnings().is_empty(),
                "{:?}",
                rt.overflow_warnings()
            );
            rt.click("acknowledge-work-review");
            settle(&mut rt);
            assert!(rt.presented("acknowledge-work-review").is_none());
            assert!(rt.presented(&rollback_key).is_none());
            let claim = rt
                .state
                .app
                .works
                .resume_request()
                .reviewed_checkpoint
                .unwrap();
            assert_eq!(claim.seq, 3);
            assert_eq!(claim.sha256, "b".repeat(64));
            assert_eq!(claim.work_id, "work_preview");
            let works = &rt.state.app.works;
            let request = works
                .rollback_request(works.rollback_generation(), Some(&path))
                .unwrap();
            assert_eq!(request.paths, Some(vec![path.clone()]));
            assert_eq!(request.expected_checkpoint_seq, Some(claim.seq));
            assert_eq!(request.reviewed_checkpoint.as_ref(), Some(&claim));
        }
    });
}
