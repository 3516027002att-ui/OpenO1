//! Desktop preferences use the local display store. Models and memories use
//! the daemon and share the same reading width and section rhythm.

use rune::{El, TextEdit, col, row, text, text_input};

use crate::app::state::{Appearance, DisplayPreferences, ReplySize};
use crate::app::{ConnPhase, Screen};
use crate::ui::Root;
use crate::ui::adapter::display;
use crate::ui::{icons, kit, motion, shell, tokens, widgets, workdesk};

mod segmented;
use segmented::Preference;

pub(in crate::ui) enum MaxAgentsJob {
    Put {
        client: crate::api::client::Client,
        generation: u64,
        value: Option<u16>,
    },
    Refresh {
        client: crate::api::client::Client,
        generation: u64,
    },
}

pub(in crate::ui) enum StoragePolicyJob {
    Put {
        client: crate::api::client::Client,
        generation: u64,
        policy: crate::api::dto::StoragePolicy,
    },
    Refresh {
        client: crate::api::client::Client,
        generation: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxAgentsNotice {
    LocalSaved(Option<u16>),
    Synced(Option<u16>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaxAgentsSyncError {
    SendFailed,
    Daemon(String),
}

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
    pub max_agents_input: TextEdit,
    pub max_agents_dirty: bool,
    pub max_agents_error: Option<String>,
    pub max_agents_sync_error: Option<MaxAgentsSyncError>,
    pub max_agents_syncing: bool,
    pub max_agents_saving_local: bool,
    pub max_agents_local_save_failed: bool,
    pub max_agents_notice: Option<MaxAgentsNotice>,
    pub max_agents_sync_gen: u64,
    pub storage_policy_syncing: bool,
    pub storage_policy_sync_error: Option<String>,
    pub storage_policy_notice: Option<String>,
    pub storage_policy_sync_gen: u64,
    indicator_drag: Option<(Preference, f32)>,
}

fn format_max_agents_sync_error(
    err: &MaxAgentsSyncError,
    saving_local: bool,
    local_save_failed: bool,
) -> String {
    match err {
        MaxAgentsSyncError::SendFailed => "无法发起服务同步，将在重连后重试。".to_owned(),
        MaxAgentsSyncError::Daemon(msg) => {
            let prefix = if local_save_failed {
                "本机保存失败，且同步到服务失败："
            } else if saving_local {
                "同步到服务失败："
            } else {
                "已保存到本机，但同步到服务失败："
            };
            format!("{prefix}{msg}")
        }
    }
}

fn apply_max_agents_refresh_result(
    root: &mut Root,
    generation: u64,
    resp: &crate::api::dto::SettingsResponse,
) {
    if root.ui.settings.max_agents_sync_gen != generation
        || root.ui.settings.max_agents_dirty
        || root.ui.settings.max_agents_syncing
        || root.ui.settings.max_agents_sync_error.is_some()
        || root.app.prefs.display.work_max_concurrent_agents_pending_sync
    {
        return;
    }
    if let Some(raw) = resp.settings.get("work_max_concurrent_agents") {
        let parsed = match raw {
            serde_json::Value::Null => Some(None),
            serde_json::Value::Number(n) => n
                .as_u64()
                .filter(|v| (1..=256).contains(v))
                .map(|v| Some(v as u16)),
            _ => None,
        };
        if let Some(value) = parsed {
            if root.app.prefs.display.work_max_concurrent_agents != value {
                root.ui.settings.max_agents_notice = None;
            }
            root.app.prefs.display.work_max_concurrent_agents = value;
            sync_max_agents_input(root, value);
        }
    }
}

fn apply_max_agents_put_result(
    root: &mut Root,
    generation: u64,
    value: Option<u16>,
    result: Result<(), String>,
) {
    if root.ui.settings.max_agents_sync_gen != generation {
        return;
    }
    root.ui.settings.max_agents_syncing = false;
    match result {
        Ok(()) => {
            root.ui.settings.max_agents_sync_error = None;
            if !root.ui.settings.max_agents_dirty {
                root.app.prefs.display.work_max_concurrent_agents_pending_sync = false;
                display::save(root);
                root.ui.settings.max_agents_notice = Some(MaxAgentsNotice::Synced(value));
            }
        }
        Err(err) => {
            root.ui.settings.max_agents_notice = None;
            root.ui.settings.max_agents_sync_error = Some(MaxAgentsSyncError::Daemon(err));
        }
    }
}

pub(in crate::ui) fn on_display_saved(root: &mut Root, ok: bool) {
    if !root.ui.settings.max_agents_saving_local {
        if ok {
            root.ui.settings.max_agents_local_save_failed = false;
        }
        return;
    }
    root.ui.settings.max_agents_saving_local = false;
    root.ui.settings.max_agents_local_save_failed = !ok;
    if ok {
        if !root.ui.settings.max_agents_dirty
            && !root.ui.settings.max_agents_syncing
            && root.ui.settings.max_agents_sync_error.is_none()
            && root.app.prefs.display.work_max_concurrent_agents_pending_sync
        {
            root.ui.settings.max_agents_notice = Some(MaxAgentsNotice::LocalSaved(
                root.app.prefs.display.work_max_concurrent_agents,
            ));
        }
    } else if matches!(
        root.ui.settings.max_agents_notice,
        Some(MaxAgentsNotice::LocalSaved(_))
    ) {
        root.ui.settings.max_agents_notice = None;
    }
}

pub(in crate::ui) fn sync_max_agents_input(root: &mut Root, value: Option<u16>) {
    if !root.ui.settings.max_agents_dirty && !root.ui.settings.max_agents_syncing {
        let text = value.map_or_else(String::new, |n| n.to_string());
        root.ui.settings.max_agents_input = TextEdit::new(text);
    }
}

fn ensure_max_agents_writer(
    root: &mut Root,
) -> Option<&rune::task::Queue<MaxAgentsJob>> {
    let handle = root.ui.handle.clone()?;
    Some(root.ui.max_agents_writer.get_or_insert_with(|| {
        rune::task::queue("openo1-max-agents", move |job: MaxAgentsJob| {
            match job {
                MaxAgentsJob::Put {
                    client,
                    generation,
                    value,
                } => {
                    let json_val = value.map_or(serde_json::Value::Null, |n| serde_json::json!(n));
                    let result = crate::features::system::put_setting(
                        &client,
                        "work_max_concurrent_agents",
                        json_val,
                    );
                    handle.update(move |root, _| {
                        apply_max_agents_put_result(
                            root,
                            generation,
                            value,
                            result.map_err(|err| err.to_string()),
                        );
                    });
                }
                MaxAgentsJob::Refresh { client, generation } => {
                    let result = crate::features::models::settings(&client);
                    handle.update(move |root, _| {
                        if let Ok(resp) = result {
                            apply_max_agents_refresh_result(root, generation, &resp);
                        }
                    });
                }
            }
            std::ops::ControlFlow::Continue(())
        })
    }))
}

fn push_pending_max_agents(root: &mut Root, value: Option<u16>) {
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let generation = root.ui.settings.max_agents_sync_gen.wrapping_add(1);
    root.ui.settings.max_agents_sync_gen = generation;
    root.ui.settings.max_agents_sync_error = None;
    root.ui.settings.max_agents_notice = None;
    root.ui.settings.max_agents_syncing = true;
    if let Some(queue) = ensure_max_agents_writer(root) {
        if queue
            .send(MaxAgentsJob::Put {
                client,
                generation,
                value,
            })
            .is_err()
        {
            root.ui.settings.max_agents_syncing = false;
            root.ui.settings.max_agents_sync_error = Some(MaxAgentsSyncError::SendFailed);
        }
    } else {
        root.ui.settings.max_agents_syncing = false;
    }
}

pub(in crate::ui) fn sync_pending_max_agents(root: &mut Root) {
    if !root.app.prefs.display.work_max_concurrent_agents_pending_sync
        || root.app.prefs.display_loading
        || root.ui.settings.max_agents_dirty
        || root.ui.settings.max_agents_syncing
        || !workdesk::online(root)
    {
        return;
    }
    let value = root.app.prefs.display.work_max_concurrent_agents;
    push_pending_max_agents(root, value);
}

pub(in crate::ui) fn refresh_max_agents(root: &mut Root) {
    if root.app.prefs.display_loading
        || root.ui.settings.max_agents_dirty
        || root.ui.settings.max_agents_syncing
        || !workdesk::online(root)
    {
        return;
    }
    if root.app.prefs.display.work_max_concurrent_agents_pending_sync {
        let value = root.app.prefs.display.work_max_concurrent_agents;
        push_pending_max_agents(root, value);
        return;
    }
    if root.ui.settings.max_agents_sync_error.is_some() {
        return;
    }
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let generation = root.ui.settings.max_agents_sync_gen;
    if let Some(queue) = ensure_max_agents_writer(root) {
        let _ = queue.send(MaxAgentsJob::Refresh { client, generation });
    }
}

fn ensure_storage_policy_writer(
    root: &mut Root,
) -> Option<&rune::task::Queue<StoragePolicyJob>> {
    let handle = root.ui.handle.clone()?;
    Some(root.ui.storage_policy_writer.get_or_insert_with(|| {
        rune::task::queue("openo1-storage-policy", move |job: StoragePolicyJob| {
            match job {
                StoragePolicyJob::Put {
                    client,
                    generation,
                    policy,
                } => {
                    let result = crate::features::artifacts::put_storage_policy(&client, policy);
                    handle.update(move |root, _| {
                        if root.ui.settings.storage_policy_sync_gen != generation {
                            return;
                        }
                        root.ui.settings.storage_policy_syncing = false;
                        match result {
                            Ok(body) => {
                                root.ui.settings.storage_policy_sync_error = None;
                                root.app.prefs.display.library_storage_policy = body.policy;
                                root.app.prefs.display.library_storage_policy_pending_sync = false;
                                display::save(root);
                                root.ui.settings.storage_policy_notice =
                                    Some(format!("已同步存储策略：{}", body.policy.label()));
                            }
                            Err(err) => {
                                root.ui.settings.storage_policy_notice = None;
                                root.ui.settings.storage_policy_sync_error =
                                    Some(format!("已保存到本机，但同步到服务失败：{}", err.user_message()));
                            }
                        }
                    });
                }
                StoragePolicyJob::Refresh { client, generation } => {
                    let result = crate::features::artifacts::get_storage_policy(&client);
                    handle.update(move |root, _| {
                        if root.ui.settings.storage_policy_sync_gen != generation
                            || root.ui.settings.storage_policy_syncing
                            || root.ui.settings.storage_policy_sync_error.is_some()
                            || root.app.prefs.display.library_storage_policy_pending_sync
                        {
                            return;
                        }
                        if let Ok(body) = result
                            && root.app.prefs.display.library_storage_policy != body.policy
                        {
                            root.app.prefs.display.library_storage_policy = body.policy;
                            display::save(root);
                        }
                    });
                }
            }
            std::ops::ControlFlow::Continue(())
        })
    }))
}

fn push_pending_storage_policy(root: &mut Root, policy: crate::api::dto::StoragePolicy) {
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let generation = root.ui.settings.storage_policy_sync_gen.wrapping_add(1);
    root.ui.settings.storage_policy_sync_gen = generation;
    root.ui.settings.storage_policy_sync_error = None;
    root.ui.settings.storage_policy_notice = None;
    root.ui.settings.storage_policy_syncing = true;
    if let Some(queue) = ensure_storage_policy_writer(root) {
        if queue
            .send(StoragePolicyJob::Put {
                client,
                generation,
                policy,
            })
            .is_err()
        {
            root.ui.settings.storage_policy_syncing = false;
            root.ui.settings.storage_policy_sync_error =
                Some("无法发起服务同步，将在重连后重试。".to_owned());
        }
    } else {
        root.ui.settings.storage_policy_syncing = false;
    }
}

pub(in crate::ui) fn sync_pending_storage_policy(root: &mut Root) {
    if !root.app.prefs.display.library_storage_policy_pending_sync
        || root.app.prefs.display_loading
        || root.ui.settings.storage_policy_syncing
        || !workdesk::online(root)
        || !root.app.health.as_ref().is_some_and(|h| h.library_v2)
    {
        return;
    }
    let policy = root.app.prefs.display.library_storage_policy;
    push_pending_storage_policy(root, policy);
}

pub(in crate::ui) fn refresh_storage_policy(root: &mut Root) {
    if root.app.prefs.display_loading
        || root.ui.settings.storage_policy_syncing
        || !workdesk::online(root)
        || !root.app.health.as_ref().is_some_and(|h| h.library_v2)
    {
        return;
    }
    if root.app.prefs.display.library_storage_policy_pending_sync {
        let policy = root.app.prefs.display.library_storage_policy;
        push_pending_storage_policy(root, policy);
        return;
    }
    if root.ui.settings.storage_policy_sync_error.is_some() {
        return;
    }
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let generation = root.ui.settings.storage_policy_sync_gen;
    if let Some(queue) = ensure_storage_policy_writer(root) {
        let _ = queue.send(StoragePolicyJob::Refresh { client, generation });
    }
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
    page("settings", body)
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

    let mut list = col()
        .w_full()
        .gap(tokens::S4)
        .child(setting("外观", None, colors))
        .child(setting("回复字号", Some(preview), sizes))
        .child(Preference::Send.view(root))
        .child(Preference::Tokens.view(root))
        .child(work_defaults(root))
        .child(setting("侧栏宽度", None, reset))
        .child(setting("工作面板宽度", None, reset_panel))
        .child(widgets::divider())
        .child(toggle(
            "减少动态",
            local.reduce_motion,
            ["motion-full", "motion-reduced"],
            |p, value| p.reduce_motion = value,
        ))
        .child(toggle(
            "减少透明度",
            local.reduce_transparency,
            ["transparency-default", "transparency-reduced"],
            |p, value| p.reduce_transparency = value,
        ))
        .child(toggle(
            "自动修正中/英文句号",
            local.auto_normalize_period,
            ["period-auto-off", "period-auto-on"],
            |p, value| p.auto_normalize_period = value,
        ));
    if prefs.display_unsaved {
        list = list.child(error_note("当前设置已生效，但未能保存到本机。", display::save));
    } else if prefs.display_saving.is_some() {
        list = list.child(hint("正在保存到本机…").role("status"));
    }
    list
}

fn work_defaults(root: &Root) -> El {
    let prefs = root.app.prefs.display;
    use crate::api::dto::{OrchestrationProfileKind as Mode, PermissionTier as Permission};
    let follow = "记住上次选择";
    let mut modes = actions().min_w(0.0).shrink().role("radiogroup").label("Work 执行模式");
    for (key, mode) in [
        ("work-mode-remember", None),
        ("work-mode-standard", Some(Mode::Standard)),
        ("work-mode-boost", Some(Mode::Boost)),
        ("work-mode-workflow", Some(Mode::Workflow)),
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
    let mut permissions = actions().min_w(0.0).shrink().role("radiogroup").label("默认权限（Chat 与 Work）");
    for (key, permission) in [
        ("work-access-remember", None),
        ("work-access-read", Some(Permission::ReadOnly)),
        ("work-access-project", Some(Permission::Restricted)),
        ("work-access-full", Some(Permission::FullAccess)),
    ] {
        permissions = permissions.child(choice(key, permission.map_or(follow, workdesk::permissions::label),
            prefs.work_fixed_permission_tier == permission, move |p| p.work_fixed_permission_tier = permission));
    }
    col().w_full().min_w(0.0).gap(tokens::S4)
        .child(setting("Work 执行模式", None, modes))
        .child(setting(
            "默认权限（Chat 与 Work）",
            Some(widgets::caption("默认完全权限；改为受限或只读后，读写将限制在工作区内。").wrap()),
            permissions,
        ))
        .child(max_concurrent_agents_row(root))
        .child(storage_policy_row(root, prefs.library_storage_policy))
}

fn apply_max_concurrent_agents(root: &mut Root, force_value: Option<Option<u16>>) {
    if root.app.prefs.display_loading || root.ui.settings.max_agents_input.is_composing() {
        return;
    }
    let parsed: Option<u16> = match force_value {
        Some(explicit) => {
            root.ui.settings.max_agents_input =
                TextEdit::new(explicit.map_or_else(String::new, |n| n.to_string()));
            explicit
        }
        None => {
            let raw = root.ui.settings.max_agents_input.text.trim().to_owned();
            if raw.is_empty() {
                root.ui.settings.max_agents_input = TextEdit::new(String::new());
                None
            } else if raw.bytes().all(|b| b.is_ascii_digit()) {
                match raw.parse::<u16>() {
                    Ok(n) if (1..=256).contains(&n) => {
                        root.ui.settings.max_agents_input = TextEdit::new(n.to_string());
                        Some(n)
                    }
                    _ => {
                        root.ui.settings.max_agents_notice = None;
                        root.ui.settings.max_agents_error =
                            Some("请输入 1 到 256 之间的整数，或留空使用默认值。".to_owned());
                        return;
                    }
                }
            } else {
                root.ui.settings.max_agents_notice = None;
                root.ui.settings.max_agents_error =
                    Some("请输入 1 到 256 之间的纯数字整数，或留空使用默认值。".to_owned());
                return;
            }
        }
    };
    root.ui.settings.max_agents_error = None;
    root.ui.settings.max_agents_sync_error = None;
    root.ui.settings.max_agents_local_save_failed = false;
    root.ui.settings.max_agents_notice = None;
    root.ui.settings.max_agents_dirty = false;
    root.app.prefs.display.work_max_concurrent_agents = parsed;
    root.app.prefs.display.work_max_concurrent_agents_pending_sync = true;
    display::save(root);
    // `display::save` persists asynchronously: do NOT read the prior save's
    // `display_unsaved` flag as the result of the write just requested.
    let save_in_flight = root.app.prefs.display_saving.is_some();
    root.ui.settings.max_agents_saving_local = save_in_flight;
    root.ui.settings.max_agents_local_save_failed =
        !save_in_flight && root.app.prefs.display_unsaved;
    let generation = root.ui.settings.max_agents_sync_gen.wrapping_add(1);
    root.ui.settings.max_agents_sync_gen = generation;
    if workdesk::online(root)
        && let Some(client) = root.app.client.clone()
    {
        root.ui.settings.max_agents_syncing = true;
        if let Some(queue) = ensure_max_agents_writer(root)
            && queue
                .send(MaxAgentsJob::Put {
                    client,
                    generation,
                    value: parsed,
                })
                .is_err()
        {
            root.ui.settings.max_agents_syncing = false;
            root.ui.settings.max_agents_sync_error = Some(MaxAgentsSyncError::SendFailed);
        }
    } else {
        root.ui.settings.max_agents_syncing = false;
    }
}

fn max_agents_status_message(root: &Root) -> Option<(String, &'static str, bool)> {
    let s = &root.ui.settings;
    if let Some(err) = &s.max_agents_error {
        Some((err.clone(), "alert", true))
    } else if let Some(err) = &s.max_agents_sync_error {
        Some((
            format_max_agents_sync_error(err, s.max_agents_saving_local, s.max_agents_local_save_failed),
            "alert",
            true,
        ))
    } else if s.max_agents_local_save_failed {
        let msg = if matches!(s.max_agents_notice, Some(MaxAgentsNotice::Synced(_))) {
            "已同步到服务，但未能保存到本机，请重试。"
        } else {
            "未能保存到本机，请重试。"
        };
        Some((msg.to_owned(), "alert", true))
    } else if s.max_agents_syncing {
        Some(("正在同步到服务…".to_owned(), "status", false))
    } else if s.max_agents_saving_local {
        Some(("正在保存到本机…".to_owned(), "status", false))
    } else if let Some(notice) = s.max_agents_notice {
        let status = match notice {
            MaxAgentsNotice::Synced(Some(n)) => {
                format!("已设定为最多同时运行 {n} 个 Agent（对运行中的工作流实时生效）。")
            }
            MaxAgentsNotice::Synced(None) => "已恢复为按 CPU 核数自动决定上限。".to_owned(),
            MaxAgentsNotice::LocalSaved(Some(n)) => {
                format!("已保存到本机（上限 {n}），连接服务后同步生效。")
            }
            MaxAgentsNotice::LocalSaved(None) => {
                "已保存到本机（自动），连接服务后同步生效。".to_owned()
            }
        };
        Some((status, "status", false))
    } else {
        None
    }
}

fn max_concurrent_agents_row(root: &Root) -> El {
    let t = tokens::tokens();
    let current = root.app.prefs.display.work_max_concurrent_agents;
    let detail_text = max_agents_status_message(root).map(|(msg, role, is_err)| {
        let el = hint(&msg).role(role);
        if is_err {
            el.color(t.warn)
        } else if root.ui.settings.max_agents_notice.is_some()
            && !root.ui.settings.max_agents_syncing
            && !root.ui.settings.max_agents_saving_local
        {
            el.color(t.success)
        } else {
            el
        }
    });
    let input = text_input(&root.ui.settings.max_agents_input, tokens::tabular(tokens::body()))
        .single_line()
        .key("settings-max-concurrent-agents")
        .label("同时运行的 Agent 上限")
        .placeholder("自动（1–256）", t.text_tertiary)
        .color(t.text)
        .w(116.0)
        .h(32.0)
        .px(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .on_edit(|root: &mut Root| {
            root.ui.settings.max_agents_dirty = true;
            root.ui.settings.max_agents_error = None;
            root.ui.settings.max_agents_sync_error = None;
            root.ui.settings.max_agents_local_save_failed = false;
            root.ui.settings.max_agents_notice = None;
            &mut root.ui.settings.max_agents_input
        })
        .on_submit(|root: &mut Root, _tx: &mut rune::Tx| {
            apply_max_concurrent_agents(root, None);
        });
    let apply_btn = widgets::button("应用", widgets::Tone::Secondary, |root| {
        apply_max_concurrent_agents(root, None);
    })
    .key("settings-max-agents-apply");
    let reset_btn = widgets::button("恢复自动", widgets::Tone::Secondary, |root| {
        apply_max_concurrent_agents(root, Some(None));
    })
    .key("settings-max-agents-reset")
    .disabled(current.is_none())
    .focusable(current.is_some());
    setting(
        "同时运行的 Agent 上限",
        detail_text,
        actions().child(input).child(apply_btn).child(reset_btn),
    )
}

fn storage_policy_row(root: &Root, current: crate::api::dto::StoragePolicy) -> El {
    use crate::api::dto::StoragePolicy;
    let t = tokens::tokens();
    let detail_text = if let Some(err) = &root.ui.settings.storage_policy_sync_error {
        Some(hint(err).role("alert").color(t.warn))
    } else if root.ui.settings.storage_policy_syncing {
        Some(hint("正在同步到服务…").role("status"))
    } else if let Some(notice) = &root.ui.settings.storage_policy_notice {
        Some(hint(notice).role("status").color(t.success))
    } else {
        None
    };
    let mut group = actions().min_w(0.0).shrink().role("radiogroup").label("资料库存储");
    for (key, policy) in [
        ("storage-policy-smart", StoragePolicy::Smart),
        ("storage-policy-managed", StoragePolicy::AlwaysManaged),
        ("storage-policy-external", StoragePolicy::AlwaysExternal),
    ] {
        let selected = current == policy;
        group = group.child(
            widgets::chip(policy.label(), selected, move |root| {
                let prefs = &mut root.app.prefs;
                if prefs.display.library_storage_policy != policy
                    || root.ui.settings.storage_policy_sync_error.is_some()
                {
                    prefs.display.library_storage_policy = policy;
                    prefs.display.library_storage_policy_pending_sync = true;
                    display::save(root);
                    if workdesk::online(root)
                        && root.app.health.as_ref().is_some_and(|h| h.library_v2)
                    {
                        push_pending_storage_policy(root, policy);
                    } else {
                        root.ui.settings.storage_policy_sync_error = None;
                        root.ui.settings.storage_policy_notice =
                            Some("已保存到本机，连接服务后同步生效。".to_owned());
                    }
                }
            })
            .key(key)
            .role("radio")
            .checked(selected),
        );
    }
    setting("资料库存储", detail_text, group)
}

fn toggle(
    label: &str,
    local: bool,
    keys: [&'static str; 2],
    set: fn(&mut DisplayPreferences, bool),
) -> El {
    let group = actions()
        .role("radiogroup")
        .label(label)
        .child(choice(keys[0], "关闭", !local, move |p| set(p, false)))
        .child(choice(keys[1], "开启", local, move |p| set(p, true)));
    setting(label, None, group)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::SettingsResponse;
    use std::collections::BTreeMap;

    fn settings_resp(val: serde_json::Value) -> SettingsResponse {
        let mut settings = BTreeMap::new();
        settings.insert("work_max_concurrent_agents".to_owned(), val);
        SettingsResponse { settings }
    }

    #[test]
    fn max_agents_state_machine_guards_stale_flags_notices_and_offline_edits() {
        let mut root = Root::new();
        // Idle Settings row renders no static descriptive hint (PRD §6.5).
        assert!(max_agents_status_message(&root).is_none());

        // Stale `display_unsaved` from an earlier unrelated save must not poison
        // the sync error prefix while the new local save is still in flight.
        root.app.prefs.display_unsaved = true;
        root.app.prefs.display.work_max_concurrent_agents = Some(12);
        root.app.prefs.display.work_max_concurrent_agents_pending_sync = true;
        root.ui.settings.max_agents_saving_local = true;
        root.ui.settings.max_agents_sync_gen = 7;
        apply_max_agents_put_result(&mut root, 7, Some(12), Err("503 down".to_owned()));
        let (msg, role, is_err) = max_agents_status_message(&root).unwrap();
        assert_eq!((role, is_err), ("alert", true));
        assert_eq!(msg, "同步到服务失败：503 down");

        // When the in-flight save completes OK, the message updates to reflect it.
        on_display_saved(&mut root, true);
        let (msg, _, _) = max_agents_status_message(&root).unwrap();
        assert_eq!(msg, "已保存到本机，但同步到服务失败：503 down");

        // Refresh must NOT overwrite local value while pending_sync or sync_error is set.
        apply_max_agents_refresh_result(&mut root, 7, &settings_resp(serde_json::json!(4)));
        assert_eq!(root.app.prefs.display.work_max_concurrent_agents, Some(12));

        // Put succeeds while local save fails: report both truths honestly.
        root.ui.settings.max_agents_sync_error = None;
        root.ui.settings.max_agents_saving_local = true;
        root.ui.settings.max_agents_sync_gen = 8;
        apply_max_agents_put_result(&mut root, 8, Some(12), Ok(()));
        assert!(!root.app.prefs.display.work_max_concurrent_agents_pending_sync);
        on_display_saved(&mut root, false);
        let (msg, role, is_err) = max_agents_status_message(&root).unwrap();
        assert_eq!((role, is_err), ("alert", true));
        assert_eq!(msg, "已同步到服务，但未能保存到本机，请重试。");

        // Offline local save notice stays fixed across Offline <-> Ready transitions.
        root.ui.settings.max_agents_local_save_failed = false;
        root.ui.settings.max_agents_notice = None;
        root.app.prefs.display.work_max_concurrent_agents_pending_sync = true;
        root.ui.settings.max_agents_saving_local = true;
        on_display_saved(&mut root, true);
        root.app.conn.phase = ConnPhase::Offline;
        let (offline_msg, role, is_err) = max_agents_status_message(&root).unwrap();
        assert_eq!((role, is_err), ("status", false));
        assert_eq!(offline_msg, "已保存到本机（上限 12），连接服务后同步生效。");
        root.app.conn.phase = ConnPhase::Ready;
        let (ready_msg, _, _) = max_agents_status_message(&root).unwrap();
        assert_eq!(ready_msg, offline_msg);

        // Once pending_sync is cleared, Refresh applies external daemon updates AND
        // clears stale Synced notice so UI never claims "12" while showing "6".
        root.app.prefs.display.work_max_concurrent_agents_pending_sync = false;
        root.ui.settings.max_agents_notice = Some(MaxAgentsNotice::Synced(Some(12)));
        root.ui.settings.max_agents_dirty = true;
        apply_max_agents_refresh_result(&mut root, 8, &settings_resp(serde_json::json!(6)));
        assert_eq!(root.app.prefs.display.work_max_concurrent_agents, Some(12));
        root.ui.settings.max_agents_dirty = false;
        apply_max_agents_refresh_result(&mut root, 8, &settings_resp(serde_json::json!(6)));
        assert_eq!(root.app.prefs.display.work_max_concurrent_agents, Some(6));
        assert_eq!(root.ui.settings.max_agents_input.text, "6");
        assert!(root.ui.settings.max_agents_notice.is_none());
    }
}
