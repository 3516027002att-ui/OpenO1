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
    assert!(cw >= tokens::STAGE_MIN_W - 0.5, "chat width {cw}");
    if let Some(([rx, _, rw, _], _)) = rt.presented("compress") {
        assert!((cx + cw - rx).abs() < 0.5);
        assert!((x + w - rx - rw).abs() < 0.5);
    } else {
        assert!((cw - w).abs() < 0.5);
        reachable(rt, "stage-navigation");
    }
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
        "right-canvas",
        "drawer-close",
    ] {
        inside(rt, key, "right-header");
        reachable(rt, key);
    }
    let [sx, _, sw, _] = rect(rt, "stage");
    let [px, _, pw, _] = rect(rt, pane);
    assert!((px + pw - rt.viewport().0).abs() < 0.5);
    if rt.viewport().0 < tokens::PANEL_FOCUS_BELOW {
        assert_eq!(pane, "right-drawer");
        assert_eq!(px, 0.0);
        assert!(rt.find_by_role("button", "返回正文").is_ok());
        assert!(rt.presented("resize-right-panel").is_none());
    } else {
        assert!((sx + sw - px).abs() < 0.5);
        assert!(sw >= 459.5);
        let target = match rt.state.app.nav.right_tab {
            RightTab::Work if workdesk::in_panel_conversation(&rt.state) => 400.0_f32,
            RightTab::Work => 320.0,
            RightTab::Approvals => 340.0,
            RightTab::Diff => 520.0,
            RightTab::Editor => 600.0,
            RightTab::Canvas => 560.0,
        };
        assert!((pw - target.min(rt.viewport().0 - sx - 460.0)).abs() < 0.5);
    }
}

#[test]
fn inspector_profiles_preserve_text_and_manual_widths_across_tabs_and_restart() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.prefs.right_collapsed = false;
        root.app.nav.right_tab = RightTab::Work;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 320.0);
        assert_eq!(rect(&rt, "composer")[2], 680.0);
        reachable(&rt, "stage-navigation");
        rt.click("stage-navigation");
        settle(&mut rt);
        reachable(&rt, "compress-collapse");
        let [x, y, w, h] = rect(&rt, "resize-right-panel");
        let (x, y) = (x + 0.5 * w, y + 0.5 * h);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(x - 80.0, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(x - 80.0, y);
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 400.0);
        let saved = serde_json::to_string(&rt.state.app.prefs.display).unwrap();
        rt.update(|root, _| root.app.prefs.display = serde_json::from_str(&saved).unwrap());
        rt.set_viewport((1600.0, 820.0), 1.5);
        for (tab, expected) in [
            ("right-editor", 600.0),
            ("right-canvas", 560.0),
            ("right-approvals", 340.0),
            ("right-diff", 520.0),
            ("right-work", 400.0),
        ] {
            rt.click(tab);
            settle(&mut rt);
            assert_eq!(rect(&rt, "right")[2], expected, "{tab}");
            for key in [
                "right-work", "right-approvals", "right-diff", "right-editor", "right-canvas",
                "drawer-close",
            ] {
                reachable(&rt, key);
                inside(&rt, key, "right-header");
            }
            reachable(&rt, "panel-swap");
            inside(&rt, "panel-swap", "chrome");
            let swap_r = rect(&rt, "panel-swap");
            let panel_r = rect(&rt, "stage-panel");
            assert!(panel_r[0] + panel_r[2] <= swap_r[0] + 0.5, "panel-swap must sit right of stage-panel");
            assert!(rt.overflow_warnings().is_empty(), "{tab}: {:?}", rt.overflow_warnings());
        }
        rt.update(|root, _| {
            root.app.prefs.display.right_panel_widths.tasks = Some(300);
            let approvals = &mut root.app.preview.as_mut().unwrap().approvals;
            approvals.resize(102, approvals[0].clone());
        });
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 300.0);
        assert!(rt.find_by_role("tab", "审批 102").is_ok());
        assert!(rt.overflow_warnings().is_empty(), "{:?}", rt.overflow_warnings());
        reachable(&rt, "right-canvas");
        reachable(&rt, "panel-swap");
        rt.click("panel-swap");
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[0], rect(&rt, "sidebar-rail")[2]);
        assert_eq!(rect(&rt, "stage")[0], rect(&rt, "right")[0] + 300.0);
        reachable(&rt, "resize-right-panel");
    });
}

#[test]
fn legacy_panel_width_is_migrated_once_and_double_click_only_resets_the_current_view() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.prefs.right_collapsed = false;
        root.app.prefs.display = serde_json::from_str(r#"{"right_panel_width":488}"#).unwrap();
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 488.0);
        rt.set_viewport((1100.0, 680.0), 1.5);
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 392.0);
        rt.set_viewport(tokens::WINDOW_SIZE, 1.0);
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 488.0);
        rt.click("resize-right-panel");
        rt.click("resize-right-panel");
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 320.0);
        let json = serde_json::to_string(&rt.state.app.prefs.display).unwrap();
        rt.update(|root, _| {
            root.app.prefs.display = serde_json::from_str(&json).unwrap();
            let task = root.app.preview.as_ref().unwrap().works[0].clone();
            root.app.works.select(task.id.clone());
            root.app.works.list.push(task);
        });
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 488.0);
        rt.update(|root, _| {
            root.ui.workspace.list_for = Some(root.app.works.selection_generation());
        });
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 320.0);
        rt.click("right-editor");
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 488.0);
        rt.update(|root, _| {
            assert!(root.app.prefs.display.reset_panel_widths());
            root.ui.workspace.list_for = None;
            root.app.nav.right_tab = RightTab::Work;
        });
        settle(&mut rt);
        assert_eq!(rect(&rt, "right")[2], 400.0);
    });
}

#[test]
fn opening_workspace_never_swaps_chat_and_sidebar_collapse_hides_toggle_into_logo() {
    headless(|| {
        // Stale persisted `panel_swapped: true` is reset by `reset_panel_widths`
        // and must not swap panes on a fresh launch whose right panel starts closed.
        let mut stale = DisplayPreferences::default();
        stale.panel_swapped = true;
        assert!(stale.reset_panel_widths());
        assert!(!stale.panel_swapped);

        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.prefs.display.panel_swapped = false;
        root.app.prefs.display.right_panel_width = Some(534);
        root.app.prefs.sidebar_collapsed = false;
        root.app.prefs.right_collapsed = true;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);

        // Expanded sidebar: collapse button sits inside the sidebar header width.
        inside(&rt, "chrome-sidebar", "sidebar-header-bar");
        assert!(rect(&rt, "chrome-sidebar")[0] + rect(&rt, "chrome-sidebar")[2] <= rect(&rt, "sidebar")[2] + 0.5);

        // Collapse via button inside sidebar -> button disappears, logo re-expands.
        rt.click("chrome-sidebar");
        settle(&mut rt);
        assert!(rt.state.app.prefs.sidebar_collapsed);
        assert!(rt.presented("chrome-sidebar").is_none());
        rt.click("sidebar-expand-logo");
        settle(&mut rt);
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        inside(&rt, "chrome-sidebar", "sidebar-header-bar");

        // Open right panel and switch to workspace across multiple sizes/DPIs.
        rt.click("stage-panel");
        settle(&mut rt);
        for (width, scale) in [(1280.0, 1.0), (1280.0, 1.5), (1440.0, 1.25), (1024.0, 1.0)] {
            rt.set_viewport((width, 820.0), scale);
            settle(&mut rt);
            rt.click("right-editor");
            settle(&mut rt);
            assert!(
                !rt.state.app.prefs.display.panel_swapped,
                "opening workspace flipped panel_swapped at {width}@{scale}"
            );
            let stage_r = rect(&rt, "stage");
            let panel_key = if rt.presented("right-drawer").is_some() {
                "right-drawer"
            } else {
                "right"
            };
            let right_r = rect(&rt, panel_key);
            assert!(
                stage_r[0] < right_r[0],
                "expected chat stage left of workspace at {width}@{scale}: stage={stage_r:?}, right={right_r:?}"
            );
            let editor_r = rect(&rt, "right-editor");
            let close_r = rect(&rt, "drawer-close");
            assert!(
                editor_r[0] + editor_r[2] <= close_r[0] + 0.5,
                "right-editor overlaps drawer-close at {width}@{scale}: editor={editor_r:?}, close={close_r:?}"
            );
            let canvas_r = rect(&rt, "right-canvas");
            assert!(
                canvas_r[0] + canvas_r[2] <= close_r[0] + 0.5,
                "right-canvas overlaps drawer-close at {width}@{scale}: canvas={canvas_r:?}, close={close_r:?}"
            );
            reachable(&rt, "panel-swap");
            inside(&rt, "panel-swap", "chrome");
            assert!(
                rect(&rt, "stage-panel")[0] + rect(&rt, "stage-panel")[2] <= rect(&rt, "panel-swap")[0] + 0.5,
                "panel-swap must stay right of stage-panel at {width}@{scale}"
            );
            if rt.presented("sidebar").is_none() && rt.presented("sidebar-rail").is_none() {
                let logo_r = rect(&rt, "sidebar-expand-logo");
                assert!(
                    logo_r[0] + logo_r[2] <= 56.0 + 0.5,
                    "collapsed logo overflows 56px leading slot at {width}@{scale}: {logo_r:?}"
                );
            }
            for tab in ["workspace-files", "workspace-search", "workspace-edit"] {
                if rt.presented(tab).is_some() {
                    rt.click(tab);
                    settle(&mut rt);
                    assert!(!rt.state.app.prefs.display.panel_swapped);
                }
            }
        }

        // Clicking swap still swaps panes and collapses sidebar; collapse button disappears.
        rt.set_viewport((1280.0, 820.0), 1.0);
        settle(&mut rt);
        rt.click("panel-swap");
        settle(&mut rt);
        assert!(rt.state.app.prefs.display.panel_swapped);
        assert!(rt.state.app.prefs.sidebar_collapsed);
        assert!(rt.presented("chrome-sidebar").is_none());
        assert!(rect(&rt, "right")[0] < rect(&rt, "stage")[0]);

        // Clicking swap again restores docked order cleanly.
        rt.click("panel-swap");
        settle(&mut rt);
        assert!(!rt.state.app.prefs.display.panel_swapped);
        assert!(rect(&rt, "stage")[0] < rect(&rt, "right")[0]);

        // Clicking top-left logo expands sidebar back and restores collapse button inside it.
        rt.click("sidebar-expand-logo");
        settle(&mut rt);
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        inside(&rt, "chrome-sidebar", "sidebar-header-bar");

        // Async startup load with persisted `panel_swapped: true` resets it to `false`
        // even if the user already opened Workspace before the load callback landed.
        rt.update(|root, _| {
            root.app.prefs.right_collapsed = false;
            let mut persisted = DisplayPreferences::default();
            persisted.panel_swapped = true;
            crate::ui::adapter::display::apply_loaded_display_prefs(root, persisted);
        });
        settle(&mut rt);
        assert!(!rt.state.app.prefs.display.panel_swapped);
        assert!(rect(&rt, "stage")[0] < rect(&rt, "right")[0]);

        // Collapsing via `Menu::App` -> `切换侧栏` hides `chrome-sidebar` and moves focus
        // to `sidebar-expand-logo` instead of returning focus to the vanished `menu-App`.
        rt.click("menu-App");
        settle(&mut rt);
        let collapse_item = rt
            .find_by_role("menuitem", "切换侧栏")
            .expect("missing 切换侧栏 menuitem");
        let [cx, cy, cw, ch] = collapse_item.rect;
        rt.pointer_down(cx + cw * 0.5, cy + ch * 0.5);
        rt.pointer_up(cx + cw * 0.5, cy + ch * 0.5);
        settle(&mut rt);
        assert!(rt.state.app.prefs.sidebar_collapsed);
        assert!(rt.presented("chrome-sidebar").is_none());
        assert_eq!(
            rt.presented_focus_key(),
            Some("sidebar-expand-logo"),
            "Menu::App collapse must land focus on sidebar-expand-logo"
        );

        // With `left == 0.0` (non-collapsed sidebar forced hidden by drawer at 1000x820),
        // `sidebar-expand-logo` must still fit cleanly inside the 56px leading chrome slot.
        rt.update(|root, _| {
            root.app.prefs.sidebar_collapsed = false;
            root.app.prefs.right_collapsed = false;
            root.app.nav.right_tab = RightTab::Editor;
        });
        rt.set_viewport((1000.0, 820.0), 1.0);
        settle(&mut rt);
        assert!(rt.presented("sidebar").is_none());
        assert!(rt.presented("sidebar-rail").is_none());
        let logo_r = rect(&rt, "sidebar-expand-logo");
        assert!(
            logo_r[0] + logo_r[2] <= 56.0 + 0.5,
            "left==0 collapsed logo overflows 56px leading slot: {logo_r:?}"
        );
    });
}

#[test]
fn focused_panel_yields_to_explicit_page_navigation() {
    headless(|| {
        let mut rt = Runtime::new(Root::new(), view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        settle(&mut rt);
        rt.click("composer-input");
        key(&mut rt, Key::Text("保留中栏草稿".into()));
        key(&mut rt, Key::Command('\\'));
        rt.click("stage-mode-work");
        settle(&mut rt);
        assert!(rt.state.app.prefs.right_collapsed);
        reachable(&rt, "new-work-prompt");
        key(&mut rt, Key::Command('\\'));
        key(&mut rt, Key::Command('1'));
        assert!(rt.state.app.prefs.right_collapsed);
        assert_eq!(rt.state.ui.composer.text, "保留中栏草稿");
        reachable(&rt, "composer-input");
    });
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
        assert!(rt.presented("count-right-editor").is_none());
        assert!(!rt.state.app.prefs.sidebar_collapsed);
        reachable(&rt, "panel-swap");
        rt.click("panel-swap");
        settle(&mut rt);
        assert!(rt.state.app.prefs.display.panel_swapped);
        assert!(rt.state.app.prefs.sidebar_collapsed);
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
        let click_writing_area = |rt: &mut Runtime<Root>, viewport: &str| {
            let [x, y, w, h] = rect(rt, viewport);
            rt.pointer_down(x + w / 2.0, y + h - 6.0);
            rt.pointer_up(x + w / 2.0, y + h - 6.0);
            settle(rt);
        };
        click_writing_area(&mut rt, "composer-viewport");
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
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
        assert!(rt.presented("new-work-title").is_none());
        click_writing_area(&mut rt, "task-viewport");
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        rt.click("work-name");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("new-work-title"));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        assert!(rt.presented("new-work-title").is_none());
        rt.click("work-name");
        settle(&mut rt);
        key(&mut rt, Key::Text("日程安排".into()));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.ui.new_work_title.text, "日程安排");
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        assert!(rt.find_by_role("button", "编辑任务名称，日程安排").is_ok());
        rt.click("work-name");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("new-work-title"));
        key(&mut rt, Key::Text("与复核".into()));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.ui.new_work_title.text, "日程安排与复核");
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
        for tier in ["work-tier-standard", "work-tier-boost", "work-tier-workflow", "work-tier-swarm"] {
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
        let [x, _, width, _] = rect(&rt, "right-drawer");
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
        let dock = 248.0 + 460.0 + 300.0;
        for scale in [1.0, 1.5, 2.0] {
            for width in [
                900.0,
                999.0,
                1000.0,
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
                if width >= tokens::PANEL_FOCUS_BELOW {
                    check_chat(&rt, "composer-send");
                    assert_eq!(rt.presented_focus_key(), Some("composer-input"));
                }
                if width < dock {
                    check_panel(&rt, "right-drawer");
                } else {
                    check_panel(&rt, "right");
                    inside(&rt, "sidebar-footer", "sidebar");
                    assert_eq!(rect(&rt, "sidebar")[2], 248.0);
                }
                assert!(!rt.state.app.prefs.sidebar_collapsed);
                key(&mut rt, Key::Command('\\'));
                assert!(rt.presented("right-tabs").is_none());
                assert_eq!(rt.presented_focus_key(), Some("composer-input"));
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
fn narrow_panel_navigation_keeps_the_current_title_with_its_branch() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        remember(&mut root);
        root.app.prefs.right_collapsed = false;
        root.app.prefs.compress_collapsed = true;
        root.app.preview.as_mut().unwrap().title = "春季项目计划与夏季规划".into();
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = 138.0;
        insets.height = 52.0;
        rt.set_chrome_insets(insets);
        let widths = [900.0, 984.0, 985.0, 1040.0, 1099.0, 1100.0, 1280.0];
        for (width, collapsed, swapped) in widths.into_iter().map(|w| (w, false, false))
            .chain([(900.0, true, false), (900.0, true, true), (1000.0, true, true), (1280.0, true, true)])
        {
            rt.update(|root, _| {
                root.app.prefs.sidebar_collapsed = collapsed;
                root.app.prefs.display.panel_swapped = swapped;
            });
            rt.set_viewport((width, 680.0), 1.5);
            settle(&mut rt);
            let [x, _, w, _] = rect(&rt, "stage-title");
            assert!(w >= 112.0, "title reduced to {w} at {width}");
            assert!((rect(&rt, "stage-branch")[0] - x - w).abs() <= 5.0);
            for name in ["stage-branch", "nav-back", "chrome-approvals", "stage-panel", "stage-navigation"] {
                reachable(&rt, name);
            }
            let [x, _, w, _] = if width < tokens::PANEL_FOCUS_BELOW {
                rect(&rt, "right-drawer")
            } else {
                rect(&rt, "stage")
            };
            let [left, _, tabs, _] = rect(&rt, "stage-mode-switcher");
            assert!((left + tabs / 2.0 - x - w / 2.0).abs() <= 1.0);
            assert!(rt.overflow_warnings().is_empty(), "{:?}", rt.overflow_warnings());
        }
        rt.update(|root, _| {
            root.app.prefs.sidebar_collapsed = false;
            root.app.prefs.display.panel_swapped = false;
            root.app.nav.screen = Screen::Work;
            root.ui.workspace.conversation = true;
            let task = root.app.preview.as_ref().unwrap().works[0].clone();
            root.app.works.select(task.id.clone());
            root.app.works.list.push(task);
        });
        rt.set_viewport(tokens::WINDOW_MIN, 1.0);
        settle(&mut rt);
        assert!(rect(&rt, "stage-title")[2] >= 56.0);
        assert!(rt.presented("stage-branch").is_none());
        reachable(&rt, "chrome-approvals");
    });
}

#[test]
fn compact_sidebar_preserves_drafts_and_reveals_search_without_covering_the_inspector() {
    headless(|| {
        let mut rt = Runtime::new(Root::new(), view, tokens::WINDOW_MIN, Env::new(false, 1.5));
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = 138.0;
        insets.height = 52.0;
        rt.set_chrome_insets(insets);
        settle(&mut rt);
        rt.click("composer-input");
        key(&mut rt, Key::Text("尚未发出".into()));
        key(&mut rt, Key::Command('b'));
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
        for name in [
            "sidebar-new-chat",
            "sidebar-search",
            "sidebar-temporary-chat",
            "sidebar-library",
            "sidebar-preferences",
            "sidebar-shortcuts",
        ] {
            inside(&rt, name, "sidebar-rail");
            reachable(&rt, name);
        }
        rt.click("sidebar-preferences");
        settle(&mut rt);
        assert_eq!(rt.state.app.nav.screen, Screen::Settings);
        assert!(rt.presented("popup-Preferences").is_none());
        for tab_key in [
            "settings-nav-general",
            "settings-nav-models",
            "settings-nav-memory",
            "settings-nav-shortcuts",
        ] {
            reachable(&rt, tab_key);
        }
        key(&mut rt, Key::Command('1'));
        key(&mut rt, Key::Command('\\'));
        for width in [900.0, 999.0, 1000.0, 1280.0] {
            rt.set_viewport((width, 640.0), 1.5);
            settle(&mut rt);
            assert!(rt.presented("chrome-sidebar").is_none());
            reachable(&rt, "sidebar-expand-logo");
            if width < tokens::PANEL_FOCUS_BELOW {
                check_panel(&rt, "right-drawer");
                continue;
            }
            check_panel(&rt, "right");
            reachable(&rt, "sidebar-search");
            let [x, _, w, _] = rect(&rt, "stage");
            let [left, _, tabs, _] = rect(&rt, "stage-mode-switcher");
            assert!((x - rect(&rt, "sidebar-rail")[2]).abs() < 0.5);
            assert!((left + tabs / 2.0 - x - w / 2.0).abs() <= 1.0);
            assert!(rt.overflow_warnings().is_empty(), "{:?}", rt.overflow_warnings());
        }
        rt.click("sidebar-search");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("sidebar-search-input"));
        inside(&rt, "sidebar-search-input", "sidebar");
        check_panel(&rt, "right");
        key(&mut rt, Key::Escape);
        assert_eq!(rt.presented_focus_key(), Some("sidebar-search"));
        key(&mut rt, Key::Command('b'));
        rt.set_viewport(tokens::WINDOW_MIN, 1.5);
        settle(&mut rt);
        assert!(rt.presented("chrome-sidebar").is_none());
        rt.click("sidebar-expand-logo");
        settle(&mut rt);
        inside(&rt, "sidebar-scroll", "sidebar");
        assert!(rt.state.app.prefs.right_collapsed);
        key(&mut rt, Key::Command('b'));
        key(&mut rt, Key::Command('\\'));
        key(&mut rt, Key::Command('k'));
        inside(&rt, "sidebar-search-input", "sidebar");
        assert!(rt.state.app.prefs.right_collapsed);
        assert_eq!(rt.state.ui.composer.text, "尚未发出");
        assert!(rt.state.app.chat.chat_id.is_none());
        rt.click("sidebar-search-close");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("sidebar-search"));
        key(&mut rt, Key::Command('b'));
        rt.click("stage-mode-work");
        settle(&mut rt);
        reachable(&rt, "sidebar-new-work");
        assert!(rt.presented("sidebar-temporary-chat").is_none());
        rt.click("sidebar-new-work");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("new-work-prompt"));
        assert!(rt.state.ui.workspace.starting.is_none());
    });
}

#[test]
fn search_opens_the_matching_row_without_leaving_focus_on_an_unrelated_action() {
    headless(|| {
        for (screen, query, target) in [
            (Screen::Chat, "会话树", "sidebar-chat-chat_preview"),
            (Screen::Work, "解析器", "sidebar-work-work_preview"),
        ] {
            let mut root = Root::new();
            scenes::shell(&mut root);
            root.app.nav.screen = screen;
            root.app.nav.project_id = Some("proj_preview_1".into());
            root.app.nav.unassigned_only = false;
            root.app.chat.select(Some("chat_preview".into()), None);
            root.ui.shell.projects_folded = true;
            root.ui.shell.chats_folded = true;
            let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
            settle(&mut rt);
            key(&mut rt, Key::Command('k'));
            key(&mut rt, Key::Escape);
            assert!(rt.state.ui.shell.projects_folded && rt.state.ui.shell.chats_folded);
            key(&mut rt, Key::Command('k'));
            key(&mut rt, Key::Text(query.into()));
            assert!(rt.presented("search-count").is_some());
            assert!(rt.presented("children-chat_preview").is_none());
            key(&mut rt, Key::Enter);
            assert_eq!(rt.presented_focus_key(), Some(target));
            inside(&rt, target, "sidebar-scroll");
            key(&mut rt, Key::Enter);
            assert_eq!(rt.state.app.nav.screen, screen);
            assert!(!rt.state.app.nav.temporary);
        }
    });
}

#[test]
fn project_chat_titles_have_room_for_distinct_endings_without_moving_actions() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        let label = "滨江慢行空间设计与夜间照明";
        let chat = &mut root.app.preview.as_mut().unwrap().chats[1];
        chat.title = label.into();
        chat.starred = true;
        chat.do_not_remember = true;
        chat.title_locked = true;
        root.app.nav.project_id = chat.project_id.clone();
        root.app.nav.unassigned_only = false;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);
        let title = rt.elements().into_iter().find(|e| e.text.as_deref() == Some(label)).unwrap();
        // Two leading characters, the ellipsis and four characters identifying the topic.
        assert!(title.rect[2] >= 98.0, "marked title has only {} points", title.rect[2]);
        let resting_width = rt.find_by_role("button", label).unwrap().rect[2];
        let more = "会话-actions-chat_preview_2";
        let pin = "pin-chat-chat_preview_2";
        let row = rect(&rt, "chat-chat_preview_2");
        let controls = rect(&rt, more);
        let pin_bounds = rect(&rt, pin);
        rt.pointer_move(row[0] + 20.0, row[1] + row[3] / 2.0);
        settle(&mut rt);
        assert_eq!(rect(&rt, more), controls);
        let hovered = rt.elements().into_iter().find(|e| e.text.as_deref() == Some(label)).unwrap();
        assert!(hovered.rect[2] >= 98.0, "hover hid the title prefix");
        reachable(&rt, more);
        rt.pointer_move(500.0, 500.0);
        rt.update(|_, tx| tx.focus(more, true));
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some(more));
        assert_eq!(rect(&rt, "chat-chat_preview_2"), row);
        assert_eq!(rect(&rt, more), controls);
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some(more) && e.opacity > 0.99));
        rt.update(|root, tx| {
            tx.blur();
            root.app.preview.as_mut().unwrap().chats[1].pinned = true;
        });
        settle(&mut rt);
        assert_eq!(rect(&rt, more), controls, "pinning swapped the two actions");
        assert_eq!(rect(&rt, pin), pin_bounds);
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some(pin) && e.opacity > 0.99));
        let (x, y) = (row[0] + 20.0, row[1] + row[3] / 2.0);
        rt.pointer_move(x, y);
        settle(&mut rt);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(&mut rt);
        rt.pointer_move(500.0, 500.0);
        // Rune fades hover affordances on the frame clock after the pointer leaves.
        for _ in 0..10 {
            rt.frame(1.0 / 60.0);
        }
        settle(&mut rt);
        let pinned_width = rt.find_by_role("button", label).unwrap().rect[2];
        assert_eq!(pinned_width, resting_width - pin_bounds[2]);
        let action = rt.elements().into_iter().find(|e| e.key.as_deref() == Some(more)).unwrap();
        assert!(action.opacity < 0.01, "selection left action opacity {} at {:?}, focus {:?}",
            action.opacity, action.rect, rt.presented_focus_key());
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
        let [x, y, w, h] = rect(&rt, "messages-scroll");
        rt.set_wheel_glide(false);
        for _ in 0..5 {
            rt.wheel(x + w / 2.0, y + h / 2.0, 300.0);
            rt.frame(1.0 / 60.0);
        }
        // Runtime::click invokes settle_all, which re-pins stick-bottom viewports.
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.scroll_at_bottom("messages-scroll"), Some(false));
        let message = rt.elements().into_iter().find(|el| {
            el.key.as_deref().is_some_and(|key| key.starts_with("node-node_preview_"))
                && el.rect[1] >= y
                && el.rect[1] < y + h
        }).expect("a visible chat turn");
        let anchor = message.key.unwrap();
        let original_turn = rect(&rt, &anchor);
        let original_column = rect(&rt, "chat-column");
        let (x, y) = rt.find("stage-panel").unwrap();
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
            assert!(!rt.state.app.prefs.right_collapsed);
            assert_eq!(rect(&rt, "chat-column"), original_column);
            let [x, y, w, h] = rect(&rt, "composer-input");
            let hit = rt.element_at_with(x + w / 2.0, y + h / 2.0, rune::Pick::new().interactive(true));
            assert!(hit.is_none_or(|el| !el.path().contains("composer-input")));
        }
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.app.prefs.right_collapsed);
        assert_eq!(rect(&rt, &anchor), original_turn);
        assert_eq!(rt.scroll_at_bottom("messages-scroll"), Some(false));
        settle(&mut rt);
        assert!(rt.presented("right-drawer").is_none());
        check_chat(&rt, "composer-stop");
        rt.click("stage-panel");
        settle(&mut rt);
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
        assert_ne!(rt.presented_focus_key(), Some("composer-input"));
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Approvals);
        inside(&rt, "right-approvals", "right-drawer");
        key(&mut rt, Key::Escape);
        assert!(rt.state.app.prefs.right_collapsed);
        assert_eq!(rt.presented_focus_key(), Some("composer-input"));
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
        assert!(rt.presented("chrome-sidebar").is_none());
        rt.click("sidebar-expand-logo");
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
        chat.project_id = None;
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

#[test]
fn library_keyboard_targets_one_file_and_cancel_restores_its_trigger() {
    headless(|| {
        let mut root = Root::new();
        root.app.nav.screen = Screen::Library;
        root.app.conn.phase = ConnPhase::Ready;
        root.app.client = Some(crate::api::Client::new("http://localhost".into(), "test".into()));
        root.app.health = Some(crate::api::dto::HealthResponse {
            artifact_library: true,
            library_v2: true,
            ..Default::default()
        });
        for id in ["one", "two"] {
            root.app.library.entries.push(serde_json::from_value(serde_json::json!({
                "id": id, "storage_mode": "managed_blob", "artifact_id": id,
                "display_name": "同名.txt", "mime_type": "text/plain", "byte_len": 123,
                "created_at_ms": 1, "updated_at_ms": 1
            })).unwrap());
        }
        let mut rt = Runtime::new(root, view, tokens::WINDOW_MIN, Env::new(false, 1.5));
        settle(&mut rt);
        rt.update(|_, tx| tx.focus("library-more-one", true));
        settle(&mut rt);
        key(&mut rt, Key::Enter);
        key(&mut rt, Key::Tab);
        assert_eq!(rt.presented_focus_key(), Some("library-rename-one"));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.presented_focus_key(), Some("library-rename-input-one"));
        key(&mut rt, Key::Escape);
        assert_eq!(rt.presented_focus_key(), Some("library-more-one"));
        key(&mut rt, Key::Text(" ".into()));
        rt.click("library-delete-one");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("library-cancel-one"));
        key(&mut rt, Key::Enter);
        assert_eq!(rt.presented_focus_key(), Some("library-more-one"));
        rt.click("library-more-two");
        settle(&mut rt);
        rt.click("library-delete-two");
        settle(&mut rt);
        assert_eq!(rt.presented_focus_key(), Some("library-cancel-two"));
        assert!(rt.presented("library-delete-confirm-one").is_none());
        key(&mut rt, Key::Escape);
        assert_eq!(rt.presented_focus_key(), Some("library-more-two"));
        assert!(rt.state.app.library.action.is_none());
    });
}

#[test]
fn table_only_reply_remains_interactive_after_hydration() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        let node = root.app.preview.as_mut().unwrap().nodes.last_mut().unwrap();
        node.content_text.clear();
        node.preview_text.clear();
        node.metadata = serde_json::json!({"openui_blocks": 1});
        let doc = crate::api::dto::OpenUiDocument {
            doc_id: "only-table".into(),
            owner_kind: "chat_node".into(),
            chat_id: Some(node.chat_id.clone()),
            branch_id: Some(node.branch_id.clone()),
            node_id: Some(node.id.clone()),
            work_id: None,
            title: String::new(),
            surface: "inline".into(),
            library_id: "openo1-core".into(),
            library_version: "1.0.0".into(),
            source_text: r#"root = Card("变化", "", [Table([{"key":"变化量"}], [{"变化量":4},{"变化量":-8}])])"#.into(),
            state_json: "{}".into(),
            saved_queries_json: "{}".into(),
            revision: 1,
            source_revision: 1,
            state_revision: 1,
            archived: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);
        rt.update(move |root, _| {
            root.ui.openui.ensure_doc(&doc.doc_id, &doc, None);
            root.app.openui.upsert(doc);
        });
        settle(&mut rt);
        let first = "oui-only-table-root#c1-r-0";
        let second = "oui-only-table-root#c1-r-1";
        let sort = "oui-only-table-root#c1-sort-0";
        reachable(&rt, sort);
        assert!(rect(&rt, first)[1] < rect(&rt, second)[1]);
        rt.click(sort);
        settle(&mut rt);
        assert!(rect(&rt, first)[1] > rect(&rt, second)[1]);
        assert_eq!(rt.state.ui.openui.docs["only-table"].local_state_version, 0);
    });
}

#[test]
fn panel_swap_stays_beside_stage_panel_toggles_without_expanding_and_disables_when_narrow() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.prefs.right_collapsed = true;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);

        // Visible immediately right of stage-panel even while panel is closed.
        reachable(&rt, "panel-swap");
        inside(&rt, "panel-swap", "chrome");
        assert!(rect(&rt, "stage-panel")[0] + rect(&rt, "stage-panel")[2] <= rect(&rt, "panel-swap")[0] + 0.5);
        assert!(rt.presented("right-header").is_none());

        // Clicking swap while closed toggles preference and collapses sidebar WITHOUT opening panel.
        rt.click("panel-swap");
        settle(&mut rt);
        assert!(rt.state.app.prefs.display.panel_swapped);
        assert!(rt.state.app.prefs.right_collapsed);
        assert!(rt.state.app.prefs.sidebar_collapsed);

        // Narrow window (<1000) keeps panel-swap visible but disabled.
        rt.set_viewport(tokens::WINDOW_MIN, 1.0);
        settle(&mut rt);
        assert!(rt.presented("panel-swap").is_some());
        disabled_button(&rt, "panel-swap", "窗口较窄时无法切换工作面板位置");

        // Clicking swap with an open panel (including wide Workspace) must NEVER move or bounce panel-swap.
        let mut insets = rune::ChromeInsets::default();
        insets.trailing = 138.0;
        insets.height = 52.0;
        rt.set_chrome_insets(insets);
        for (width, tab) in [
            (1280.0, RightTab::Work),
            (1280.0, RightTab::Editor),
            (1080.0, RightTab::Editor),
            (1000.0, RightTab::Work),
        ] {
            rt.update(|root, _| {
                root.app.prefs.right_collapsed = false;
                root.app.prefs.sidebar_collapsed = false;
                root.app.prefs.display.panel_swapped = false;
                root.app.nav.right_tab = tab;
            });
            rt.set_viewport((width, 760.0), 1.0);
            settle(&mut rt);
            let before = rect(&rt, "panel-swap");
            rt.click("panel-swap");
            for frame in 0..20 {
                rt.frame(1.0 / 60.0);
                let now = rect(&rt, "panel-swap");
                assert!(
                    (now[0] - before[0]).abs() <= 0.5 && (now[1] - before[1]).abs() <= 0.5,
                    "panel-swap moved at {width} {tab:?} frame {frame}: before={before:?} now={now:?}"
                );
            }
            settle(&mut rt);
            let after = rect(&rt, "panel-swap");
            assert!(
                (after[0] - before[0]).abs() <= 0.5 && (after[1] - before[1]).abs() <= 0.5,
                "panel-swap settled elsewhere at {width} {tab:?}: before={before:?} after={after:?}"
            );
        }
    });
}

#[test]
fn sidebar_more_menu_is_root_vertical_without_duplicate_rename_and_memory_la2_is_read_only() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        root.app.conn.phase = ConnPhase::Ready;
        root.app.client = Some(crate::api::Client::new("http://localhost".into(), "fixture".into()));
        let preview = root.app.preview.take().unwrap();
        root.app.projects = preview.projects;
        root.app.chats = preview.chats;
        let chat_id = root.app.chats[0].id.clone();
        root.app.nav.project_id = root.app.chats[0].project_id.clone();
        root.app.nav.unassigned_only = false;
        let mut rt = Runtime::new(root, view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
        settle(&mut rt);

        let row_rect = rect(&rt, &format!("chat-{chat_id}"));
        rt.pointer_move(row_rect[0] + 20.0, row_rect[1] + row_rect[3] / 2.0);
        settle(&mut rt);
        rt.click(&format!("会话-actions-{chat_id}"));
        settle(&mut rt);
        reachable(&rt, "sidebar-actions");
        assert!(rt.presented("sidebar-rename").is_none(), "rename input must stay hidden until clicked");
        for expected in ["sidebar-pin", "sidebar-rename-action", "sidebar-fork", "sidebar-open-window", "sidebar-archive", "sidebar-delete"] {
            reachable(&rt, expected);
        }
        // Verify vertical stacking (each next row sits strictly below the previous).
        assert!(rect(&rt, "sidebar-rename-action")[1] > rect(&rt, "sidebar-pin")[1]);
        assert!(rect(&rt, "sidebar-open-window")[1] > rect(&rt, "sidebar-fork")[1]);
        assert!(rect(&rt, "sidebar-delete")[1] > rect(&rt, "sidebar-archive")[1]);

        // Excluded options must not appear.
        assert!(rt.find_all_by_role("menuitem", "分享").is_empty());
        assert!(rt.find_all_by_role("menuitem", "标记为未读").is_empty());

        // Modified keys (Ctrl+R / Shift+P) must not fire scoped menu shortcuts.
        rt.key(KeyEvent {
            key: Key::Text("r".into()),
            mods: Mods {
                ctrl: true,
                cmd: true,
                ..Mods::default()
            },
        });
        rt.key(KeyEvent {
            key: Key::Text("p".into()),
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        });
        settle(&mut rt);
        assert!(rt.presented("sidebar-rename").is_none());
        assert!(rt.presented("sidebar-actions").is_some());

        // Scoped shortcut R opens rename input without modifiers while menu is open.
        key(&mut rt, Key::Text("r".into()));
        assert!(rt.presented("sidebar-rename").is_some(), "pressing R while menu is open must enter rename mode");
        // While renaming, pressing A must not trigger archive shortcut.
        key(&mut rt, Key::Text("a".into()));
        assert!(rt.presented("sidebar-rename").is_some());
        key(&mut rt, Key::Escape);
        settle(&mut rt);

        // Clicking 重命名 also switches into rename input mode.
        rt.pointer_move(row_rect[0] + 20.0, row_rect[1] + row_rect[3] / 2.0);
        settle(&mut rt);
        rt.click(&format!("会话-actions-{chat_id}"));
        settle(&mut rt);
        rt.click("sidebar-rename-action");
        settle(&mut rt);
        reachable(&rt, "sidebar-rename");
        key(&mut rt, Key::Escape);
        settle(&mut rt);

        // Delete confirm state blocks scoped R/P/A shortcuts.
        rt.pointer_move(row_rect[0] + 20.0, row_rect[1] + row_rect[3] / 2.0);
        settle(&mut rt);
        rt.click(&format!("会话-actions-{chat_id}"));
        settle(&mut rt);
        rt.click("sidebar-delete");
        settle(&mut rt);
        assert!(rt.presented("sidebar-delete-confirm").is_some());
        key(&mut rt, Key::Text("r".into()));
        assert!(rt.presented("sidebar-rename").is_none());
        key(&mut rt, Key::Escape);
        settle(&mut rt);

        // Temporary chat menu (defensive guard if invoked directly) hides move-to-project and do-not-remember.
        let mut temp_chat = rt.state.app.chats[0].clone();
        temp_chat.id = "chat_tmp_menu_test".into();
        temp_chat.temporary = true;
        temp_chat.project_id = None;
        temp_chat.do_not_remember = true;
        rt.update(|root, _| {
            root.app.chats.insert(0, temp_chat);
            root.ui.sidebar_menu_chat = Some("chat_tmp_menu_test".into());
        });
        settle(&mut rt);
        assert!(rt.presented("sidebar-actions").is_some());
        assert!(rt.presented("sidebar-fork").is_some());
        assert!(rt.presented("sidebar-open-window").is_some());
        assert!(rt.presented("move-chat").is_none(), "temporary chat cannot move to project");
        assert!(rt.presented("sidebar-do-not-remember").is_none(), "temporary chat cannot toggle do_not_remember");
        key(&mut rt, Key::Escape);
        settle(&mut rt);

        // Project menu also renders as a root-level vertical menu without duplicate rename input.
        let project_id = rt.state.app.projects[0].id.clone();
        rt.update(move |root, _| {
            root.ui.sidebar_menu_project = Some(project_id.clone());
        });
        settle(&mut rt);
        assert!(rt.presented("sidebar-actions").is_some());
        assert!(rt.presented("sidebar-rename").is_none());
        assert!(rect(&rt, "sidebar-rename-action")[1] > rect(&rt, "sidebar-pin")[1]);
        assert!(rect(&rt, "sidebar-delete")[1] > rect(&rt, "sidebar-archive")[1]);
        key(&mut rt, Key::Text("r".into()));
        assert!(rt.presented("sidebar-rename").is_some());
        key(&mut rt, Key::Escape);
        settle(&mut rt);

        // Settings -> Memory: L-A2 shows search + refresh + delete, no create/edit form.
        rt.update(|root, _| {
            root.app.nav.screen = Screen::Settings;
            root.app.nav.settings_tab = crate::app::state::SettingsTab::Memory;
            root.app.memory.entries.push(crate::api::dto::MemoryEntry {
                id: "mem_a2_1".into(),
                chain_id: "ch_1".into(),
                previous_version_id: None,
                track: crate::api::dto::MemoryTrack::Active,
                layer: crate::api::dto::MemoryLayer::LA2,
                status: crate::api::dto::MemoryStatus::Active,
                version: 1,
                user_locked: false,
                anchor_handle: "mem:a2_1".into(),
                title: "t".into(),
                summary_text: "用户偏好深入且有推理过程的中文回答。".into(),
                detail_text: String::new(),
                tags: Vec::new(),
                source_chat_id: None,
                source_node_range: None,
                confidence_bps: 10_000,
                salience_bps: 10_000,
                created_at_ms: 1,
                updated_at_ms: 1,
                last_confirmed_at_ms: 1,
            });
            root.app.memory.entries.push(crate::api::dto::MemoryEntry {
                id: "mem_a2_2".into(),
                chain_id: "ch_2".into(),
                previous_version_id: None,
                track: crate::api::dto::MemoryTrack::Active,
                layer: crate::api::dto::MemoryLayer::LA2,
                status: crate::api::dto::MemoryStatus::Active,
                version: 1,
                user_locked: false,
                anchor_handle: "mem:a2_2".into(),
                title: "兜底标题".into(),
                summary_text: "   ".into(),
                detail_text: "回退到详情文本".into(),
                tags: Vec::new(),
                source_chat_id: None,
                source_node_range: None,
                confidence_bps: 10_000,
                salience_bps: 10_000,
                created_at_ms: 2,
                updated_at_ms: 2,
                last_confirmed_at_ms: 2,
            });
        });
        settle(&mut rt);
        reachable(&rt, "memory-search-input");
        reachable(&rt, "memory-refresh");
        reachable(&rt, "memory-delete-mem_a2_1");
        reachable(&rt, "memory-delete-mem_a2_2");
        assert!(rt.find_all_by_role("button", "添加希望 Agent 记住的").is_empty());
        assert!(rt.find_all_by_role("button", "编辑记忆").is_empty());
        rt.update(|root, _| {
            root.ui.memory_query = rune::TextEdit::new("详情文本");
        });
        settle(&mut rt);
        assert!(rt.presented("memory-entry-mem_a2_1").is_none());
        assert!(rt.presented("memory-entry-mem_a2_2").is_some());
    });
}
