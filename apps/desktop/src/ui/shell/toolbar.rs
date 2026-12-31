//! Window commands and preferences share keyboard-accessible menu rows.
use super::{
    Layout, Root, Screen, go, go_settings, new_chat, new_work, open_approvals, toggle_find,
    toggle_right, toggle_sidebar, travel,
};
use crate::app::ConnPhase;
use crate::app::state::SettingsTab;
use crate::ui::{adapter, icons, motion, sidebar, tokens, widgets};
use rune::{Color, El, Tx, col, el, row, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Menu {
    App,
    Scope,
}

impl Menu {
    fn title(self) -> &'static str {
        match self {
            Self::App => "OpenO1 菜单",
            Self::Scope => "筛选与归档",
        }
    }
}

fn toggle(root: &mut Root, menu: Menu) {
    root.ui.shell.menu = (root.ui.shell.menu != Some(menu)).then_some(menu);
}

pub(crate) fn scope_menu(root: &mut Root) {
    toggle(root, Menu::Scope);
}

fn brand(root: &Root, width: f32, layout: Layout, inset: f32) -> El {
    let t = tokens::tokens();
    let expanded = layout.left >= tokens::SIDEBAR_W;
    let bar = row().w(width).h_full().items_center();
    if expanded {
        let open = root.ui.shell.menu == Some(Menu::App);
        let app = row()
            .key("menu-App")
            .role("button")
            .label("OpenO1 菜单")
            .help("OpenO1 菜单")
            .has_popup(rune::HasPopup::Menu)
            .expanded(open)
            .focusable(true)
            .items_center()
            .h(36.0)
            .px(7.0)
            .gap(4.0)
            .radius(tokens::RADIUS_SM)
            .hover(t.text.alpha(0.045))
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .child(icons::icon("openo1", 24.0, t.accent_text))
            .child(
                text("OpenO1")
                    .font(rune::TextStyle::new(18.0, 640.0).lh(26.0))
                    .color(t.text),
            )
            .child(icons::icon("chevron-down", 12.0, t.text_tertiary))
            .on_press(|root: &mut Root| toggle(root, Menu::App));
        let toggle = icons::control("panel-left", "收起侧栏", true)
            .key("chrome-sidebar")
            .help("收起侧栏   Ctrl + B")
            .expanded(true)
            .focus_ring(1.5, 1.0, t.accent)
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                toggle_sidebar(root, layout.drawer, layout.caption_width, true, tx)
            });
        return bar
            .key("sidebar-header-bar")
            .fill(t.sidebar_bg)
            .pl(inset + 11.0)
            .child(app)
            .child(el().grow(1.0))
            .child(el().pr(12.0).child(toggle))
            .child(el().w(1.0).h_full().fill(t.separator));
    }
    let expand_logo = row()
        .key("sidebar-expand-logo")
        .role("button")
        .label("展开侧栏")
        .help("展开侧栏   Ctrl + B")
        .expanded(false)
        .focusable(true)
        .focus_ring(1.5, 1.0, t.accent)
        .items_center()
        .center()
        .size(36.0, 36.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.text.alpha(0.055))
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon("openo1", 26.0, t.accent_text))
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            toggle_sidebar(root, layout.drawer, layout.caption_width, true, tx)
        });
    if layout.rail() {
        return bar.child(
            row()
                .w(layout.left + inset)
                .h_full()
                .pl(inset)
                .center()
                .fill(t.sidebar_bg)
                .child(expand_logo),
        );
    }
    bar.fill(t.bg).pl(inset + 10.0).pr(10.0).child(expand_logo)
}

fn chrome_metrics(
    layout: Layout,
    insets: rune::ChromeInsets,
    controls_w: f32,
) -> (f32, f32, f32, bool) {
    let total = layout.left + layout.stage + layout.panel;
    // Size the two sides of the switcher independently. Caption buttons,
    // panel controls, history, a long conversation title and badges must never
    // move the tabs or the fixed right-edge panel controls.
    let leading = if layout.left > 0.0 {
        layout.left + insets.leading
    } else {
        56.0 + insets.leading
    };
    let center = if layout.swapped && layout.panel > 0.0 {
        layout.left + layout.panel + layout.stage * 0.5
    } else {
        layout.left + layout.stage * 0.5
    };
    let end = total - insets.trailing - 12.0 - controls_w;
    let compact = center - leading < 236.0 || end - center < 242.0;
    let tab = if compact { 66.0 } else { 88.0 };
    // Clamp only when caption or leading chrome physically invades the switcher.
    let center = if end - leading >= 2.0 * tab {
        center.clamp(leading + tab, end - tab)
    } else {
        (leading + end) * 0.5
    };
    let before = (center - leading - tab).max(0.0);
    let after = (end - center - tab).max(0.0);
    (leading, before, after, compact)
}

pub(super) fn chrome(root: &Root, layout: Layout, insets: rune::ChromeInsets) -> El {
    let t = tokens::tokens();
    let closed = root.app.prefs.right_collapsed;
    // Reserve the right-edge [stage-panel, panel-swap] slot outside stage-header
    // so swapping panels or collapsing the sidebar never shifts or bounces them.
    let base_controls_w = 33.0 + 4.0 + 28.0 + 4.0;
    let (_, _, base_after, _) = chrome_metrics(layout, insets, base_controls_w);
    let show_panel_label = closed && base_after >= 132.0;
    let panel_label_w = if show_panel_label { 59.0 } else { 0.0 };
    let controls_w = base_controls_w + panel_label_w;
    let (leading, before, after, compact) = chrome_metrics(layout, insets, controls_w);
    let tab = if compact { 66.0 } else { 88.0 };
    let history = &root.ui.shell.history;
    let epoch = root.app.conn.daemon_generation;
    let has_history = history.can_travel(false, epoch) || history.can_travel(true, epoch);
    let inset = if compact { 6.0 } else { 16.0 };
    let gap = if compact { 2.0 } else { 5.0 };
    let mut left = row()
        .key("chrome-leading")
        .w(before)
        .min_w(0.0)
        .items_center()
        .pl(inset)
        .pr(4.0)
        .gap(gap);
    if has_history {
        for (forward, name, label) in [
            (false, "chevron-left", "后退"),
            (true, "chevron-right", "前进"),
        ] {
            let enabled = history.can_travel(forward, epoch);
            let button = icons::control(name, label, enabled).key(if forward {
                "nav-forward"
            } else {
                "nav-back"
            });
            left = left.child(if enabled {
                button.on_press(move |root: &mut Root, tx: &mut Tx| travel(root, forward, tx))
            } else {
                button
            });
        }
    }
    let total = layout.left + layout.stage + layout.panel;
    let swap_disabled = layout.drawer || total < tokens::PANEL_FOCUS_BELOW;
    let chrome_on_right = layout.left == 0.0 && after >= 64.0;
    let chrome_on_left = layout.left == 0.0 && !chrome_on_right;
    let mut space = after - if chrome_on_right { 64.0 } else { 0.0 };
    let in_chat = root.app.nav.screen == Screen::Chat && root.app.has_chat_surface();
    let approvals = root.app.visible_approvals().len();
    let failed = root.app.approval_list_failed && root.app.conn.phase == ConnPhase::Ready;
    let show_approvals = approvals > 0 || failed;
    let expand = in_chat && (root.app.prefs.compress_collapsed || layout.hide_outline);
    // The task pane can take the whole sidebar. In that case put the title
    // and branch together after the centered switcher, before optional tools.
    let history_width = if has_history { 2.0 * (28.0 + gap) } else { 0.0 };
    let context_width = 112.0 + if in_chat { 32.0 } else { 0.0 };
    let required = if expand { 32.0 } else { 0.0 } + if show_approvals { 32.0 } else { 0.0 };
    let context_on_right = before - inset - 4.0 - history_width < context_width
        && space >= context_width + 12.0 + required;
    let mut right = row()
        .key("chrome-trailing")
        .w(after)
        .min_w(0.0)
        .items_center()
        .gap(4.0);
    if context_on_right {
        right = right.pl(12.0).child(crate::ui::stage::context(root));
        space -= context_width + 12.0;
    } else {
        left = left.child(crate::ui::stage::context(root));
        right = right.child(el().grow(1.0).min_w(0.0));
    }
    if in_chat {
        if expand {
            let expand_nav = icons::button("chevron-left", "展开压缩导航", move |root| {
                root.app.prefs.compress_collapsed = false;
                root.ui.shell.dock_outline = !root.app.prefs.right_collapsed;
                if layout.focused {
                    toggle_right(root);
                }
            })
            .key("stage-navigation");
            if space >= 32.0 {
                right = right.child(expand_nav);
                space -= 32.0;
            } else {
                left = left.child(expand_nav);
            }
        }
        if space >= 36.0 && (space >= 68.0 || !show_approvals) {
            right = right.child(
                icons::button("search", "在对话内查找", move |root| {
                    if layout.focused {
                        toggle_right(root);
                    }
                    toggle_find(root);
                })
                    .key("stage-find")
                    .expanded(root.ui.find_open),
            );
            space -= 32.0;
        }
    }
    if show_approvals {
        let label = if failed {
            "审批待核对".to_owned()
        } else {
            format!("待审批  {approvals}")
        };
        let full = space >= 110.0 && approvals < 1000;
        let button = if full {
            widgets::button_tx(&label, widgets::Tone::Ghost, open_approvals).h(28.0)
        } else {
            row()
                .role("button")
                .label(&label)
                .focusable(true)
                .size(28.0, 28.0)
                .radius(8.0)
                .center()
                .hover(t.warn.alpha(0.2))
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(icons::icon("verify", 17.0, t.warn))
                .on_press(open_approvals)
        }
        .key("chrome-approvals")
        .help(&label)
        .fill(t.bg.mix(t.warn, 0.12));
        if space >= 32.0 {
            right = right.child(button);
        } else {
            // Caption buttons can take the entire trailing edge. Let the
            // leading title shrink instead of moving the centered switcher.
            left = left.child(button);
        }
    }
    if layout.left == 0.0 {
        let compose = if root.app.nav.screen == Screen::Work {
            icons::control("compose", "新建任务", true)
                .key("chrome-compose")
                .on_press(new_work)
        } else {
            icons::button("compose", "新对话", new_chat).key("chrome-compose")
        };
        let prefs = icons::control("settings", "设置", true)
            .key("chrome-preferences")
            .checked(root.app.nav.screen == Screen::Settings)
            .on_press(|root: &mut Root, tx: &mut Tx| go(root, Screen::Settings, tx));
        if chrome_on_left {
            left = left.child(compose).child(prefs);
        } else {
            right = right.child(compose).child(prefs);
        }
    }
    let swapped = root.app.prefs.display.panel_swapped;
    let swap_label = if swap_disabled {
        "窗口较窄时无法切换工作面板位置"
    } else if swapped {
        "将工作面板移回右侧（并收起侧栏）"
    } else {
        "将工作面板移到左侧（并收起侧栏）"
    };
    let swap = {
        let base = el()
            .key("panel-swap")
            .role("button")
            .label(swap_label)
            .help(swap_label)
            .focusable(!swap_disabled)
            .size(28.0, 28.0)
            .radius(tokens::RADIUS_SM)
            .center()
            .child(icons::icon(
                "swap",
                16.0,
                if swap_disabled {
                    t.text.alpha(0.32)
                } else {
                    t.text
                },
            ));
        // Omit layout spring motion so panel-swap stays rock-steady at the trailing edge.
        let button = base
            .checked(swapped && !swap_disabled)
            .on_press(move |root: &mut Root| {
                if swap_disabled {
                    return;
                }
                let next = !root.app.prefs.display.panel_swapped;
                root.app.prefs.display.panel_swapped = next;
                super::collapse_sidebar(root);
                adapter::display::save(root);
            });
        if swap_disabled {
            button.disabled(true)
        } else {
            button
                .hover(t.text.alpha(0.06))
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
        }
    };
    let label = if closed {
        "打开工作面板"
    } else {
        "关闭工作面板"
    };
    let mut panel = row()
        .key("stage-panel")
        .role("button")
        .focusable(true)
        .expanded(!closed)
        .label(label)
        .help(format!("{label}   Ctrl + \\"))
        .items_center()
        .h(32.0)
        .px(8.0)
        .gap(7.0)
        .radius(8.0)
        .hover(t.text.alpha(0.055))
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .fill(if closed {
            Color::TRANSPARENT
        } else {
            t.accent_soft
        })
        .child(icons::icon(
            "panel-right",
            17.0,
            if closed {
                t.text_secondary
            } else {
                t.accent_text
            },
        ))
        .on_press(toggle_right);
    if show_panel_label {
        panel = panel.child(
            text("工作面板")
                .font(rune::TextStyle::new(13.0, 450.0))
                .color(t.text_secondary),
        );
    }
    let panel_controls = row()
        .key("chrome-panel-controls")
        .h_full()
        .pl(4.0)
        .gap(4.0)
        .items_center()
        .child(panel)
        .child(swap);
    let nav = row()
        .key("stage-header")
        .h_full()
        .items_center()
        .grow(1.0)
        .min_w(0.0)
        .child(left)
        .child(crate::ui::stage::mode_switch(root, tab, compact))
        .child(right);
    row()
        .key("chrome")
        .w_full()
        .h(tokens::CHROME_H)
        .window_drag()
        .pr(insets.trailing + 12.0)
        .items_center()
        .fill(t.bg)
        .child(brand(root, leading, layout, insets.leading))
        .child(nav)
        .child(panel_controls)
}

fn item(
    icon: &'static str,
    label: &'static str,
    shortcut: &'static str,
    action: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    let t = tokens::tokens();
    row()
        .role("menuitem")
        .label(label)
        .focusable(true)
        .w_full()
        .h(32.0)
        .radius(8.0)
        .px(10.0)
        .items_center()
        .gap(10.0)
        .hover(t.sidebar_bg)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(icon, 16.0, t.text_secondary))
        .child(text(label).font(tokens::body()).color(t.text).grow(1.0))
        .child(widgets::caption(shortcut))
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            root.ui.shell.menu = None;
            action(root, tx);
        })
}

pub(super) fn popup(
    root: &Root,
    menu: Menu,
    layout: Layout,
    insets: rune::ChromeInsets,
    height: f32,
) -> El {
    let t = tokens::tokens();
    let mut popup = col()
        .key(format!("popup-{menu:?}"))
        .role("menu")
        .label(menu.title())
        .w(220.0)
        .padding(6.0)
        .gap(1.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .modal(true, |root: &mut Root| root.ui.shell.menu = None);
    if !tokens::display_preferences().reduced_transparency() {
        popup = popup.shadow(5.0, 20.0, t.text.alpha(0.09));
    }
    popup = match menu {
        Menu::Scope => popup
            .anchored_fit("sidebar-filter", rune::Side::Bottom, rune::Align::End, 4.0)
            .focus_return("sidebar-filter"),
        Menu::App => popup
            .max_h((height - tokens::CHROME_H - 8.0).max(0.0))
            .min_h(0.0)
            .pin(
                Some(insets.leading + 12.0),
                Some(tokens::CHROME_H - 3.0),
                None,
                None,
            )
            .focus_return("menu-App"),
    };
    let mut rows = Vec::with_capacity(19);
    match menu {
        Menu::App => {
            let work = root.app.nav.screen == Screen::Work;
            rows.push(item(
                "compose",
                "新对话",
                if work { "" } else { "Ctrl + N" },
                |root, _| new_chat(root),
            ));
            rows.push(item(
                "clock",
                if root.app.nav.temporary {
                    "结束临时聊天"
                } else {
                    "临时聊天"
                },
                "",
                |root, _| super::temporary_chat(root),
            ));
            rows.push(item(
                "layers",
                "新建任务",
                if work { "Ctrl + N" } else { "" },
                new_work,
            ));
            rows.push(item("folder-plus", "新建项目", "", sidebar::new_project));
            rows.push(widgets::divider());
            rows.push(item(
                "search",
                if work { "查找任务" } else { "查找会话" },
                "Ctrl + K",
                move |root, tx| sidebar::search_with_caption(root, layout.caption_width, tx),
            ));
            if root.app.nav.screen == Screen::Chat {
                if root.app.has_chat_surface() {
                    rows.push(item("search", "对话内查找", "Ctrl + F", move |root, _| {
                        if layout.focused {
                            toggle_right(root);
                        }
                        toggle_find(root)
                    }));
                }
                rows.push(item("capture", "截图", "", |root, _| {
                    root.ui.screenshot_menu_open = true
                }));
            }
            rows.push(widgets::divider());
            rows.push(item(
                "panel-left",
                "切换侧栏",
                "Ctrl + B",
                move |root, tx| toggle_sidebar(root, layout.drawer, layout.caption_width, true, tx),
            ));
            rows.push(item(
                "panel-right",
                "切换工作面板",
                "Ctrl + \\",
                |root, _| toggle_right(root),
            ));
            rows.push(item("keyboard", "键盘快捷键", "?", |root, tx| {
                go_settings(root, SettingsTab::Shortcuts, tx)
            }));
            rows.push(item("settings", "设置", "Ctrl + ,", |root, tx| {
                go(root, Screen::Settings, tx)
            }));
            #[cfg(windows)]
            if crate::tray::available(root) {
                use crate::tray;
                let busy = root.ui.service_busy;
                rows.push(widgets::divider());
                rows.push(item("service", "服务状态", "", tray::status));
                rows.push(
                    item("refresh-cw", "重启本机服务", "", tray::restart)
                        .disabled(busy),
                );
                rows.push(
                    item("hide-to-tray", "隐藏到托盘", "", |root, _| {
                        tray::hide(root);
                    })
                    .help("单击托盘图标或再次启动 OpenO1 即可恢复窗口"),
                );
                rows.push(
                    item("x", "仅退出桌面端", "", |root, _| {
                        if !root.ui.service_busy && let Some(handle) = &root.ui.handle {
                            handle.request_quit();
                        }
                    })
                    .help("保留本机服务和正在运行的任务")
                    .disabled(busy),
                );
                rows.push(
                    item("power", "完全退出", "", tray::quit)
                        .help("关闭桌面应用并停止本机服务")
                        .disabled(busy),
                );
            }
        }
        Menu::Scope => {
            if root.app.nav.screen == Screen::Work {
                let selected = root.app.nav.sidebar_project().is_none()
                    && root.app.work_chat_filter().is_none();
                rows.push(
                    item(
                        if selected { "check" } else { "work" },
                        "全部任务",
                        "",
                        |root, _| super::select_work_scope(root, None, true),
                    )
                    .key("scope-all-works")
                    .checked(selected),
                );
            } else {
                for (label, key, unassigned) in [
                    (sidebar::UNASSIGNED, "scope-unassigned", true),
                    ("全部会话", "scope-all", false),
                ] {
                    let selected = root.app.nav.project_id.is_none()
                        && root.app.nav.unassigned_only == unassigned;
                    rows.push(
                        item(
                            if selected { "check" } else { "chat" },
                            label,
                            "",
                            move |root, _| super::select_scope(root, None, unassigned),
                        )
                        .key(key)
                        .checked(selected),
                    );
                }
            }
            rows.push(widgets::divider());
            rows.push(
                item(
                    "archive",
                    if root.app.nav.include_archived {
                        "隐藏已归档"
                    } else {
                        "显示已归档"
                    },
                    "",
                    |root, _| sidebar::toggle_archived(root),
                )
                .key("scope-archived")
                .checked(root.app.nav.include_archived),
            );
        }
    }
    let entries = rows
        .into_iter()
        .enumerate()
        .map(|(i, entry)| motion::popover_item(entry, i));
    if menu == Menu::App {
        let mut list = col()
            .key("app-menu-actions")
            .w_full()
            .min_h(0.0)
            .shrink()
            .gap(1.0)
            .scroll(rune::ScrollSpec { stick_bottom: false });
        for entry in entries {
            list = list.child(entry);
        }
        popup = popup.child(list);
    } else {
        for entry in entries {
            popup = popup.child(entry);
        }
    }
    motion::popover(popup)
}
