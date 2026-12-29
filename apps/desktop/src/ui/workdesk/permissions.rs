//! Only deliberate choices can update device defaults. A project ceiling,
//! a task snapshot or an SSE event must never become the next launch default.
use super::{Menu, PROMPT, Root, Screen, WorkRecord, WorkStatus, online, target_project};
use crate::api::dto::{PermissionTier as Tier, ProjectKind, SetWorkPermission};
use crate::app::{ToastKind, UiHint};
use crate::ui::{adapter, icons, motion, picker, tokens};
use rune::{Align, El, HasPopup, Side, col, row, text};

const MENU: &str = "live-permission-menu";
const CHANGED: &str = "任务权限或状态已变化，请核对后重新选择。";
const UNSUPPORTED: &str = "请更新本机服务后再选择任务权限。";
const LEVELS: [Tier; 3] = [Tier::ReadOnly, Tier::Restricted, Tier::FullAccess];

pub(in crate::ui) fn label(tier: Tier) -> &'static str {
    match tier {
        Tier::ReadOnly => "只读",
        Tier::Restricted => "项目内修改",
        Tier::FullAccess => "完全权限",
    }
}

fn supported(root: &Root) -> bool {
    root.app.health.as_ref().is_some_and(|h| h.work_permissions)
}

fn limit(root: &Root, project: Option<&str>) -> Option<Tier> {
    let Some(id) = project else {
        return Some(Tier::FullAccess);
    };
    root.app
        .visible_projects()
        .iter()
        .find(|p| p.id == id && p.project_kind == ProjectKind::Work && !p.archived)
        .map(|p| p.permission_tier.min(p.capability_policy.permission_tier))
}

pub(super) fn requested(root: &Root) -> Option<Tier> {
    if !supported(root) || root.app.prefs.display_loading {
        return None;
    }
    let chosen = root
        .ui
        .workspace
        .permission_override
        .unwrap_or_else(|| root.app.prefs.display.work_permission());
    Some(chosen.min(limit(root, target_project(root))?))
}

pub(super) fn issue(root: &Root) -> Option<&'static str> {
    if root.app.prefs.display_loading {
        return Some("正在读取任务偏好…");
    }
    if !supported(root) {
        // Old daemons may still launch with their own defaults, but must
        // never silently ignore a permission the user has explicitly chosen.
        let p = root.app.prefs.display;
        return (p.work_permission_tier.is_some() || p.work_fixed_permission_tier.is_some())
            .then_some(UNSUPPORTED);
    }
    limit(root, target_project(root))
        .is_none()
        .then_some("无法确认项目权限，请刷新项目列表。")
}

pub(super) fn extra_width(width: f32) -> f32 {
    if width >= 524.0 { 98.0 } else { 32.0 }
}

pub(super) fn trigger(root: &Root, width: f32) -> El {
    let title = requested(root).map_or("任务权限", label);
    picker::trigger(
        "work-permission",
        (width >= 524.0).then_some(title),
        "verify",
        format!("任务权限 · {title}"),
        94.0,
        (root.ui.workspace.menu == Some(Menu::Permission)).then_some("work-permission-menu"),
        |root| root.ui.workspace.toggle(Menu::Permission),
    )
}

fn remember(root: &mut Root, tier: Tier, operation: u64) {
    // A delayed successful PATCH must not supersede a newer manual choice.
    if root.ui.workspace.permission_choice > operation
        || root.app.prefs.display_loading
        || root.app.prefs.display.work_fixed_permission_tier.is_some()
    {
        return;
    }
    root.ui.workspace.permission_choice = operation;
    if root.app.prefs.display.work_permission_tier != Some(tier) {
        root.app.prefs.display.work_permission_tier = Some(tier);
        adapter::display::save(root);
    }
}

fn choices(mut list: El, current: Tier, max: Tier, live: Option<u64>) -> El {
    for (index, tier) in LEVELS.into_iter().enumerate() {
        let disabled = tier > max;
        let key = if live.is_some() {
            "live-permission"
        } else {
            "work-permission"
        };
        let mut item = picker::entry(
            format!("{key}-{tier:?}"),
            label(tier),
            index,
            Some(tier == current),
            move |root, tx| {
                if disabled {
                    return;
                }
                if let Some(ticket) = live {
                    choose_live(root, ticket, tier);
                    return;
                }
                if root.ui.workspace.menu != Some(Menu::Permission)
                    || super::launch(root).planning
                    || !online(root)
                    || !supported(root)
                    || issue(root).is_some()
                    || limit(root, target_project(root)) < Some(tier)
                {
                    return;
                }
                if let Some(fixed) = root.app.prefs.display.work_fixed_permission_tier {
                    root.ui.workspace.permission_override = (fixed != tier).then_some(tier);
                } else {
                    let operation = root.app.next_operation();
                    remember(root, tier, operation);
                }
                root.ui.workspace.menu = None;
                tx.focus(PROMPT, false);
            },
        );
        if disabled {
            item = item
                .disabled(true)
                .focusable(false)
                .help("超出项目或任务允许的权限范围")
                .child(icons::icon("verify", 14.0, tokens::tokens().text_tertiary));
        }
        list = list.child(item);
    }
    if max != Tier::FullAccess {
        list = list.child(picker::heading(&format!("当前最多允许{}", label(max))));
    }
    list
}

pub(super) fn options(root: &Root, list: El) -> El {
    if !online(root) {
        return list.child(picker::heading("连接后可以选择任务权限。"));
    }
    if let Some(reason) = issue(root) {
        return list.child(picker::heading(reason));
    }
    let (Some(current), Some(max)) = (requested(root), limit(root, target_project(root))) else {
        return list.child(picker::heading(UNSUPPORTED));
    };
    let title = if root.app.prefs.display.work_fixed_permission_tier.is_some() {
        "仅本次任务"
    } else {
        "任务权限 · 记住上次选择"
    };
    choices(list.child(picker::heading(title)), current, max, None)
}

#[derive(Debug, Clone)]
enum Origin {
    Chat {
        chat: String,
        branch: String,
        generation: u64,
    },
    Work {
        generation: u64,
    },
}

#[derive(Debug, Clone)]
struct Snapshot {
    project: Option<String>,
    parent: Option<String>,
    node: Option<String>,
    current: Tier,
    max: Tier,
    revision: u64,
}

fn active(work: &WorkRecord) -> bool {
    matches!(
        work.status,
        WorkStatus::Running | WorkStatus::WaitingApproval
    )
}

impl Snapshot {
    fn read(work: &WorkRecord) -> Option<Self> {
        if work.compact || !active(work) {
            return None;
        }
        let current = work.permission_tier?;
        let max = work.max_permission_tier?;
        let revision = work.permission_revision?;
        (current <= max).then(|| Self {
            project: work.project_id.clone(),
            parent: work.parent_chat_id.clone(),
            node: work.parent_node_id.clone(),
            current,
            max,
            revision,
        })
    }

    fn owns(&self, work: &WorkRecord) -> bool {
        self.project == work.project_id
            && self.parent == work.parent_chat_id
            && self.node == work.parent_node_id
    }

    fn valid(&self, work: &WorkRecord) -> bool {
        self.owns(work)
            && active(work)
            && (work.permission_revision < Some(self.revision)
                || (work.permission_revision == Some(self.revision)
                    && work.permission_tier == Some(self.current)
                    && work.max_permission_tier == Some(self.max)))
    }

    fn ceiling(&self, root: &Root) -> Option<Tier> {
        Some(self.max.min(limit(root, self.project.as_deref())?))
    }
}

/// The menu carries only authorization metadata, never result or prompt JSON.
#[derive(Debug, Clone)]
pub(in crate::ui) struct LiveMenu {
    id: String,
    origin: Origin,
    ticket: u64,
    stream: u64,
    resync: u64,
    daemon: u64,
    snapshot: Option<Snapshot>,
}

impl LiveMenu {
    fn current(&self, root: &Root) -> bool {
        let app = &root.app;
        online(root)
            && supported(root)
            && self.daemon == app.conn.daemon_generation
            && self.stream == app.conn.stream_generation
            && self.resync == app.conn.resync_generation
            && match &self.origin {
                Origin::Chat {
                    chat,
                    branch,
                    generation,
                } => {
                    app.nav.screen == Screen::Chat
                        && !app.nav.temporary
                        && app.chat.generation == *generation
                        && app.chat.chat_id.as_ref() == Some(chat)
                        && app.chat.branch_id.as_ref() == Some(branch)
                        && !app.chat.stale
                        && app.chat.error.is_none()
                }
                Origin::Work { generation } => {
                    super::work_conversation_visible(root)
                        && app.works.selection_generation() == *generation
                        && app.works.selected.as_ref() == Some(&self.id)
                }
            }
    }

    fn valid(&self, root: &Root, snap: &Snapshot) -> bool {
        if !self.current(root) || root.app.work_busy(&self.id) {
            return false;
        }
        match &self.origin {
            Origin::Chat { chat, .. } => {
                snap.parent.as_ref() == Some(chat)
                    && cached(root, &self.id).is_none_or(|w| snap.valid(w))
            }
            Origin::Work { .. } => {
                !root.app.works.detail_failed
                    && root
                        .app
                        .selected_work()
                        .is_some_and(|w| w.id == self.id && snap.valid(w))
            }
        }
    }
}

fn cached<'a>(root: &'a Root, id: &str) -> Option<&'a WorkRecord> {
    root.app
        .works
        .detail
        .iter()
        .chain(root.app.visible_works())
        .find(|w| w.id == id)
}

fn anchor(id: &str, chat: bool) -> String {
    if chat {
        format!("chat-work-permission-{id}")
    } else {
        format!("task-permission-{id}")
    }
}

pub(in crate::ui) fn chat_control(root: &Root, id: &str) -> Option<El> {
    if !supported(root) || root.app.nav.temporary || root.app.nav.screen != Screen::Chat {
        return None;
    }
    let chat = root.app.chat.chat_id.as_deref()?;
    let branch = root.app.chat.branch_id.as_deref()?;
    if chat.is_empty() || branch.is_empty() {
        return None;
    }
    let row = cached(root, id);
    if row.is_some_and(|w| !active(w) || w.parent_chat_id.as_deref() != Some(chat)) {
        return None;
    }
    Some(control(
        root,
        id,
        row.and_then(|w| w.permission_tier),
        true,
        true,
    ))
}

pub(in crate::ui) fn task_control(root: &Root, work: &WorkRecord, width: f32) -> Option<El> {
    if !supported(root)
        || !active(work)
        || work.permission_revision.is_none()
        || work.max_permission_tier.is_none()
        || work.permission_tier.is_none()
    {
        return None;
    }
    Some(control(
        root,
        &work.id,
        work.permission_tier,
        false,
        width < 416.0,
    ))
}

fn control(root: &Root, id: &str, tier: Option<Tier>, chat: bool, compact: bool) -> El {
    let t = tokens::tokens();
    let open = root
        .ui
        .workspace
        .permission_menu
        .as_ref()
        .is_some_and(|m| m.id == id && m.current(root));
    let busy = root.app.work_busy(id);
    let enabled = !busy && online(root);
    let title = tier.map_or("任务权限", label);
    let help = if busy {
        "正在更新任务…".to_owned()
    } else {
        format!("调整任务权限 · {title}")
    };
    let mut button = row()
        .key(anchor(id, chat))
        .role("button")
        .label(&help)
        .help(help)
        .has_popup(HasPopup::Menu)
        .expanded(open)
        .focusable(enabled)
        .disabled(!enabled)
        .items_center()
        .h(26.0)
        .px(5.0)
        .gap(4.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(icons::icon(
            "verify",
            15.0,
            if busy || open {
                t.accent_text
            } else {
                t.text_secondary
            },
        ));
    if open {
        button = button.controls(MENU).fill(t.sidebar_bg);
    }
    if !compact {
        button = button
            .child(text(title).font(tokens::caption()).color(t.text_secondary))
            .child(icons::icon("chevron-down", 11.0, t.text_tertiary));
    }
    let id = id.to_owned();
    let generation = if chat {
        root.app.chat.generation
    } else {
        root.app.works.selection_generation()
    };
    button.on_press(move |root: &mut Root| open_menu(root, &id, chat, generation))
}

fn open_menu(root: &mut Root, id: &str, chat: bool, generation: u64) {
    if !online(root) || !supported(root) || root.app.work_busy(id) {
        return;
    }
    let origin = if chat {
        let (Some(chat), Some(branch)) = (&root.app.chat.chat_id, &root.app.chat.branch_id) else {
            return;
        };
        Origin::Chat {
            chat: chat.clone(),
            branch: branch.clone(),
            generation,
        }
    } else {
        Origin::Work { generation }
    };
    let ticket = root.app.next_operation();
    let mut menu = LiveMenu {
        id: id.into(),
        origin,
        ticket,
        stream: root.app.conn.stream_generation,
        resync: root.app.conn.resync_generation,
        daemon: root.app.conn.daemon_generation,
        snapshot: None,
    };
    if !menu.current(root) {
        return;
    }
    root.ui.workspace.dismiss();
    if !chat {
        menu.snapshot = root
            .app
            .selected_work()
            .filter(|w| w.id == id)
            .and_then(Snapshot::read);
        if menu
            .snapshot
            .as_ref()
            .is_some_and(|snap| menu.valid(root, snap))
        {
            root.ui.workspace.permission_menu = Some(menu);
        } else {
            root.app.works.refresh.changed();
            root.app.toast(ToastKind::Warning, CHANGED);
        }
        return;
    }
    // A Chat receipt can address an off-page work. Verify one detail on
    // demand without changing selection or granting a compact row authority.
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let id = id.to_owned();
    root.ui.workspace.permission_menu = Some(menu);
    adapter::root_job(
        root,
        client,
        move |c| crate::features::works::get(c, &id),
        move |root, result| {
            let Some(mut menu) = root
                .ui
                .workspace
                .permission_menu
                .take_if(|m| m.ticket == ticket)
            else {
                return UiHint::None;
            };
            if !menu.current(root) {
                return UiHint::None;
            }
            match result {
                Ok(reply) => {
                    if reply.work.id == menu.id
                        && let Some(snap) = Snapshot::read(&reply.work)
                        && menu.valid(root, &snap)
                    {
                        menu.snapshot = Some(snap);
                        root.ui.workspace.permission_menu = Some(menu);
                        return UiHint::Animated;
                    }
                    root.app.works.refresh.changed();
                    let message = if active(&reply.work) {
                        CHANGED
                    } else {
                        "只能调整运行中或等待审批的任务。"
                    };
                    root.app.toast(ToastKind::Warning, message);
                }
                Err(err) => root.app.toast(
                    ToastKind::Error,
                    format!("无法读取任务权限，{}", err.user_message()),
                ),
            }
            UiHint::Instant
        },
    );
}

pub(in crate::ui) fn popup(root: &Root) -> Option<El> {
    let menu = root
        .ui
        .workspace
        .permission_menu
        .as_ref()
        .filter(|m| m.current(root))?;
    let is_chat = matches!(menu.origin, Origin::Chat { .. });
    if !is_chat
        && !root
            .app
            .selected_work()
            .is_some_and(|w| super::conversation::injection_visible(root, w))
    {
        return None;
    }
    let anchor = anchor(&menu.id, is_chat);
    let align = if is_chat { Align::End } else { Align::Start };
    let t = tokens::tokens();
    let mut frame = col()
        .key(MENU)
        .role("menu")
        .label("调整任务权限")
        .anchored_fit(&anchor, Side::Top, align, 8.0)
        .anchored_in("root")
        .w(250.0)
        .min_h(0.0)
        .max_h(246.0)
        .padding(6.0)
        .fill(t.card)
        .radius(14.0)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .focus_return(&anchor)
        .modal(true, |root: &mut Root| {
            root.ui.workspace.permission_menu = None
        });
    if !tokens::display_preferences().reduced_transparency() {
        frame = frame.shadow(5.0, 20.0, t.text.alpha(0.10));
    }
    let list = col()
        .w_full()
        .min_h(0.0)
        .shrink()
        .gap(2.0)
        .focus_group()
        .no_focus_follows()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    let list = match &menu.snapshot {
        None => list.child(picker::heading("正在读取任务权限…").role("status")),
        Some(snapshot) if !menu.valid(root, snapshot) => list.child(picker::heading(CHANGED)),
        Some(snapshot) => match snapshot.ceiling(root) {
            None => list.child(picker::heading("无法确认所属项目的权限，请刷新项目列表。")),
            Some(max) => choices(
                list.child(picker::heading("调整此任务的权限")),
                snapshot.current,
                max,
                Some(menu.ticket),
            ),
        },
    };
    Some(motion::popover(frame.child(list)))
}

fn choose_live(root: &mut Root, ticket: u64, tier: Tier) {
    let Some(menu) = root
        .ui
        .workspace
        .permission_menu
        .take_if(|m| m.ticket == ticket)
    else {
        return;
    };
    let Some(snapshot) = menu.snapshot.as_ref() else {
        return;
    };
    if tier == snapshot.current {
        return;
    }
    if !menu.valid(root, snapshot) || snapshot.ceiling(root) < Some(tier) {
        root.app.works.refresh.changed();
        root.app.toast(ToastKind::Warning, CHANGED);
        return;
    }
    let (parent_chat_id, branch_id) = match &menu.origin {
        Origin::Chat { chat, branch, .. } => (Some(chat.clone()), Some(branch.clone())),
        Origin::Work { .. } => (None, None),
    };
    let request = SetWorkPermission {
        permission_tier: tier,
        expected_permission_revision: snapshot.revision,
        parent_chat_id,
        branch_id,
    };
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let Some(pending) = root.app.begin_work_control(&menu.id) else {
        return;
    };
    let id = menu.id.clone();
    let should_remember = root.app.prefs.display.work_fixed_permission_tier.is_none();
    adapter::spawn_job(
        root,
        client,
        move |client| crate::features::works::set_permission(client, &id, &request),
        move |root, result| {
            if !root.app.finish_work_control(&menu.id, pending) {
                return UiHint::None;
            }
            root.app.works.refresh.changed();
            root.app.refresh_approvals();
            let here = menu.current(root);
            match result {
                Ok(reply) if menu.snapshot.as_ref().is_some_and(|s| s.owns(&reply.work)) => {
                    if should_remember {
                        remember(root, tier, pending.operation);
                    }
                    if here {
                        root.app.upsert_work(reply.work);
                        root.app
                            .toast(ToastKind::Success, format!("任务权限已改为{}", label(tier)));
                    }
                }
                Ok(_) => root.app.toast(ToastKind::Warning, CHANGED),
                Err(err) if err.is_conflict() => root.app.toast(ToastKind::Warning, CHANGED),
                Err(err) => root.app.toast(
                    ToastKind::Error,
                    format!("无法确认任务权限，{}", err.user_message()),
                ),
            }
            UiHint::Instant
        },
    );
}
