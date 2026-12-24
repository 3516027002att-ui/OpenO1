//! Three-pane shell: top chrome, left sidebar, centre stage with the
//! compression strip, right work panel, plus overlays.

use std::path::PathBuf;

use rune::{Cx, El, Key, Tx, col, el, row, text, text_input};

use crate::api::dto::{DesktopLeaseState, WorkStatus};
use crate::app::state::Appearance;
use crate::app::{Command, ConnPhase, RightTab, Screen, ToastKind};
use crate::ui::Root;
use crate::ui::tokens;
use crate::ui::{adapter, compress, motion, right_panel, sidebar, stage, widgets};

#[cfg(all(test, debug_assertions))]
mod layout_tests;

pub fn view(root: &Root, cx: &mut Cx<Root>) -> El {
    let display = motion::apply_preferences(root, cx);
    tokens::with_display_preferences(display, || shell(root, cx))
}

fn shell(root: &Root, cx: &mut Cx<Root>) -> El {
    let t = tokens::tokens();
    // Rune reports the same logical points used by flex, including UI zoom.
    let width = cx.window_width();
    let narrow = width < tokens::RIGHT_DRAWER_BELOW;
    let drawer = narrow && root.ui.right_drawer_open;
    let docked = !narrow && !root.app.prefs.right_collapsed;
    #[cfg(all(debug_assertions, feature = "perf"))]
    crate::perf::record_view(root, drawer || docked);
    let mut panes = row()
        .key("panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .motion(motion::container())
        .child(sidebar::view(root, drawer, narrow))
        .child(stage::view(root, narrow))
        .child(compress::view(root, width < tokens::COMPRESS_COLLAPSE_BELOW));
    if docked {
        panes = panes.child(right_panel::view(root, false));
    } else if drawer {
        // Reserve the drawer footprint while open. The sidebar yields its space
        // temporarily, so neither the composer nor the live stop button is covered.
        panes = panes
            .child(el().key("right").w(tokens::RIGHT_W).h_full())
            .child(motion::drawer(
                right_panel::view(root, true)
                    .role("dialog")
                    .label("右侧面板")
                    .pin(None, Some(0.0), Some(0.0), Some(0.0))
                    .hit()
                    .raise()
                    .on_escape(|root: &mut Root, _| root.ui.right_drawer_open = false),
            ));
    } else {
        panes = panes.child(el().key("right").w(0.0).h_full());
    }
    let mut shell = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        // The mounted handler sees the same breakpoint as the buttons and is
        // skipped by Rune during IME composition and key repeat.
        .on_menu_shortcut(move |root: &mut Root, event, _| match &event.key {
            Key::Command('b') if !event.mods.alt && !event.mods.shift => {
                toggle_sidebar(root, narrow);
                true
            }
            Key::Command('\\') if !event.mods.alt && !event.mods.shift => {
                toggle_right(root, narrow);
                true
            }
            Key::Command('f') if !event.mods.alt && !event.mods.shift => {
                root.ui.find_open = !root.ui.find_open;
                if !root.ui.find_open {
                    root.ui.find_match_index = 0;
                }
                true
            }
            Key::Escape => handle_escape(root, narrow),
            _ => false,
        })
        // Files dropped anywhere in the window become attachments.
        .on_drop_files(|root: &mut Root, paths: &[PathBuf], _tx: &mut Tx| {
            adapter::attach_files(root, paths);
        })
        .child(top_chrome(root, narrow))
        .child(panes)
        .child(overlays(root));
    if root.ui.shortcuts_open {
        shell = shell.child(shortcuts_panel());
    }
    if root.ui.screenshot_menu_open {
        shell = shell.child(screenshot_menu(root));
    }
    if root.ui.tree_modal_open {
        shell = shell.child(tree_modal(root));
    }
    shell
}

fn handle_escape(root: &mut Root, narrow: bool) -> bool {
    if root.ui.shortcuts_open {
        root.ui.shortcuts_open = false;
        true
    } else if root.ui.tree_modal_open {
        root.ui.tree_modal_open = false;
        true
    } else if root.ui.screenshot_menu_open {
        root.ui.screenshot_menu_open = false;
        true
    } else if root.ui.editing_node.is_some() {
        root.ui.editing_node = None;
        root.ui.edit_draft = rune::TextEdit::new("");
        true
    } else if root.ui.sidebar_menu_project.is_some()
        || root.ui.sidebar_menu_chat.is_some()
        || root.ui.sidebar_confirm_delete.is_some()
    {
        root.ui.sidebar_menu_project = None;
        root.ui.sidebar_menu_chat = None;
        root.ui.sidebar_confirm_delete = None;
        true
    } else if root.ui.new_work_open {
        root.ui.new_work_open = false;
        true
    } else if root.ui.worker_steer_target.is_some() {
        root.ui.worker_steer_target = None;
        true
    } else if root.ui.find_open {
        root.ui.find_open = false;
        root.ui.find_match_index = 0;
        true
    } else if narrow && root.ui.right_drawer_open {
        root.ui.right_drawer_open = false;
        true
    } else if root.ui.pending_quote.is_some() {
        root.ui.pending_quote = None;
        true
    } else if root.ui.node_menu_open.is_some() {
        root.ui.node_menu_open = None;
        true
    } else if root.app.visible_live().is_some_and(|l| l.active)
        && let Some(chat_id) = root.app.chat.chat_id.clone()
    {
        adapter::dispatch(root, Command::Interrupt { chat_id });
        true
    } else {
        false
    }
}

pub(super) fn toggle_right(root: &mut Root, narrow: bool) {
    if narrow {
        root.ui.right_drawer_open = !root.ui.right_drawer_open;
    } else {
        root.app.prefs.right_collapsed = !root.app.prefs.right_collapsed;
    }
}

fn toggle_sidebar(root: &mut Root, narrow: bool) {
    if narrow && root.ui.right_drawer_open {
        root.ui.right_drawer_open = false;
        root.app.prefs.sidebar_collapsed = false;
    } else {
        root.app.prefs.sidebar_collapsed = !root.app.prefs.sidebar_collapsed;
    }
}

fn top_chrome(root: &Root, narrow: bool) -> El {
    let t = tokens::tokens();
    let mut chrome = row()
        .key("chrome")
        .w_full()
        .h(44.0)
        .px(tokens::S3)
        .gap(tokens::S2)
        .items_center()
        .fill(t.sidebar_bg)
        .child(
            text("OpenO1")
                .font(tokens::title())
                .color(t.text)
                .padding(tokens::S2),
        )
        .child(connection_pill(root));
    if root.app.prefs.sidebar_collapsed || (narrow && root.ui.right_drawer_open) {
        chrome = chrome.child(
            widgets::button("侧栏", widgets::Tone::Ghost, move |root| {
                toggle_sidebar(root, narrow);
            })
            .key("chrome-sidebar")
            .label("展开左栏"),
        );
    }
    if root.app.nav.screen != Screen::Chat && (narrow || root.app.prefs.right_collapsed) {
        chrome = chrome.child(
            widgets::button("面板", widgets::Tone::Ghost, move |root| toggle_right(root, narrow))
                .key("chrome-panel")
                .label("右侧面板"),
        );
    }
    let pending_approvals = root.app.visible_approvals().len();
    let mut chrome = chrome
        .child(el().grow(1.0));
    if pending_approvals > 0 {
        chrome = chrome.child(
            el().key("chrome-approvals")
                .role("button")
                .label(format!("待处理审批 {pending_approvals} 项"))
                .focusable(true)
                .h(24.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.accent_soft)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(motion::status_text(
                    text(format!("待审批 {pending_approvals}"))
                        .key(format!("chrome-approvals-{pending_approvals}"))
                        .font(tokens::tabular(tokens::caption()))
                        .color(t.accent_text),
                ))
                .on_press(move |root: &mut Root| {
                    root.app.nav.right_tab = RightTab::Approvals;
                    if narrow {
                        root.ui.right_drawer_open = true;
                    } else {
                        root.app.prefs.right_collapsed = false;
                    }
                }),
        );
    }
    let chrome = chrome
        .child(lease_badge(root))
        .child(
            widgets::button("截图", widgets::Tone::Secondary, |root| {
                root.ui.screenshot_menu_open = !root.ui.screenshot_menu_open;
            })
            .key("chrome-screenshot"),
        )
        .child(emergency_stop(root));
    // Keep colour on the periphery (Calm Technology status field). Solid stops
    // respect OS transparency preferences and require no continuous frame timer.
    let strength = match root.app.prefs.display.appearance {
        Appearance::White => return chrome,
        Appearance::Soft => 0.08,
        Appearance::Vivid => 0.24,
    };
    let streaming = root.app.visible_live().is_some_and(|l| l.active);
    let working = root.app.visible_works().iter().any(|w| w.status == WorkStatus::Running);
    let (s0, s1, s2) = if matches!(root.app.lease, DesktopLeaseState::EmergencyStopped { .. }) {
        (t.error, t.warn, t.error)
    } else if pending_approvals > 0 {
        (t.warn, t.iris_c, t.accent)
    } else if streaming || working {
        (t.accent, t.iris_b, t.iris_a)
    } else {
        (t.iris_c, t.iris_a, t.iris_b)
    };
    let boosted = if streaming || working || pending_approvals > 0 {
        (strength * 1.25_f32).min(0.32)
    } else {
        strength
    };
    chrome.linear_gradient(
        std::f32::consts::FRAC_PI_2,
        [
            (0.0, t.sidebar_bg.mix(s0, boosted)),
            (0.30, t.sidebar_bg.mix(s1, boosted)),
            (0.55, t.sidebar_bg.mix(s2, boosted)),
            (
                0.80,
                t.sidebar_bg.mix(rune::Color::srgb(0xABD7CD), strength),
            ),
            (1.0, t.sidebar_bg),
        ],
    )
}

fn connection_pill(root: &Root) -> El {
    let t = tokens::tokens();
    let (key, label, color) = match root.app.conn.phase {
        ConnPhase::Idle => ("conn-idle", "未连接".to_string(), t.text_tertiary),
        ConnPhase::Connecting => ("conn-connecting", "连接中…".to_string(), t.text_secondary),
        ConnPhase::Ready => (
            "conn-ready",
            format!(
                "已连接 · openo1d {}",
                root.app
                    .conn
                    .daemon_version
                    .clone()
                    .unwrap_or_else(|| "?".into())
            ),
            t.success,
        ),
        ConnPhase::Offline => ("conn-offline", "离线 · 自动重试中".to_string(), t.warn),
        ConnPhase::Unauthorized => ("conn-unauthorized", "令牌失效（401）".to_string(), t.error),
    };
    let mut pill = row()
        .key("conn")
        .h(24.0)
        .px(tokens::S2)
        .gap(tokens::S1)
        .items_center()
        .radius(tokens::RADIUS_PILL)
        .child(el().w(6.0).h(6.0).radius(3.0).fill(color))
        .child(motion::status_text(
            text(label)
                .key(key)
                .role("status")
                .font(tokens::caption())
                .color(t.text_secondary)
                .max_w(220.0)
                .truncate(),
        ));

    if matches!(
        root.app.conn.phase,
        ConnPhase::Offline | ConnPhase::Unauthorized | ConnPhase::Idle
    ) {
        pill = pill.child(
            el().role("button")
                .label("立即重试")
                .focusable(true)
                .h(20.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_SM)
                .press(t.press_overlay)
                .press_scale(crate::ui::motion::PRESS_SCALE)
                .child(text("重试").font(tokens::caption()).color(t.accent_text))
                .on_press(|root: &mut Root| {
                    root.app.conn.phase = ConnPhase::Connecting;
                    adapter::dispatch(root, Command::Connect);
                }),
        );
    }
    pill
}

fn lease_badge(root: &Root) -> El {
    let t = tokens::tokens();
    let (label, color) = match &root.app.lease {
        DesktopLeaseState::Free => ("桌面控制：空闲".to_string(), t.text_tertiary),
        DesktopLeaseState::Held { holder_work_id, .. } => {
            (format!("桌面控制：{holder_work_id} 占用"), t.warn)
        }
        DesktopLeaseState::EmergencyStopped { .. } => ("急停生效中".to_string(), t.error),
    };
    row()
        .key("lease")
        .h(24.0)
        .px(tokens::S2)
        .items_center()
        .radius(tokens::RADIUS_PILL)
        .shrink()
        .child(text(label).font(tokens::caption()).color(color).max_w(220.0).shrink().truncate())
}

/// Safety-critical: one click submits immediately. No confirmation, no
/// animation gate (FRONTEND_SPEC §3).
fn emergency_stop(root: &Root) -> El {
    let t = tokens::tokens();
    let pending = root.app.emergency_stop_pending;
    let stopped = matches!(&root.app.lease, DesktopLeaseState::EmergencyStopped { stop_id, .. } if !stop_id.trim().is_empty());
    let mut bar = row().key("estop").gap(tokens::S2).items_center();

    if !stopped && matches!(root.app.lease, DesktopLeaseState::EmergencyStopped { .. }) {
        bar = bar.child(text("请更新守护进程后复位").font(tokens::caption()).color(t.error));
    }

    if stopped && root.app.conn.phase == ConnPhase::Ready && !pending && !root.app.reset_pending {
        let generation = root.app.lease_generation;
        let checked = root.ui.reset_ack == Some(generation);
        // Reset is a separate action, gated behind an explicit manual check.
        bar = bar.child(
            el().role("checkbox")
                .label("我已完成人工检查")
                .checked(checked)
                .focusable(true)
                .h(24.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_SM)
                .fill(if checked {
                    t.accent_soft
                } else {
                    t.card
                })
                .press(t.press_overlay)
                .press_scale(crate::ui::motion::PRESS_SCALE)
                .child(
                    text(if checked {
                        "✓ 已人工检查"
                    } else {
                        "我已完成人工检查"
                    })
                    .font(tokens::caption())
                    .color(t.text_secondary),
                )
                .on_press(move |root: &mut Root| {
                    if generation == root.app.lease_generation {
                        root.ui.reset_ack = (root.ui.reset_ack != Some(generation)).then_some(generation);
                    }
                }),
        );
        if checked {
            bar = bar.child(widgets::button("复位", widgets::Tone::Secondary, move |root| {
                if generation == root.app.lease_generation {
                    adapter::dispatch(root, Command::ResetEmergencyStop);
                }
            }));
        }
    }

    bar.child(
        el().key("estop-button")
            .role("button")
            .label("急停")
            .focusable(true)
            .h(30.0)
            .px(tokens::S3)
            .center()
            .radius(tokens::RADIUS_MD)
            .fill(t.error)
            .press(t.press_overlay)
            .press_scale(crate::ui::motion::PRESS_SCALE)
            .child(
                text(if pending { "提交中…" } else { "急停" })
                    .font(tokens::body())
                    .color(rune::Color::WHITE),
            )
            .on_press(|root: &mut Root| {
                let idem = root.app.next_idempotency_key();
                adapter::dispatch(
                    root,
                    Command::EmergencyStop {
                        reason: "用户点击急停".into(),
                        idem,
                    },
                );
            }),
    )
}

fn overlays(root: &Root) -> El {
    let show_error = root.app.conn.phase != ConnPhase::Ready && root.app.conn.last_error.is_some();
    if !root.ui.file_drag && !show_error && root.app.toasts.is_empty() {
        return el().key("overlays").w(0.0).h(0.0);
    }
    // True pinned overlay: never reserves flex height or pushes panes/composer.
    // The outer wrapper has no `.hit()`, so clicks pass through empty space.
    let mut layer = col()
        .key("overlays")
        .pin(Some(tokens::S3), Some(44.0 + tokens::S2), Some(tokens::S3), None)
        .gap(tokens::S2)
        .items_end()
        .raise();

    if root.ui.file_drag {
        layer = layer.child(
            widgets::banner(
                "松开以添加附件（单个文件 ≤ 64 MiB）",
                widgets::Tone::Primary,
            )
            .key("overlay-file-drag"),
        );
    }
    if show_error && let Some(error) = root.app.conn.last_error.clone() {
        layer = layer.child(
            motion::failure_feedback(
                widgets::banner(&error, widgets::Tone::Danger)
                    .key("overlay-conn-error")
                    .max_w(520.0)
                    .hit(),
            ),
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
        .pin(None, Some(44.0 + tokens::S2), Some(tokens::S4), None)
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

fn tree_modal(root: &Root) -> El {
    let t = tokens::tokens();
    let mut panel = col()
        .key("tree-modal")
        .role("dialog")
        .label("分支总览")
        .pin(Some(tokens::S6), Some(44.0 + tokens::S4), None, None)
        .w(420.0)
        .max_h(520.0)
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
        .scroll(rune::ScrollSpec { stick_bottom: false });
    let Some(tree) = &root.app.chat.tree else {
        body = body.child(widgets::empty_state("暂无分支数据", "打开会话后将自动加载会话树"));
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
            .map(|n| n.preview_text.chars().take(32).collect::<String>())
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
                            text(format!("{count} 节点 · 深度 {} · {leaf_preview}", branch.leaf_depth))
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

fn shortcuts_panel() -> El {
    let t = tokens::tokens();
    let rows = [
        ("Enter", "发送"),
        ("Shift + Enter", "换行"),
        ("Esc", "中断生成 / 关闭浮层"),
        ("Ctrl + F", "会话内查找"),
        ("Ctrl + B", "折叠左栏"),
        ("Ctrl + \\", "折叠右栏"),
        ("Ctrl + Alt + S", "全局截图"),
        ("?", "快捷键面板"),
    ];
    let mut panel = col()
        .key("shortcuts")
        .role("dialog")
        .label("快捷键")
        // Only this card intercepts clicks. Keep the emergency stop reachable.
        .pin(Some(tokens::S4), Some(44.0 + tokens::S4), None, None)
        .w(340.0)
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

/// Screen switcher used by the sidebar.
pub fn screen_tabs(root: &Root) -> El {
    let mut tabs = row()
        .key("screens")
        .role("tablist")
        .label("页面")
        .gap(tokens::S1);
    for (screen, key, label) in [
        (Screen::Chat, "screen-chat", "对话"),
        (Screen::Memory, "screen-memory", "记忆"),
        (Screen::Models, "screen-models", "模型"),
        (Screen::Settings, "screen-settings", "设置"),
    ] {
        let selected = root.app.nav.screen == screen;
        tabs = tabs.child(
            widgets::tab_chip(label, selected, move |root: &mut Root| {
                if screen == Screen::Memory && root.app.nav.screen != screen {
                    crate::ui::adapter::dispatch(root, crate::app::Command::LoadMesh);
                    crate::ui::adapter::dispatch(root, crate::app::Command::LoadDreamRuns);
                    if let Some(project_id) = root.app.nav.project_id.clone() {
                        crate::ui::adapter::dispatch(
                            root,
                            crate::app::Command::LoadProjectMemories {
                                project_id,
                                include_inactive: false,
                            },
                        );
                    }
                }
                root.app.nav.screen = screen;
            })
            .key(key),
        );
    }
    tabs
}
