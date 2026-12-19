//! Three-pane shell: top chrome, left sidebar, centre stage with the
//! compression strip, right work panel, plus overlays.

use std::path::PathBuf;

use rune::{Cx, El, Key, Tx, col, el, row, text};

use crate::api::dto::DesktopLeaseState;
use crate::app::state::Appearance;
use crate::app::{Command, ConnPhase, Screen};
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
        .child(sidebar::view(root, drawer))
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
    shell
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
    if narrow && root.app.nav.screen != Screen::Chat {
        chrome = chrome.child(
            widgets::button("面板", widgets::Tone::Ghost, |root| toggle_right(root, true))
                .key("chrome-panel")
                .label("右侧面板"),
        );
    }
    let chrome = chrome
        .child(el().grow(1.0))
        .child(lease_badge(root))
        .child(widgets::button("截图", widgets::Tone::Secondary, |root| {
            adapter::dispatch(root, Command::CaptureScreen);
        }))
        .child(emergency_stop(root));
    // Keep colour on the periphery. The solid stops also work with the OS
    // transparency preference and require no offscreen blur or frame timer.
    let strength = match root.app.prefs.display.appearance {
        Appearance::White => return chrome,
        Appearance::Soft => 0.08,
        Appearance::Vivid => 0.26,
    };
    chrome.linear_gradient(
        std::f32::consts::FRAC_PI_2,
        [
            (0.0, t.sidebar_bg.mix(t.iris_c, strength)),
            (0.30, t.sidebar_bg.mix(t.iris_a, strength)),
            (0.55, t.sidebar_bg.mix(t.iris_b, strength)),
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
    let t = tokens::tokens();
    let mut layer = col()
        .key("overlays")
        .w_full()
        .max_h(104.0)
        .min_h(0.0)
        .gap(tokens::S2)
        .scroll(rune::ScrollSpec { stick_bottom: false });

    if root.ui.file_drag {
        layer = layer.child(widgets::banner(
            "松开以添加附件（单个文件 ≤ 64 MiB）",
            widgets::Tone::Primary,
        ));
    }
    if let Some(error) = root.app.conn.last_error.clone() {
        if root.app.conn.phase != ConnPhase::Ready {
            layer = layer.child(widgets::banner(&error, widgets::Tone::Danger));
        }
    }
    layer = layer.child(widgets::toasts(root));
    layer.fill(t.bg.alpha(0.0))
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
            widgets::chip(label, selected, move |root: &mut Root| {
                if screen == Screen::Memory && root.app.nav.screen != screen {
                    crate::ui::adapter::dispatch(root, crate::app::Command::LoadMesh);
                    crate::ui::adapter::dispatch(root, crate::app::Command::LoadDreamRuns);
                }
                root.app.nav.screen = screen;
            })
            .key(key),
        );
    }
    tabs
}
