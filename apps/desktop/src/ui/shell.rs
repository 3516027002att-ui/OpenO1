//! Application frame. The open/closed state belongs to the user. Docking,
//! the width of the inspector and the placement of the sidebar are derived
//! from the available logical size, including Rune's UI zoom.
use crate::api::dto::DesktopLeaseState;
use crate::app::{Command, ConnPhase, Screen, ToastKind};
use crate::ui::{
    Root, adapter, icons, motion, right_panel, sidebar, stage, tokens, widgets, workdesk,
};
use rune::{Cx, El, Key, Tx, col, el, row, text, text_input};
use std::path::PathBuf;

mod navigation;
mod toolbar;
use navigation::{History, travel};
pub(super) use navigation::{
    go, new_chat, temporary_chat, new_work, open_chat, open_work, open_work_in_panel, remember,
    restoring_chat, select_scope, select_task_in_panel, select_work_scope, show_panel,
    toggle_right, work_started,
};
use toolbar::Menu;
pub(super) use toolbar::{preferences_menu, scope_menu};
#[cfg(all(test, debug_assertions))]
mod layout_tests;

/// Open the live queue, even if the count has changed since the last frame.
pub(crate) fn open_approvals(root: &mut Root, tx: &mut Tx) {
    show_panel(root, crate::app::RightTab::Approvals);
    if let Some(first) = root.app.visible_approvals().first() {
        tx.scroll_into_view_in("approvals-tab", format!("approval-{}", first.approval_id));
    }
}

#[derive(Default)]
pub struct ShellUi {
    history: History,
    /// Discard pending automatic navigation after a manual page or tab change.
    pub(super) navigation_id: u64,
    menu: Option<Menu>,
    pub(super) project_form: bool,
    pub(super) projects_folded: bool,
    pub(super) chats_folded: bool,
    pub(super) query: rune::TextEdit,
    pub(super) searching: bool,
    pub(super) moving_chat: bool,
    pub(super) drag_width: Option<f32>,
    panel_drag_width: Option<f32>,
    pub(super) mode_drag: Option<f32>,
}

#[derive(Clone, Copy)]
struct Layout {
    left: f32,
    stage: f32,
    panel: f32,
    drawer: bool,
    swapped: bool,
    compact: bool,
    left_limit: f32,
}

impl Layout {
    fn for_window(root: &Root, width: f32, caption_width: f32) -> Self {
        use tokens::*;
        let prefs = &root.app.prefs;
        // Keep the centered compact tabs, panel and navigation buttons out
        // of the native caption area even when the sidebar is dragged wide.
        let min_stage = (STAGE_MIN_W + COMPRESS_ICON_W).max(2.0 * (caption_width + 152.0));
        let left_limit = (width - min_stage).clamp(SIDEBAR_W, SIDEBAR_MAX_W);
        let desired = root
            .ui
            .shell
            .drag_width
            .or_else(|| prefs.display.sidebar_width.map(f32::from))
            .unwrap_or(SIDEBAR_W)
            .clamp(SIDEBAR_W, left_limit);
        let mut left =
            if prefs.sidebar_collapsed || width < SIDEBAR_W + min_stage {
                0.0
            } else {
                desired
            };
        // All tabs share the same preferred width. A smaller window may
        // temporarily constrain it or show a drawer without changing it.
        let room = width - left - DOCK_STAGE_W;
        let drawer = !prefs.right_collapsed && room < RIGHT_MIN_W;
        if drawer {
            left = 0.0;
        }
        let compact = width < COMPRESS_COLLAPSE_BELOW || drawer;
        let panel = if prefs.right_collapsed {
            0.0
        } else if drawer {
            (width * 0.44).round().clamp(340.0, RIGHT_MAX_W)
                .min((width - STAGE_MIN_W - COMPRESS_ICON_W).max(0.0))
        } else {
            root.ui.shell.panel_drag_width
                .or_else(|| prefs.display.right_panel_width.map(f32::from))
                .unwrap_or_else(|| (width * 0.36).round().clamp(RIGHT_MIN_W, RIGHT_MAX_W))
                .clamp(RIGHT_MIN_W, room)
        };
        let swapped = !drawer && prefs.display.panel_swapped;
        Self {
            left,
            panel,
            drawer,
            swapped,
            compact,
            stage: (width - left - panel).max(0.0),
            left_limit,
        }
    }
}

pub fn view(root: &Root, cx: &mut Cx<Root>) -> El {
    let display = motion::apply_preferences(root, cx);
    tokens::with_display_preferences(display, || {
        // This window uses light surfaces even when Windows is in dark mode.
        cx.caption_color(tokens::tokens().text);
        let frame = shell(
            root,
            cx.window_width(),
            cx.window_height(),
            cx.chrome_insets(),
        );
        match crate::ui::annotations::toolbar(root, cx) {
            Some(toolbar) => frame.child(toolbar),
            None => frame,
        }
    })
}

fn shell(root: &Root, width: f32, height: f32, insets: rune::ChromeInsets) -> El {
    let t = tokens::tokens();
    let layout = Layout::for_window(root, width, insets.trailing);
    #[cfg(all(debug_assertions, feature = "perf"))]
    crate::perf::record_view(root, layout.panel > 0.0);
    let mut panes = row()
        .key("panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .motion(motion::container());
    if layout.left > 0.0 {
        panes = panes.child(sidebar::view(root, layout.left));
    }
    let stage_el = stage::view(root, layout.stage, layout.compact, height);
    if layout.panel > 0.0 && layout.swapped {
        let pane = right_panel::view(root, layout.panel, height, false, true);
        panes = panes
            .child(motion::drawer(pane))
            .child(stage_el)
            .child(panel_resizer(root, layout));
    } else {
        panes = panes.child(stage_el);
        if layout.panel > 0.0 {
            let pane = right_panel::view(root, layout.panel, height, layout.drawer, false);
            panes = if layout.drawer {
                panes
                    .child(el().key("drawer-reserved").w(layout.panel).h_full())
                    .child(motion::drawer(
                        pane.key("right-drawer")
                            .role("region")
                            .label("工作面板")
                            .pin(None, Some(0.0), Some(0.0), Some(0.0))
                            .hit()
                            .raise(),
                    ))
            } else {
                panes
                    .child(motion::drawer(pane))
                    .child(panel_resizer(root, layout))
            };
        }
    }
    if layout.left > 0.0 {
        panes = panes.child(resizer(root, layout));
    }
    let mut shell = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.sidebar_bg)
        .on_menu_shortcut(move |root: &mut Root, event, tx| {
            let basic = !event.mods.shift && !event.mods.alt;
            match event.key {
                Key::Command('b') if basic => toggle_sidebar(root, layout.drawer),
                Key::Command('\\') if basic => toggle_right(root),
                Key::Command('n') if basic && root.app.nav.screen == Screen::Work => new_work(root, tx),
                Key::Command('n') if basic => new_chat(root),
                Key::Command('t') if event.mods.shift && !event.mods.alt
                    && crate::ui::editor::reopen(root) => {}
                Key::Command('s') if !event.mods.alt
                    && crate::ui::editor::save_active(root, event.mods.shift, tx) => {}
                Key::Text(ref key) if event.mods == rune::Mods::ALT
                    && key.eq_ignore_ascii_case("z") && crate::ui::editor::toggle_wrap(root) => {}
                Key::Command('o') if basic => crate::ui::editor::pick_files(root, tx),
                Key::Command('o') if event.mods.shift && !event.mods.alt => crate::ui::editor::pick_folder(root, tx),
                Key::Command('f') if event.mods.shift && !event.mods.alt => crate::ui::editor::search(root, tx),
                Key::Command('`') if basic => crate::ui::editor::terminal(root, tx),
                Key::Command('k') if basic => sidebar::search(root, tx),
                Key::Command('f')
                    if basic
                        && root.app.nav.screen == Screen::Chat
                        && root.app.has_chat_surface() =>
                {
                    toggle_find(root)
                }
                Key::Command('1') if basic => go(root, Screen::Chat, tx),
                Key::Command('2') if basic => go(root, Screen::Work, tx),
                Key::Command(',') if basic => go(root, Screen::Settings, tx),
                Key::Escape if event.mods == rune::Mods::NONE && crate::ui::slash::dismiss(root) => {}
                Key::Escape => return handle_escape(root, layout.drawer),
                _ => return false,
            }
            true
        })
        .on_drop_files(|root: &mut Root, paths: &[PathBuf], tx: &mut Tx| {
            root.ui.file_drag = false;
            crate::ui::editor::drop_paths(root, paths, tx);
        })
        .child(toolbar::chrome(root, layout, insets));
    if let Some(notice) = notice(root) {
        shell = shell.child(notice);
    }
    if !matches!(root.app.lease, DesktopLeaseState::Free) {
        shell = shell.child(lease_bar(root));
    }
    shell = shell.child(panes).child(overlays(root));
    if let Some(commands) = crate::ui::slash::popup(root) {
        shell = shell.child(commands);
    }
    if let Some(tooltip) = crate::ui::composer::context_tooltip(root) {
        shell = shell.child(tooltip);
    }
    if let Some(tooltip) = crate::ui::composer::work_context_tooltip(root) {
        shell = shell.child(tooltip);
    }
    if let Some(popup) = workdesk::permissions::popup(root) {
        shell = shell.child(popup);
    }
    if root.ui.shortcuts_open {
        shell = shell
            .child(shortcuts_panel(root, height).modal(true, |root: &mut Root| root.ui.shortcuts_open = false));
    }
    if root.ui.screenshot_menu_open {
        shell = shell.child(
            screenshot_menu(root)
                .modal(true, |root: &mut Root| root.ui.screenshot_menu_open = false),
        );
    }
    if root.ui.tree_modal_open {
        shell = shell.child(
            tree_modal(root, layout.left, height)
                .modal(true, |root: &mut Root| root.ui.tree_modal_open = false),
        );
    }
    if root.ui.shell.project_form {
        shell = shell.child(sidebar::project_form(root, width, height));
    }
    if let Some(menu) = root.ui.shell.menu {
        shell = shell.child(toolbar::popup(root, menu, layout, insets, height));
    }
    shell
}

fn resizer(root: &Root, layout: Layout) -> El {
    let t = tokens::tokens();
    let resizing = root.ui.shell.drag_width.is_some();
    el().key("resize-sidebar")
        .w(16.0)
        .pin(Some(layout.left - 8.0), Some(0.0), None, Some(0.0))
        .role("separator")
        .label("拖动调整侧栏，双击恢复默认宽度")
        .hit()
        .raise()
        .center()
        .cursor(rune::Cursor::ResizeColumn)
        .hover(t.text.alpha(0.035))
        .child(
            el().w(1.0)
                .h_full()
                .fill(if resizing { t.accent } else { t.separator }),
        )
        .on_drag(move |root: &mut Root, drag, tx| {
            use rune::Phase;
            if root.app.prefs.display_loading {
                return;
            }
            if drag.phase == Phase::Down {
                drag.data = layout.left;
            }
            let next = (drag.data + drag.dx).clamp(tokens::SIDEBAR_W, layout.left_limit);
            tx.instant();
            if drag.phase == Phase::Up {
                root.ui.shell.drag_width = None;
                if !drag.cancelled() {
                    let current = root.app.prefs.display.sidebar_width;
                    let end = if drag.clicks == 2 || next.round() == tokens::SIDEBAR_W {
                        None
                    } else {
                        Some(next.round() as u16)
                    };
                    if current != end {
                        root.app.prefs.display.sidebar_width = end;
                        adapter::display::save(root);
                    }
                }
            } else {
                root.ui.shell.drag_width = Some(next);
            }
        })
}

fn panel_resizer(root: &Root, layout: Layout) -> El {
    let t = tokens::tokens();
    // The panel already paints its 1 pt leading rule. Give it a wider
    // target without taking space from the stage or shifting the title.
    let mut grip = el()
        .key("resize-right-panel")
        .w(12.0)
        .role("separator")
        .label("拖动调整工作面板宽度，双击恢复自动宽度")
        .hit()
        .raise()
        .center()
        .cursor(rune::Cursor::ResizeColumn)
        .hover(t.text.alpha(0.045));
    grip = if layout.swapped {
        grip.pin(Some(layout.left + layout.panel - 6.0), Some(0.0), None, Some(0.0))
    } else {
        grip.pin(None, Some(0.0), Some(layout.panel - 6.0), Some(0.0))
    };
    if root.ui.shell.panel_drag_width.is_some() {
        grip = grip.child(el().w(2.0).h_full().fill(t.accent));
    }
    grip.on_drag(move |root: &mut Root, drag, tx| {
        use rune::Phase;
        if root.app.prefs.display_loading {
            return;
        }
        if drag.phase == Phase::Down {
            drag.data = layout.panel;
        }
        let limit = (layout.stage + layout.panel - tokens::DOCK_STAGE_W).max(tokens::RIGHT_MIN_W);
        let delta = if layout.swapped { drag.dx } else { -drag.dx };
        let next = (drag.data + delta).clamp(tokens::RIGHT_MIN_W, limit);
        tx.instant();
        if drag.phase != Phase::Up {
            root.ui.shell.panel_drag_width = Some(next);
            return;
        }
        root.ui.shell.panel_drag_width = None;
        if drag.cancelled() || root.app.prefs.right_collapsed {
            return;
        }
        let end = if drag.clicks == 2 && drag.dx.abs() <= 4.0 {
            None
        } else if next.round() == drag.data.round() {
            // A single click or a drag against a limit must not freeze the
            // automatic width or discard a wider preference on a small screen.
            return;
        } else {
            Some(next.round() as u16)
        };
        if root.app.prefs.display.right_panel_width != end {
            root.app.prefs.display.right_panel_width = end;
            adapter::display::save(root);
        }
    })
}

pub(super) fn toggle_find(root: &mut Root) {
    root.ui.find_open = !root.ui.find_open;
    root.ui.find_match_index = 0;
}

fn toggle_sidebar(root: &mut Root, drawer: bool) {
    if drawer {
        crate::ui::editor::stop_preview(root);
        root.app.prefs.right_collapsed = true;
        root.app.prefs.sidebar_collapsed = false;
    } else {
        root.app.prefs.sidebar_collapsed = !root.app.prefs.sidebar_collapsed;
    }
    root.ui.shell.menu = None;
}

fn handle_escape(root: &mut Root, drawer: bool) -> bool {
    let ui = &mut root.ui;
    if ui.shell.menu.take().is_some() {
        return true;
    }
    if ui.shortcuts_open {
        ui.shortcuts_open = false;
    } else if ui.tree_modal_open {
        ui.tree_modal_open = false;
    } else if ui.screenshot_menu_open {
        ui.screenshot_menu_open = false;
    } else if ui.compose.dismiss() || ui.workspace.dismiss() {
        return true;
    } else if ui.sidebar_menu_project.is_some() || ui.sidebar_menu_chat.is_some() {
        sidebar::close_actions(root);
    } else if ui.shell.project_form {
        ui.shell.project_form = false;
    } else if ui.shell.searching {
        ui.shell.searching = false;
    } else if ui.editing_node.take().is_some() {
        ui.edit_draft = rune::TextEdit::new("");
    } else if ui.worker_steer_target.take().is_some() {
        return true;
    } else if ui.find_open && root.app.nav.screen == Screen::Chat {
        toggle_find(root);
    } else if crate::ui::questions::collapse(root) {
        return true;
    } else if drawer {
        crate::ui::editor::stop_preview(root);
        root.app.prefs.right_collapsed = true;
    } else if root.ui.pending_quote.take().is_some() || root.ui.node_menu_open.take().is_some() {
        return true;
    } else if root.app.nav.screen == Screen::Chat
        && let Some(turn_id) = root.app.visible_live().filter(|l| l.active).and_then(|l| l.turn_id.clone())
        && let Some(chat_id) = root.app.chat.chat_id.clone()
    {
        adapter::dispatch(root, Command::Interrupt { chat_id, turn_id });
    } else {
        return false;
    }
    true
}

fn notice(root: &Root) -> Option<El> {
    use crate::api::error::ConnectionIssue;

    let conn = &root.app.conn;
    let t = tokens::tokens();
    let syncing = conn.resync_pending.is_some();
    let (label, retry, color) = if syncing && (conn.resync_in_flight || conn.resync_retry_at_ms == 0) {
        ("正在同步消息和任务…", None, t.text_secondary)
    } else {
        match conn.phase {
            ConnPhase::Ready if !syncing => return None,
            ConnPhase::Idle | ConnPhase::Connecting if !syncing => (
                if conn.daemon_generation == 0 { "正在连接本机服务…" } else { "正在恢复连接…" },
                None,
                t.text_secondary,
            ),
            _ => {
                let issue = if conn.phase == ConnPhase::Unauthorized {
                    ConnectionIssue::Unauthorized
                } else {
                    conn.last_error.unwrap_or(ConnectionIssue::Interrupted)
                };
                let label = match issue {
                    ConnectionIssue::Interrupted | ConnectionIssue::Service if syncing =>
                        "同步消息和任务时遇到问题，稍后会自动重试。",
                    _ => issue.message(),
                };
                let color = if issue == ConnectionIssue::Unauthorized { t.error } else { t.warn };
                (label, Some(if syncing { "重新同步" } else { "重新连接" }), color)
            }
        }
    };
    let label = if retry.is_some() {
        format!("{label} 草稿保留在当前窗口。")
    } else {
        label.to_owned()
    };
    let mut line = row()
        .key("connection-banner")
        .role("status")
        .w_full()
        .items_center()
        .gap(10.0)
        .px(16.0)
        .min_h(34.0)
        .fill(t.bg.mix(color, 0.045))
        .child(icons::icon(
            if retry.is_some() { "offline" } else { "clock" },
            15.0,
            color,
        ))
        .child(
            text(label)
                .font(tokens::body())
                .color(color)
                .min_w(0.0)
                .grow(1.0)
                .wrap(),
        );
    if let Some(action) = retry {
        line = line.child(
            widgets::button(action, widgets::Tone::Ghost, |root| {
                adapter::dispatch(root, Command::Connect)
            })
            .key("conn-retry"),
        );
    }
    Some(line)
}

fn lease_bar(root: &Root) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("lease")
        .w_full()
        .min_h(36.0)
        .items_center()
        .gap(8.0)
        .px(16.0);
    let DesktopLeaseState::EmergencyStopped { stop_id, .. } = &root.app.lease else {
        return bar.fill(t.bg.mix(t.warn, 0.055)).child(
            text("后台任务正在控制桌面    Ctrl + Alt + Esc 可立即急停")
                .font(tokens::body())
                .color(t.warn),
        );
    };
    bar = bar
        .fill(t.diff_del_bg)
        .child(
            text("桌面控制已急停")
                .role("status")
                .font(tokens::body())
                .color(t.error),
        )
        .child(el().grow(1.0));
    if stop_id.trim().is_empty() {
        return bar.child(widgets::caption("请更新本机服务后复位"));
    }
    if root.app.reset_pending {
        return bar.child(widgets::caption("正在复位…"));
    }
    if !workdesk::online(root) || root.app.lease_stale {
        return bar.child(widgets::caption("同步状态后可复位"));
    }
    let generation = root.app.lease_generation;
    let checked = root.ui.reset_ack == Some(generation);
    bar = bar.child(
        widgets::chip(
            if checked {
                "已完成人工检查"
            } else {
                "我已完成人工检查"
            },
            checked,
            move |root| {
                if generation == root.app.lease_generation {
                    root.ui.reset_ack =
                        (root.ui.reset_ack != Some(generation)).then_some(generation);
                }
            },
        )
        .role("checkbox")
        .key("reset-ack"),
    );
    if checked {
        bar = bar.child(
            widgets::button("复位", widgets::Tone::Secondary, move |root| {
                if generation == root.app.lease_generation {
                    adapter::dispatch(root, Command::ResetEmergencyStop);
                }
            })
            .key("reset-stop"),
        );
    }
    bar
}

fn overlays(root: &Root) -> El {
    let mut layer = col()
        .key("overlays")
        .pin(
            Some(12.0),
            Some(tokens::CHROME_H + 8.0),
            Some(12.0),
            None,
        )
        .gap(tokens::S2)
        .items_end()
        .raise();
    if root.ui.file_drag && matches!(root.app.nav.screen, Screen::Chat | Screen::Work) {
        layer = layer.child(
            widgets::banner(
                "松开以添加附件并在右侧打开",
                widgets::Tone::Primary,
            )
            .key("overlay-file-drag"),
        );
    }
    if !root.app.toasts.is_empty() {
        layer = layer.child(widgets::toasts(root));
    }
    layer
}

fn screenshot_menu(root: &Root) -> El {
    let t = tokens::tokens();
    let panel = col()
        .key("screenshot-menu")
        .role("dialog")
        .label("截图选项")
        .pin(None, Some(tokens::CHROME_H + tokens::S2), Some(tokens::S4), None)
        .w(300.0)
        .hit()
        .raise()
        .on_escape(|root: &mut Root, _| root.ui.screenshot_menu_open = false)
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_LG)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .items_center()
                .child(widgets::section_title("截图方式"))
                .child(el().grow(1.0))
                .child(widgets::button("关闭", widgets::Tone::Ghost, |root| {
                    root.ui.screenshot_menu_open = false;
                })),
        )
        .child(motion::popover_item(
            widgets::button("主屏幕截图", widgets::Tone::Primary, |root| {
                root.ui.screenshot_menu_open = false;
                adapter::dispatch(root, Command::CaptureScreen);
            })
            .w_full(),
            0,
        ))
        .child(motion::popover_item(
            widgets::button("全虚拟桌面（多屏）", widgets::Tone::Secondary, |root| {
                root.ui.screenshot_menu_open = false;
                adapter::capture_virtual_screen(root);
            })
            .w_full(),
            1,
        ))
        .child(motion::popover_item(
            col()
                .w_full()
                .gap(tokens::S1)
                .child(widgets::caption("指定区域（物理像素 x, y, w, h）"))
                .child(
                    row()
                        .w_full()
                        .gap(tokens::S1)
                        .child(region_input(&root.ui.screenshot_region_x, "x", |u| &mut u.screenshot_region_x))
                        .child(region_input(&root.ui.screenshot_region_y, "y", |u| &mut u.screenshot_region_y))
                        .child(region_input(&root.ui.screenshot_region_w, "w", |u| &mut u.screenshot_region_w))
                        .child(region_input(&root.ui.screenshot_region_h, "h", |u| &mut u.screenshot_region_h)),
                )
                .child(widgets::button("截取区域", widgets::Tone::Secondary, |root| {
                    let x = root.ui.screenshot_region_x.text.trim().parse::<i32>();
                    let y = root.ui.screenshot_region_y.text.trim().parse::<i32>();
                    let w = root.ui.screenshot_region_w.text.trim().parse::<u32>();
                    let h = root.ui.screenshot_region_h.text.trim().parse::<u32>();
                    match (x, y, w, h) {
                        (Ok(x), Ok(y), Ok(w), Ok(h)) if w > 0 && h > 0 => {
                            root.ui.screenshot_menu_open = false;
                            adapter::capture_region_screen(root, x, y, w, h);
                        }
                        _ => root.app.toast(ToastKind::Warning, "请输入有效的区域坐标与正整数宽高"),
                    }
                })),
            2,
        ))
        .child(widgets::caption("说明：GDI 截图会包含当前屏幕可见窗口（包括本窗口），如需避开请先最小化或使用 Ctrl+Alt+S。").wrap());
    motion::popover(panel)
}

fn region_input(
    edit: &rune::TextEdit,
    placeholder: &'static str,
    select: fn(&mut crate::ui::state::UiState) -> &mut rune::TextEdit,
) -> El {
    let t = tokens::tokens();
    text_input(edit, tokens::caption())
        .label(placeholder)
        .placeholder(placeholder, t.text_tertiary)
        .color(t.text)
        .h(24.0)
        .px(tokens::S1)
        .radius(tokens::RADIUS_SM)
        .fill(t.bg)
        .grow(1.0)
        .min_w(0.0)
        .on_edit(move |root: &mut Root| select(&mut root.ui))
}

fn tree_modal(root: &Root, left: f32, height: f32) -> El {
    let t = tokens::tokens();
    let mut panel = col()
        .key("tree-modal")
        .role("dialog")
        .label("分支总览")
        .pin(
            Some(left + tokens::S3),
            Some(tokens::CHROME_H),
            None,
            None,
        )
        .w(420.0)
        .max_h((height - 100.0).clamp(180.0, 520.0))
        .hit()
        .raise()
        .on_escape(|root: &mut Root, _| root.ui.tree_modal_open = false)
        .padding(tokens::S4)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_LG)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .items_center()
                .child(widgets::section_title("会话分支树"))
                .child(el().grow(1.0))
                .child(widgets::button("关闭", widgets::Tone::Ghost, |root| {
                    root.ui.tree_modal_open = false;
                })),
        );
    let mut body = col()
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .gap(tokens::S1)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    let Some(tree) = &root.app.chat.tree else {
        body = body.child(widgets::empty_state(
            "暂无分支数据",
            "打开会话后将自动加载会话树",
        ));
        return motion::popover(panel.child(body));
    };
    let chat_id = tree.chat_id.clone();
    let active = tree.active_branch_id.as_str();
    for (index, branch) in tree.branches.iter().enumerate() {
        let is_active = branch.branch_id == active;
        let count = tree
            .nodes
            .iter()
            .filter(|n| n.branch_id == branch.branch_id)
            .count();
        let bid = branch.branch_id.clone();
        let cid = chat_id.clone();
        let leaf_preview = tree
            .nodes
            .iter()
            .find(|n| n.id == branch.leaf_node_id)
            .map(|n| super::inline_files::preview(root, &n.id, &n.preview_text).chars().take(32).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "（空分支）".into());
        let role_label = match branch.branch_role {
            crate::api::dto::BranchRole::Active => "活动分支",
            crate::api::dto::BranchRole::Superseded => "历史分支",
        };
        body = body.child(motion::popover_item(
            row()
                .key(format!("tree-branch-{bid}"))
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if is_active { t.accent_soft } else { t.bg })
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text(format!(
                                "{role_label} · {}{}",
                                branch.branch_id,
                                if is_active { " · 当前" } else { "" }
                            ))
                            .font(tokens::mono())
                            .color(t.text)
                            .truncate(),
                        )
                        .child(
                            text(format!(
                                "{count} 节点 · 深度 {} · {leaf_preview}",
                                branch.leaf_depth
                            ))
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .truncate(),
                        ),
                )
                .child(if is_active {
                    widgets::caption("激活中")
                } else {
                    widgets::button("切换", widgets::Tone::Secondary, move |root| {
                        root.ui.tree_modal_open = false;
                        adapter::dispatch(
                            root,
                            Command::ActivateBranch {
                                chat_id: cid.clone(),
                                branch_id: bid.clone(),
                            },
                        );
                    })
                }),
            index,
        ));
    }
    panel = panel.child(body);
    motion::popover(panel)
}

fn shortcuts_panel(root: &Root, height: f32) -> El {
    let t = tokens::tokens();
    let key = root.app.prefs.display.send_key;
    let rows = [
        ("Ctrl + N", "新对话或新建任务"),
        ("Ctrl + K", "查找会话"),
        ("Ctrl + 1 / 2", "切换 Chat / Work"),
        (key.shortcut(), "发送消息、指令或启动任务"),
        ("Shift + Enter", if key.enter_newline() { "换行，也可直接按 Enter" } else { "换行" }),
        ("Esc", "中断生成 / 关闭浮层"),
        ("Ctrl + F", "会话内查找"),
        ("Ctrl + O", "在工作区打开文件"),
        ("Ctrl + Shift + O", "打开目录"),
        ("Ctrl + Shift + F", "搜索目录"),
        ("Ctrl + S", "保存编辑稿"),
        ("Ctrl + Shift + S", "编辑稿另存为"),
        ("Ctrl + Shift + T", "恢复最近关闭的草稿"),
        ("Alt + Z", "切换自动换行"),
        ("Ctrl + 反引号", "打开终端"),
        ("Ctrl + B", "折叠左栏"),
        ("Ctrl + \\", "折叠右栏"),
        ("Ctrl + Alt + S", "全局截图"),
        ("Ctrl + Alt + Esc", "全局急停"),
        ("?", "快捷键面板"),
    ];
    let mut panel = col()
        .key("shortcuts")
        .role("dialog")
        .label("快捷键")
        .pin(
            Some(tokens::S4),
            Some(tokens::CHROME_H + tokens::S4),
            None,
            None,
        )
        .w(340.0)
        .max_h((height - tokens::CHROME_H - 2.0 * tokens::S4).max(120.0))
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .hit()
        .raise()
        .on_escape(|root: &mut Root, _| root.ui.shortcuts_open = false)
        .padding(tokens::S4)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_LG)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .items_center()
                .child(widgets::section_title("快捷键"))
                .child(el().grow(1.0))
                .child(
                    widgets::button("关闭", widgets::Tone::Ghost, |root| {
                        root.ui.shortcuts_open = false;
                    })
                    .key("shortcuts-close")
                    .label("关闭快捷键面板"),
                ),
        );
    for (index, (keys, what)) in rows.into_iter().enumerate() {
        panel = panel.child(motion::popover_item(
            row()
                .key(keys)
                .w_full()
                .gap(tokens::S3)
                .child(text(keys).font(tokens::mono()).color(t.text).w(140.0))
                .child(text(what).font(tokens::caption()).color(t.text_secondary)),
            index,
        ));
    }
    motion::popover(panel)
}
