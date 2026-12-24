//! Settings: connection facts, capabilities and desktop-local preferences.
//!
//! No desktop preference is written to `PUT /v1/settings`: there is no
//! approved key registry. Only the appearance choices persist on this device.

use rune::{El, col, row, text};

use crate::app::{Command, ConnPhase};
use crate::app::state::{Appearance, DisplayPreferences};
use crate::ui::Root;
use crate::ui::adapter::{self, display};
use crate::ui::kit;
use crate::ui::tokens;
use crate::ui::widgets;

pub fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let mut pane = col()
        .key("settings")
        .grow(1.0)
        .min_h(0.0)
        .h_full()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .padding(tokens::S4)
        .gap(tokens::S3)
        .fill(t.bg);

    pane = pane.child(
        row()
            .w_full()
            .items_center()
            .child(widgets::section_title("设置"))
            .child(rune::el().grow(1.0))
            .child(widgets::button("刷新状态", widgets::Tone::Secondary, |root| {
                adapter::dispatch(root, Command::RefreshHealth);
                adapter::dispatch(root, Command::RefreshCapabilities);
                adapter::dispatch(root, Command::LoadLease);
            })),
    );
    pane = pane.child(display_section(root));

    pane = pane.child(
        col()
            .key("settings-connection")
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S3)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(widgets::section_title("连接"))
            .child(widgets::kv(
                "状态",
                match root.app.conn.phase {
                    ConnPhase::Idle => "未连接",
                    ConnPhase::Connecting => "连接中",
                    ConnPhase::Ready => "已连接",
                    ConnPhase::Offline => "离线",
                    ConnPhase::Unauthorized => "令牌失效",
                },
            ))
            .child(widgets::kv(
                "Base URL",
                root.app.conn.base_url.as_deref().unwrap_or("—"),
            ))
            .child(widgets::kv(
                "守护进程版本",
                root.app.conn.daemon_version.as_deref().unwrap_or("—"),
            ))
            .child(widgets::kv(
                "事件游标",
                &format!(
                    "已收 {} · 已应用 {} · 最新 {}",
                    root.app.conn.received_seq, root.app.conn.applied_seq, root.app.conn.latest_seq
                ),
            )),
    );

    if let Some(health) = &root.app.health {
        pane = pane.child(
            col()
                .key("settings-health")
                .w_full()
                .gap(tokens::S1)
                .padding(tokens::S3)
                .radius(tokens::RADIUS_MD)
                .fill(t.card)
                .border(1.0, t.separator)
                .child(widgets::section_title("守护进程"))
                .child(stat_row("health-active-works", "活动 Work", health.active_works))
                .child(stat_row("health-active-chats", "活动会话", health.active_chats))
                .child(stat_row("health-pending-approvals", "待审批", health.pending_approvals))
                .child(stat_row("health-providers", "已配置供应商", health.providers_configured))
                .child(widgets::kv(
                    "Dream",
                    if health.dream_running {
                        "运行中"
                    } else {
                        "空闲"
                    },
                )),
        );
    }

    if let Some(caps) = &root.app.capabilities {
        let mut list = col()
            .key("settings-caps")
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S3)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(widgets::section_title("能力"));
        for cap in &caps.capabilities {
            list = list.child(
                row()
                    .w_full()
                    .gap(tokens::S2)
                    .child(
                        text(capability_label(&cap.id))
                            .font(tokens::body())
                            .color(t.text)
                            .w(160.0)
                            .truncate(),
                    )
                    .child(
                        text(if cap.available { "可用" } else { "不可用" })
                            .font(tokens::caption())
                            .color(if cap.available { t.success } else { t.warn }),
                    )
                    .child(
                        text(cap.reason.clone().unwrap_or_default())
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .truncate()
                            .grow(1.0),
                    ),
            );
        }
        pane = pane.child(list);
    }

    pane = pane.child(
        col()
            .key("settings-prefs")
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S3)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(widgets::section_title("窗口布局"))
            .child(
                row()
                    .gap(tokens::S2)
                    .child(widgets::chip(
                        "折叠左栏",
                        root.app.prefs.sidebar_collapsed,
                        |root: &mut Root| {
                            root.app.prefs.sidebar_collapsed = !root.app.prefs.sidebar_collapsed;
                        },
                    ))
                    .child(widgets::chip(
                        "折叠停靠右栏",
                        root.app.prefs.right_collapsed,
                        |root: &mut Root| {
                            root.app.prefs.right_collapsed = !root.app.prefs.right_collapsed;
                        },
                    ))
                    .child(widgets::chip(
                        "折叠压缩导航",
                        root.app.prefs.compress_collapsed,
                        |root: &mut Root| {
                            root.app.prefs.compress_collapsed = !root.app.prefs.compress_collapsed;
                        },
                    )),
            )
            .child(
                text("布局选择仅在本次运行期间生效。窄窗口的抽屉单独开关。")
                    .font(tokens::caption())
                    .color(t.text_tertiary)
                    .wrap(),
            ),
    );

    pane
}

fn display_section(root: &Root) -> El {
    let t = tokens::tokens();
    let prefs = &root.app.prefs;
    let mut section = col()
        .key("settings-display")
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(widgets::section_title("显示与动效"));
    if prefs.display_loading {
        return section.child(widgets::caption("正在读取本机显示偏好…"));
    }
    let local = prefs.display;
    let system = tokens::display_preferences();
    let choices = [
        ("display-soft", "轻淡流光", Appearance::Soft),
        ("display-vivid", "浓郁流光", Appearance::Vivid),
        ("display-white", "纯白静谧", Appearance::White),
    ];
    let mut colors = group("外观");
    for (key, label, appearance) in choices {
        colors = colors.child(choice(
            key,
            label,
            local.appearance == appearance,
            move |p| {
                p.appearance = appearance;
            },
        ));
    }
    section = section
        .child(colors)
        .child(
            group("动态")
                .child(choice(
                    "motion-full",
                    "完整流体动态",
                    !local.reduce_motion,
                    |p| p.reduce_motion = false,
                ))
                .child(choice(
                    "motion-reduced",
                    "减少动态",
                    local.reduce_motion,
                    |p| p.reduce_motion = true,
                )),
        )
        .child(
            group("透明度")
                .child(choice(
                    "transparency-default",
                    "默认透明度",
                    !local.reduce_transparency,
                    |p| p.reduce_transparency = false,
                ))
                .child(choice(
                    "transparency-reduced",
                    "减少透明度",
                    local.reduce_transparency,
                    |p| p.reduce_transparency = true,
                )),
        );
    if system.system_reduced_motion || system.system_reduced_transparency {
        let note = match (
            system.system_reduced_motion,
            system.system_reduced_transparency,
        ) {
            (true, true) => "系统已启用减少动态和减少透明度，优先采用系统设置。",
            (true, false) => "系统已启用减少动态，优先采用系统设置。",
            _ => "系统已启用减少透明度，优先采用系统设置。",
        };
        section = section.child(
            text(note)
                .role("status")
                .font(tokens::caption())
                .color(t.text_secondary)
                .wrap(),
        );
    }
    if prefs.display_unsaved {
        return section.child(
            row()
                .items_center()
                .gap(tokens::S2)
                .child(
                    text("无法保存显示偏好，当前选择仅在本次运行期间生效。")
                        .role("alert")
                        .font(tokens::caption())
                        .color(t.warn)
                        .wrap()
                        .grow(1.0),
                )
                .child(widgets::button(
                    "重试保存",
                    widgets::Tone::Secondary,
                    display::save,
                )),
        );
    }
    let note = if root.app.is_preview() {
        "预览场景不会读取或保存本机显示偏好。"
    } else if prefs.display_saving.is_some() {
        "正在保存到本机…"
    } else {
        "显示偏好仅保存在本机。"
    };
    section.child(widgets::caption(note))
}

fn group(label: &'static str) -> El {
    row()
        .role("radiogroup")
        .label(label)
        .gap(tokens::S1)
        .items_center()
        .child(
            text(label)
                .font(tokens::body())
                .color(tokens::tokens().text_secondary)
                .w(56.0),
        )
}

fn choice(
    key: &'static str,
    label: &'static str,
    selected: bool,
    apply: impl Fn(&mut DisplayPreferences) + 'static,
) -> El {
    widgets::chip(label, selected, move |root| {
        let prefs = &mut root.app.prefs;
        let old = prefs.display;
        apply(&mut prefs.display);
        if prefs.display != old {
            display::save(root);
        }
    })
    .key(key)
    .role("radio")
    .checked(selected)
}

fn stat_row(key: &str, label: &str, value: u64) -> El {
    row()
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .child(text(label).font(tokens::caption()).color(tokens::tokens().text_tertiary))
        .child(kit::rolling_number(
            kit::neutral_kit(),
            key,
            value as f64,
            tokens::tabular(tokens::mono()),
            tokens::tokens().text,
        ))
}

fn capability_label(id: &str) -> String {
    match id {
        "workspace" => "工作区读写",
        "shell" => "命令行执行",
        "web" => "网页搜索与抓取",
        "browser" => "浏览器控制",
        "computer_use" => "桌面自动化",
        "desktop_screen_read" => "桌面截图读取",
        "math" => "数学计算",
        "vision" => "视觉理解",
        "image_gen" => "图像生成",
        "audio" => "语音与音频",
        "artifacts" => "文件产物存储",
        "memory" => "双轨五层记忆",
        "dream" => "Dream 记忆整合",
        "works" => "后台 Work 编排",
        other => return other.replace('_', " "),
    }
    .to_string()
}
