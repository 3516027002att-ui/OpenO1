//! Desktop preferences use the local display store. Models and memories use
//! the daemon and share the same reading width and section rhythm.

use rune::{El, TextEdit, col, row, text, text_input};

use crate::app::state::{Appearance, DisplayPreferences, ReplySize};
use crate::app::{ConnPhase, Screen};
use crate::ui::Root;
use crate::ui::adapter::display;
use crate::ui::{icons, kit, motion, shell, tokens, widgets, workdesk};

mod segmented;
mod service;
use segmented::Preference;
pub(super) use service::ServiceCheck;

#[derive(Debug, Default)]
pub struct SettingsUi {
    pub provider_open: bool,
    pub provider_options: bool,
    pub provider_delete: Option<(String, u64)>,
    pub advanced: bool,
    pub model_picker: bool,
    pub binding_delete: Option<String>,
    pub memory_delete: Option<(String, u64)>,
    pub memory_version: Option<u64>,
    pub memory_chain: Option<String>,
    pub memory_generation: u64,
    pub(super) service_check: Option<ServiceCheck>,
    pub(super) service_failed: Option<ServiceCheck>,
    indicator_drag: Option<(Preference, f32)>,
    capabilities_open: bool,
}

pub(super) fn page(key: &'static str, content: El) -> El {
    col()
        .key(key)
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .items_center()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .padding(tokens::S6)
        .fill(tokens::tokens().bg)
        .child(content.w_full().max_w(720.0).min_w(0.0))
}

pub(super) fn section(label: &str) -> El {
    text(label)
        .font(tokens::section())
        .color(tokens::tokens().text)
}

pub(super) fn hint(message: &str) -> El {
    text(message)
        .font(tokens::caption())
        .color(tokens::tokens().text_secondary)
        .wrap_anywhere()
}

pub(super) fn actions() -> El {
    row().items_center().gap(tokens::S2).flex_wrap()
}

pub(super) fn field(
    key: &'static str,
    label: &str,
    value: &TextEdit,
    placeholder: &str,
    get: impl Fn(&mut Root) -> &mut TextEdit + 'static,
) -> El {
    let t = tokens::tokens();
    text_input(value, tokens::body())
        .single_line()
        .key(key)
        .label(label)
        .placeholder(placeholder, t.text_tertiary)
        .color(t.text)
        .w_full()
        .min_w(0.0)
        .h(36.0)
        .px(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .on_edit(get)
}

pub(super) fn ready(root: &Root) -> bool {
    root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && root.app.client().is_some()
        && !root.app.is_preview()
}

pub(super) fn connection_note(root: &Root) -> El {
    let conn = &root.app.conn;
    hint(match conn.phase {
        _ if conn.resync_pending.is_some() => "正在同步对话和任务…",
        ConnPhase::Connecting => "正在连接本机服务…",
        ConnPhase::Unauthorized => "本机服务的授权已失效，请重新连接后再试。",
        _ => conn
            .last_error
            .map_or("未连接到本机服务，重新连接后即可编辑。", |e| e.message()),
    })
    .role("status")
}

pub(super) fn error_note(message: &str, retry: impl Fn(&mut Root) + 'static) -> El {
    motion::failure_feedback(
        row()
            .w_full()
            .items_center()
            .gap(tokens::S3)
            .child(
                hint(message)
                    .role("alert")
                    .min_w(0.0)
                    .grow(1.0)
                    .color(tokens::tokens().warn),
            )
            .child(widgets::button("重试", widgets::Tone::Secondary, retry)),
    )
}

pub fn view(root: &Root) -> El {
    let prefs = &root.app.prefs;
    let mut body = col()
        .gap(tokens::S6)
        .child(
            actions()
                .w_full()
                .child(
                    text("设置")
                        .font(tokens::title())
                        .color(tokens::tokens().text)
                        .grow(1.0),
                )
                .child(shortcut(
                    "settings-models",
                    "model",
                    "模型",
                    Some(Screen::Models),
                ))
                .child(shortcut(
                    "settings-memory",
                    "memory",
                    "记忆",
                    Some(Screen::Memory),
                ))
                .child(shortcut("settings-shortcuts", "keyboard", "快捷键", None)),
        )
        .child(widgets::divider());
    if prefs.display_loading {
        body = body.child(hint("正在读取本机偏好…").role("status"));
    } else {
        body = body.child(preferences(root));
    }
    page(
        "settings",
        body.child(widgets::divider()).child(service::view(root)),
    )
}

fn shortcut(key: &'static str, icon: &'static str, label: &'static str, to: Option<Screen>) -> El {
    let t = tokens::tokens();
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .h(30.0)
        .px(tokens::S2)
        .gap(6.0)
        .radius(tokens::RADIUS_SM)
        .items_center()
        .hover(t.accent_soft)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(icon, 16.0, t.text_secondary))
        .child(text(label).font(tokens::body()).color(t.text))
        .on_press(move |root: &mut Root, tx: &mut rune::Tx| match to {
            Some(screen) => shell::go(root, screen, tx),
            None => root.ui.shortcuts_open = true,
        })
}

// Give the description a preferred width, not a fixed column. At smaller
// stage widths the controls flow onto their own line, in the same tab order.
fn setting(label: &str, detail: Option<El>, controls: El) -> El {
    let mut info = col()
        .w(195.0)
        .grow(1.0)
        .min_w(0.0)
        .gap(tokens::S1)
        .child(section(label).wrap_anywhere());
    if let Some(note) = detail {
        info = info.child(note);
    }
    actions().w_full().child(info).child(controls)
}

fn preferences(root: &Root) -> El {
    let prefs = &root.app.prefs;
    let local = prefs.display;
    let system = tokens::display_preferences();
    let mut colors = actions().role("radiogroup").label("外观");
    for (key, name, appearance) in [
        ("display-soft", "珍珠白", Appearance::Soft),
        ("display-vivid", "浓郁流光", Appearance::Vivid),
        ("display-white", "纯白", Appearance::White),
    ] {
        colors = colors.child(choice(
            key,
            name,
            local.appearance == appearance,
            move |p| p.appearance = appearance,
        ));
    }
    let mut sizes = actions().role("radiogroup").label("回复字号");
    for (key, name, size) in [
        ("reply-small", "小", ReplySize::Small),
        ("reply-normal", "默认", ReplySize::Normal),
        ("reply-large", "大", ReplySize::Large),
    ] {
        sizes = sizes.child(choice(key, name, local.reply_size == size, move |p| {
            p.reply_size = size
        }));
    }
    let preview = text("这是助手回复的文字大小。")
        .key("reply-preview")
        .font(kit::reply_font())
        .color(tokens::tokens().text_secondary)
        .wrap_anywhere();
    let width = local.sidebar_width;
    let width_note = match width {
        Some(value) => format!("自定义宽度 {value}，拖动侧栏边缘可调整。"),
        None => "拖动侧栏边缘可调整宽度。".to_owned(),
    };
    let reset = widgets::button("恢复默认宽度", widgets::Tone::Secondary, |root| {
        if !root.app.prefs.display_loading && root.app.prefs.display.sidebar_width.take().is_some()
        {
            display::save(root);
        }
    })
    .key("settings-reset-sidebar")
    .disabled(width.is_none())
    .focusable(width.is_some());
    let panel_width = local.right_panel_width;
    let panel_note = match panel_width {
        Some(value) => format!("已设为 {value} 点，窗口变窄时自动收窄。"),
        None => "随窗口调整。拖动左边缘自定义宽度，双击恢复。".to_owned(),
    };
    let reset_panel = widgets::button("恢复自动宽度", widgets::Tone::Secondary, |root| {
        if !root.app.prefs.display_loading
            && root.app.prefs.display.right_panel_width.take().is_some()
        {
            display::save(root);
        }
    })
    .key("settings-reset-right-panel")
    .disabled(panel_width.is_none())
    .focusable(panel_width.is_some());
    let save_state = if prefs.display_unsaved {
        error_note("当前设置已生效，但未能保存到本机。", display::save)
    } else if prefs.display_saving.is_some() {
        hint("正在保存到本机…").role("status")
    } else {
        hint("以上偏好只保存在这台设备上。")
    };

    col()
        .w_full()
        .gap(tokens::S4)
        .child(setting("外观", None, colors))
        .child(setting("回复字号", Some(preview), sizes))
        .child(Preference::Send.view(root))
        .child(Preference::Tokens.view(root))
        .child(work_defaults(local))
        .child(setting("侧栏宽度", Some(hint(&width_note)), reset))
        .child(setting("工作面板宽度", Some(hint(&panel_note)), reset_panel))
        .child(widgets::divider())
        .child(toggle(
            "减少动态",
            "简化面板开合和切换时的动画。",
            local.reduce_motion,
            system.system_reduced_motion,
            ["motion-full", "motion-reduced"],
            |p, value| p.reduce_motion = value,
        ))
        .child(toggle(
            "减少透明度",
            "让浮层和菜单的背景更实，文字更易辨认。",
            local.reduce_transparency,
            system.system_reduced_transparency,
            ["transparency-default", "transparency-reduced"],
            |p, value| p.reduce_transparency = value,
        ))
        .child(save_state)
}

fn work_defaults(prefs: DisplayPreferences) -> El {
    use crate::api::dto::{OrchestrationProfileKind as Mode, PermissionTier as Permission};
    let follow = "记住上次选择";
    let mut modes = actions().min_w(0.0).shrink().role("radiogroup").label("Work 执行模式");
    for (key, mode) in [
        ("work-mode-remember", None),
        ("work-mode-standard", Some(Mode::Standard)),
        ("work-mode-boost", Some(Mode::Boost)),
    ] {
        modes = modes.child(choice(key, mode.map_or(follow, workdesk::tier_name),
            prefs.work_fixed_execution_tier == mode, move |p| p.work_fixed_execution_tier = mode));
    }
    let muted = tokens::tokens().text_tertiary;
    modes = modes.child(
        row().key("work-mode-pro")
            .role("radio").label("Pro，已锁定").checked(false)
            .disabled(true).focusable(false)
            .h(26.0).px(tokens::S3).items_center().gap(tokens::S1)
            .child(icons::icon("lock", 13.0, muted))
            .child(text("Pro").font(tokens::body()).color(muted)),
    );
    let mut permissions = actions().min_w(0.0).shrink().role("radiogroup").label("Work 任务权限");
    for (key, permission) in [
        ("work-access-remember", None),
        ("work-access-read", Some(Permission::ReadOnly)),
        ("work-access-project", Some(Permission::Restricted)),
        ("work-access-full", Some(Permission::FullAccess)),
    ] {
        permissions = permissions.child(choice(key, permission.map_or(follow, workdesk::permissions::label),
            prefs.work_fixed_permission_tier == permission, move |p| p.work_fixed_permission_tier = permission));
    }
    let mode_note = match prefs.work_fixed_execution_tier {
        Some(_) => "固定默认模式，临时切换只影响本次任务。".to_owned(),
        None => format!("下次使用 {}", workdesk::tier_name(prefs.work_execution_tier)),
    };
    let permission_note = match prefs.work_fixed_permission_tier {
        Some(_) => "固定默认权限，仍受项目权限限制。".to_owned(),
        None => format!("下次使用{}，受项目权限限制。", workdesk::permissions::label(prefs.work_permission())),
    };
    col().w_full().min_w(0.0).gap(tokens::S4)
        .child(setting("Work 执行模式", Some(hint(&mode_note)), modes))
        .child(setting("Work 任务权限", Some(hint(&permission_note)), permissions))
}

fn toggle(
    label: &str,
    description: &str,
    local: bool,
    system: bool,
    keys: [&'static str; 2],
    set: fn(&mut DisplayPreferences, bool),
) -> El {
    let group = actions()
        .role("radiogroup")
        .label(label)
        .child(choice(keys[0], "关闭", !local, move |p| set(p, false)))
        .child(choice(keys[1], "开启", local, move |p| set(p, true)));
    let note = if system {
        hint("系统已开启此选项。关闭系统设置后，将使用这里的选择。").role("status")
    } else {
        hint(description)
    };
    setting(label, Some(note), group)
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
            workdesk::defaults_changed(root, old);
            display::save(root);
        }
    })
    .key(key)
    .role("radio")
    .checked(selected)
}
