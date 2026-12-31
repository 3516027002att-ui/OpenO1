//! Desktop preferences use the local display store. Models and memories use
//! the daemon and share the same reading width and section rhythm.

use rune::{El, TextEdit, col, row, text, text_input};

use crate::api::dto::StoragePolicy;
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StorageWrite {
    #[default]
    Idle,
    Saving,
    Saved,
    Failed,
}

#[derive(Debug, PartialEq, Eq)]
enum StorageNote {
    Pending(&'static str),
    Saved(&'static str),
    Error(String),
}

pub(in crate::ui) enum StoragePolicyJob {
    Put {
        client: crate::api::client::Client,
        generation: u64,
        daemon: u64,
        policy: StoragePolicy,
    },
    Refresh {
        client: crate::api::client::Client,
        generation: u64,
        daemon: u64,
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
    storage_write: StorageWrite,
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
    let write = &mut root.ui.settings.storage_write;
    if matches!(*write, StorageWrite::Saving | StorageWrite::Failed) {
        *write = if ok { StorageWrite::Saved } else { StorageWrite::Failed };
    }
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

fn save_policy_locally(root: &mut Root) {
    root.ui.settings.storage_write = StorageWrite::Saving;
    display::save(root);
}

fn select_storage_policy(root: &mut Root, policy: StoragePolicy) {
    if root.app.prefs.display_loading || root.app.prefs.display.library_storage_policy == policy {
        return;
    }
    let settings = &mut root.ui.settings;
    settings.storage_policy_sync_gen = settings.storage_policy_sync_gen.wrapping_add(1);
    settings.storage_policy_syncing = false;
    settings.storage_policy_sync_error = None;
    root.app.prefs.display.library_storage_policy = policy;
    root.app.prefs.display.library_storage_policy_pending_sync = true;
    save_policy_locally(root);
    sync_pending_storage_policy(root);
}

fn apply_storage_policy_result(
    root: &mut Root,
    generation: u64,
    daemon: u64,
    result: Result<StoragePolicy, String>,
) {
    let settings = &mut root.ui.settings;
    if settings.storage_policy_sync_gen != generation {
        return;
    }
    settings.storage_policy_syncing = false;
    if root.app.conn.daemon_generation != daemon {
        sync_pending_storage_policy(root);
        return;
    }
    match result {
        Ok(policy) if policy == root.app.prefs.display.library_storage_policy => {
            settings.storage_policy_sync_error = None;
            root.app.prefs.display.library_storage_policy_pending_sync = false;
            save_policy_locally(root);
        }
        Ok(_) => settings.storage_policy_sync_error = Some("服务返回的策略与所选项不一致".into()),
        Err(error) => settings.storage_policy_sync_error = Some(error),
    }
}

fn ensure_storage_policy_writer(
    root: &mut Root,
) -> Option<&rune::task::Queue<StoragePolicyJob>> {
    let handle = root.ui.handle.clone()?;
    Some(root.ui.storage_policy_writer.get_or_insert_with(|| {
        rune::task::queue("openo1-storage-policy", move |job: StoragePolicyJob| {
            match job {
                StoragePolicyJob::Put { client, generation, daemon, policy } => {
                    let result = crate::features::artifacts::put_storage_policy(&client, policy)
                        .map(|body| body.policy)
                        .map_err(|e| e.user_message());
                    handle.update(move |root, tx| {
                        apply_storage_policy_result(root, generation, daemon, result);
                        if root.ui.settings.storage_policy_sync_gen == generation
                            && root.ui.settings.storage_policy_sync_error.is_some()
                        {
                            reveal_policy_error(root, tx);
                        }
                    });
                }
                StoragePolicyJob::Refresh { client, generation, daemon } => {
                    let result = crate::features::artifacts::get_storage_policy(&client);
                    handle.update(move |root, _| {
                        if root.ui.settings.storage_policy_sync_gen != generation
                            || root.app.conn.daemon_generation != daemon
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
                            save_policy_locally(root);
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
    root.ui.settings.storage_policy_syncing = true;
    let daemon = root.app.conn.daemon_generation;
    if let Some(queue) = ensure_storage_policy_writer(root) {
        if queue
            .send(StoragePolicyJob::Put {
                client,
                generation,
                daemon,
                policy,
            })
            .is_err()
        {
            root.ui.storage_policy_writer = None;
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
    let generation = root.ui.settings.storage_policy_sync_gen.wrapping_add(1);
    root.ui.settings.storage_policy_sync_gen = generation;
    let daemon = root.app.conn.daemon_generation;
    if let Some(queue) = ensure_storage_policy_writer(root)
        && queue.send(StoragePolicyJob::Refresh { client, generation, daemon }).is_err()
    {
        root.ui.storage_policy_writer = None;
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

pub fn view(root: &Root, width: f32) -> El {
    use crate::app::state::SettingsTab;
    let t = tokens::tokens();
    let active_tab = root.app.nav.settings_tab;
    let stacked = width < 640.0;
    let nav_w = if stacked { width } else { 156.0 };
    let content_w = if stacked {
        (width - 2.0 * tokens::S6).max(240.0).min(760.0)
    } else {
        (width - nav_w - 1.0 - 2.0 * tokens::S6).max(240.0).min(760.0)
    };

    let nav_items = [
        (SettingsTab::General, "settings-nav-general", "settings", "常规"),
        (SettingsTab::Models, "settings-nav-models", "model", "模型"),
        (SettingsTab::Memory, "settings-nav-memory", "memory", "记忆"),
        (SettingsTab::Shortcuts, "settings-nav-shortcuts", "keyboard", "快捷键"),
    ];
    let nav_el = if stacked {
        let mut bar = row()
            .key("settings-nav")
            .role("tablist")
            .label("设置分类")
            .w_full()
            .px(tokens::S4)
            .py(tokens::S2)
            .gap(tokens::S1)
            .flex_wrap()
            .items_center()
            .fill(t.bg);
        for (tab, key, icon_name, label) in nav_items {
            let selected = active_tab == tab;
            bar = bar.child(nav_item(key, icon_name, label, selected, tab, false));
        }
        bar
    } else {
        let mut rail = col()
            .key("settings-nav")
            .role("tablist")
            .label("设置分类")
            .w(nav_w)
            .min_w(nav_w)
            .h_full()
            .px(tokens::S3)
            .py(tokens::S4)
            .gap(2.0)
            .child(
                text("设置")
                    .font(tokens::title())
                    .color(t.text)
                    .px(10.0)
                    .pb(tokens::S2),
            );
        for (tab, key, icon_name, label) in nav_items {
            let selected = active_tab == tab;
            rail = rail.child(nav_item(key, icon_name, label, selected, tab, true));
        }
        rail
    };

    let content = match active_tab {
        SettingsTab::General => {
            let mut body = col()
                .w_full()
                .min_w(0.0)
                .gap(tokens::S4)
                .child(text("常规").font(tokens::title()).color(t.text));
            if root.app.prefs.display_loading {
                body = body.child(hint("正在读取本机偏好…").role("status"));
            } else {
                body = body.child(preferences(root, content_w));
            }
            page("settings", body)
        }
        SettingsTab::Models => page(
            "models",
            col()
                .w_full()
                .min_w(0.0)
                .gap(tokens::S4)
                .child(text("模型").font(tokens::title()).color(t.text))
                .child(crate::ui::models_view::content(root)),
        ),
        SettingsTab::Memory => page(
            "memory",
            col()
                .w_full()
                .min_w(0.0)
                .gap(tokens::S4)
                .child(text("记忆").font(tokens::title()).color(t.text))
                .child(crate::ui::memory_view::view(root)),
        ),
        SettingsTab::Shortcuts => page("shortcuts", shortcuts_view(root)),
    };

    if stacked {
        col()
            .key("screen-settings")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(nav_el)
            .child(widgets::divider())
            .child(col().w_full().grow(1.0).min_h(0.0).child(content))
    } else {
        row()
            .key("screen-settings")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(nav_el)
            .child(rune::el().w(1.0).h_full().fill(t.separator))
            .child(col().grow(1.0).min_w(0.0).h_full().min_h(0.0).child(content))
    }
}

fn nav_item(
    key: &'static str,
    icon_name: &'static str,
    label: &'static str,
    selected: bool,
    tab: crate::app::state::SettingsTab,
    full_width: bool,
) -> El {
    let t = tokens::tokens();
    let mut item = row()
        .key(key)
        .role("tab")
        .label(label)
        .checked(selected)
        .focusable(true)
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .radius(tokens::RADIUS_SM)
        .items_center()
        .fill(if selected {
            t.accent_soft
        } else {
            rune::Color::TRANSPARENT
        })
        .hover(t.text.alpha(0.055))
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(
            icon_name,
            16.0,
            if selected {
                t.accent_text
            } else {
                t.text_secondary
            },
        ))
        .child(
            text(label)
                .font(rune::TextStyle::new(14.0, if selected { 580.0 } else { 450.0 }).lh(20.0))
                .color(if selected { t.accent_text } else { t.text }),
        )
        .on_press(move |root: &mut Root, tx: &mut rune::Tx| {
            shell::go_settings(root, tab, tx);
        });
    if full_width {
        item = item.w_full();
    }
    item
}

fn shortcuts_view(root: &Root) -> El {
    let t = tokens::tokens();
    let key = root.app.prefs.display.send_key;
    let rows = [
        ("Ctrl + N", "新对话或新建任务"),
        ("Ctrl + K", "查找会话或任务"),
        ("Ctrl + 1 / 2", "切换 Chat / Work"),
        (key.shortcut(), "发送消息、指令或启动任务"),
        (
            "Shift + Enter",
            if key.enter_newline() {
                "换行，也可直接按 Enter"
            } else {
                "换行"
            },
        ),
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
        ("Ctrl + B", "展开或收起侧栏"),
        ("Ctrl + \\", "折叠工作面板"),
        ("Ctrl + ,", "打开设置"),
        ("Ctrl + Alt + S", "全局截图"),
        ("Ctrl + Alt + Esc", "全局急停"),
        ("?", "打开快捷键页"),
        ("P / R / W / A", "会话操作菜单内：置顶 / 重命名 / 新窗口 / 归档"),
    ];
    let mut list = col()
        .key("shortcuts")
        .w_full()
        .min_w(0.0)
        .gap(tokens::S3)
        .child(text("快捷键").font(tokens::title()).color(t.text));
    for (index, (keys, what)) in rows.into_iter().enumerate() {
        if index > 0 {
            list = list.child(widgets::divider());
        }
        list = list.child(
            row()
                .key(keys)
                .w_full()
                .py(2.0)
                .gap(tokens::S4)
                .items_center()
                .child(text(keys).font(tokens::mono()).color(t.text).w(150.0))
                .child(
                    text(what)
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }
    list
}

fn group(key: &'static str, name: &str) -> El {
    let t = tokens::tokens();
    col().key(key).w_full().min_w(0.0).gap(tokens::S2)
        .role("group").label(name)
        .child(row().items_center().w_full().gap(tokens::S3)
            .child(text(name).font(rune::TextStyle::new(13.0, 550.0).lh(19.0)).color(t.accent_text))
            .child(widgets::divider().min_w(0.0).grow(1.0)))
}

fn setting(label: &str, controls: El, stacked: bool) -> El {
    let title = text(label).font(tokens::body()).color(tokens::tokens().text);
    if stacked {
        col().w_full().min_w(0.0).gap(6.0).child(title).child(controls.w_full())
    } else {
        actions().w_full().min_w(0.0)
            .child(title.min_w(160.0).grow(1.0))
            .child(controls)
    }
}

fn preferences(root: &Root, width: f32) -> El {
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
        sizes = sizes.child(choice_with_font(
            key,
            name,
            local.reply_size == size,
            kit::reply_font(size),
            move |p| p.reply_size = size,
        ));
    }
    let sidebar_width = local.sidebar_width;
    let reset = widgets::button("恢复默认宽度", widgets::Tone::Secondary, |root| {
        if !root.app.prefs.display_loading && root.app.prefs.display.sidebar_width.take().is_some()
        {
            display::save(root);
        }
    })
    .key("settings-reset-sidebar")
    .disabled(sidebar_width.is_none())
    .focusable(sidebar_width.is_some());
    let manual_width = local.panel_widths() != Default::default();
    let reset_panel = widgets::button("全部恢复自动宽度", widgets::Tone::Secondary, |root| {
        if !root.app.prefs.display_loading
            && root.app.prefs.display.reset_panel_widths()
        {
            display::save(root);
        }
    })
    .key("settings-reset-right-panel")
    .disabled(!manual_width)
    .focusable(manual_width);

    let display = group("settings-display", "显示与阅读")
        .child(setting("外观", colors, false))
        .child(setting("回复字号", sizes, false))
        .child(setting("侧栏宽度", reset, false))
        .child(setting("工作面板宽度", reset_panel, false))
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
        ));
    let input = group("settings-input", "输入与统计")
        .child(Preference::Send.view(root))
        .child(Preference::Tokens.view(root))
        .child(toggle(
            "自动修正中/英文句号",
            local.auto_normalize_period,
            ["period-auto-off", "period-auto-on"],
            |p, value| p.auto_normalize_period = value,
        ));
    let mut list = col().w_full().min_w(0.0).gap(tokens::S4)
        .child(display)
        .child(input)
        .child(work_defaults(root, width))
        .child(group("settings-storage", "资料库存储")
            .child(storage_policy_row(root, width)));
    if prefs.display_unsaved && root.ui.settings.storage_write != StorageWrite::Failed {
        list = list.child(error_note("当前设置已生效，但未能保存到本机。", display::save));
    } else if prefs.display_saving.is_some() && root.ui.settings.storage_write != StorageWrite::Saving {
        list = list.child(hint("正在保存到本机…").role("status"));
    }
    list
}

fn work_defaults(root: &Root, width: f32) -> El {
    let prefs = root.app.prefs.display;
    use crate::api::dto::{OrchestrationProfileKind as Mode, PermissionTier as Permission};
    let follow = "记住上次选择";
    let compact = width < 520.0;
    let pad = if compact { 6.0 } else { tokens::S3 };
    let mut modes = actions().min_w(0.0).role("radiogroup").label("Work 执行模式");
    for (key, mode) in [
        ("work-mode-remember", None),
        ("work-mode-standard", Some(Mode::Standard)),
        ("work-mode-boost", Some(Mode::Boost)),
        ("work-mode-workflow", Some(Mode::Workflow)),
        ("work-mode-swarm", Some(Mode::Swarm)),
    ] {
        modes = modes.child(choice(key, mode.map_or(follow, workdesk::tier_name),
            prefs.work_fixed_execution_tier == mode, move |p| p.work_fixed_execution_tier = mode).px(pad));
    }
    let muted = tokens::tokens().text_tertiary;
    modes = modes.child(
        row().key("work-mode-pro")
            .role("radio").label("Pro，已锁定").checked(false)
            .disabled(true).focusable(false)
            .h(26.0).px(pad).items_center().gap(tokens::S1)
            .child(icons::icon("lock", 13.0, muted))
            .child(text("Pro").font(tokens::body()).color(muted)),
    );
    let mut permissions = actions().min_w(0.0).role("radiogroup").label("Chat 与 Work 默认权限");
    for (key, permission) in [
        ("work-access-remember", None),
        ("work-access-read", Some(Permission::ReadOnly)),
        ("work-access-project", Some(Permission::Restricted)),
        ("work-access-full", Some(Permission::FullAccess)),
    ] {
        permissions = permissions.child(choice(key, permission.map_or(follow, workdesk::permissions::label),
            prefs.work_fixed_permission_tier == permission, move |p| p.work_fixed_permission_tier = permission).px(pad));
    }
    group("settings-execution", "执行与权限")
        .child(setting("Work 执行模式", modes, width < 756.0))
        .child(setting("默认权限", permissions, width < 546.0))
        .child(max_concurrent_agents_row(root, width))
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

fn max_concurrent_agents_row(root: &Root, width: f32) -> El {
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
    col().w_full().min_w(0.0).gap(tokens::S1)
        .child(setting(
            "同时运行的 Agent 上限",
            actions().child(input).child(apply_btn).child(reset_btn),
            width < 480.0,
        ))
        .children(detail_text)
}

fn storage_note(root: &Root) -> Option<StorageNote> {
    let settings = &root.ui.settings;
    let pending = root.app.prefs.display.library_storage_policy_pending_sync;
    if settings.storage_write == StorageWrite::Failed {
        let message = if let Some(error) = &settings.storage_policy_sync_error {
            format!("本机保存失败，服务同步也失败了。{error}")
        } else if !pending {
            "服务已同步，本机保存失败。".into()
        } else if settings.storage_policy_syncing {
            "本机保存失败，服务正在同步。".into()
        } else {
            "仅本次窗口生效，未能保存到本机。".into()
        };
        return Some(StorageNote::Error(message));
    }
    if let Some(error) = &settings.storage_policy_sync_error {
        let local = if settings.storage_write == StorageWrite::Saving {
            "正在保存到本机"
        } else {
            "已存到本机"
        };
        return Some(StorageNote::Error(format!("{local}，服务同步失败。{error}")));
    }
    if settings.storage_write == StorageWrite::Saving {
        Some(StorageNote::Pending("正在保存到本机…"))
    } else if settings.storage_policy_syncing {
        Some(StorageNote::Pending("正在同步到服务…"))
    } else if pending {
        let message = if workdesk::online(root) && root.app.health.as_ref().is_some_and(|h| !h.library_v2) {
            "已存到本机，当前服务版本不支持同步。"
        } else {
            "已存到本机，连接服务后同步。"
        };
        Some(StorageNote::Pending(message))
    } else if settings.storage_write == StorageWrite::Saved {
        Some(StorageNote::Saved("已保存到本机并同步到服务。"))
    } else {
        None
    }
}

pub(in crate::ui) fn reveal_policy_error(root: &Root, tx: &mut rune::Tx) {
    if root.app.nav.screen == Screen::Settings
        && root.app.nav.settings_tab == crate::app::state::SettingsTab::General
        && matches!(storage_note(root), Some(StorageNote::Error(_)))
    {
        tx.scroll_into_view_in("settings", "storage-policy-row");
    }
}

fn retry_storage_policy(root: &mut Root) {
    if root.ui.settings.storage_write == StorageWrite::Failed {
        save_policy_locally(root);
    }
    sync_pending_storage_policy(root);
}

fn storage_policy_row(root: &Root, width: f32) -> El {
    let current = root.app.prefs.display.library_storage_policy;
    let t = tokens::tokens();
    let mut group = actions().min_w(0.0).shrink().role("radiogroup").label("资料库存储");
    for (key, policy) in [
        ("storage-policy-smart", StoragePolicy::Smart),
        ("storage-policy-managed", StoragePolicy::AlwaysManaged),
        ("storage-policy-external", StoragePolicy::AlwaysExternal),
    ] {
        let selected = current == policy;
        group = group.child(
            widgets::chip(policy.label(), selected, move |root| select_storage_policy(root, policy))
            .key(key)
            .role("radio")
            .checked(selected),
        );
    }
    let note = storage_note(root).map(|note| match note {
        StorageNote::Pending(message) => hint(message).role("status"),
        StorageNote::Saved(message) => hint(message).role("status").color(t.success),
        StorageNote::Error(message) => row()
            .w_full().min_w(0.0).items_center().gap(tokens::S2)
            .child(hint(&message).role("alert").min_w(0.0).grow(1.0).color(t.warn))
            .child(widgets::button("重试", widgets::Tone::Secondary, retry_storage_policy)
                .key("storage-policy-retry").label("重试保存存储策略")),
    });
    col().key("storage-policy-row").w_full().gap(tokens::S1).pb(tokens::S4)
        .child(setting("存储策略", group, width < 480.0))
        .children(note)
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
    setting(label, group, false)
}

fn choice(
    key: &'static str,
    label: &'static str,
    selected: bool,
    apply: impl Fn(&mut DisplayPreferences) + 'static,
) -> El {
    choice_with_font(key, label, selected, tokens::body(), apply)
}

fn choice_with_font(
    key: &'static str,
    label: &'static str,
    selected: bool,
    font: rune::TextStyle,
    apply: impl Fn(&mut DisplayPreferences) + 'static,
) -> El {
    widgets::chip_with_role("radio", label, selected, font, move |root, _| {
        let prefs = &mut root.app.prefs;
        let old = prefs.display;
        apply(&mut prefs.display);
        if prefs.display != old {
            workdesk::defaults_changed(root, old);
            display::save(root);
        }
    })
    .key(key)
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
    fn storage_policy_never_confirms_a_failed_local_write() {
        let mut root = Root::new();
        let daemon = root.app.conn.daemon_generation;
        select_storage_policy(&mut root, StoragePolicy::AlwaysManaged);
        let old = root.ui.settings.storage_policy_sync_gen;
        assert!(matches!(storage_note(&root), Some(StorageNote::Pending(_))));
        on_display_saved(&mut root, false);
        assert!(matches!(storage_note(&root), Some(StorageNote::Error(_))));
        retry_storage_policy(&mut root);
        on_display_saved(&mut root, true);
        assert!(root.app.prefs.display.library_storage_policy_pending_sync);
        assert!(matches!(storage_note(&root), Some(StorageNote::Pending(s)) if s.contains("已存到本机")));

        select_storage_policy(&mut root, StoragePolicy::AlwaysExternal);
        let current = root.ui.settings.storage_policy_sync_gen;
        apply_storage_policy_result(&mut root, old, daemon, Ok(StoragePolicy::AlwaysManaged));
        assert_eq!(root.app.prefs.display.library_storage_policy, StoragePolicy::AlwaysExternal);
        assert!(root.app.prefs.display.library_storage_policy_pending_sync);
        apply_storage_policy_result(&mut root, current, daemon, Err("503".into()));
        assert!(matches!(storage_note(&root), Some(StorageNote::Error(s)) if !s.contains("已存")));
        on_display_saved(&mut root, false);
        assert!(matches!(storage_note(&root), Some(StorageNote::Error(s)) if s.contains("503") && s.contains("本机保存失败")));

        apply_storage_policy_result(&mut root, current, daemon, Ok(StoragePolicy::AlwaysExternal));
        assert!(!root.app.prefs.display.library_storage_policy_pending_sync);
        assert!(matches!(storage_note(&root), Some(StorageNote::Pending(_))));
        on_display_saved(&mut root, false);
        assert!(matches!(storage_note(&root), Some(StorageNote::Error(s)) if s.contains("服务已同步")));
        retry_storage_policy(&mut root);
        on_display_saved(&mut root, true);
        assert!(matches!(storage_note(&root), Some(StorageNote::Saved(_))));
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
