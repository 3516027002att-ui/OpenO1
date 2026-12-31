//! New Work and the task list share the same daemon scope as the inspector.
//! Opening the page is read-only. Only submit() can dispatch a new Work.

pub(super) mod drafts;
pub(super) mod conversation;
pub(super) mod swarm;
#[cfg(all(test, debug_assertions))]
mod layout_tests;
mod model;
pub(super) mod permissions;
mod route;
pub(crate) mod start;

use rune::{
    Align, Color, El, HasPopup, Side, TextStyle, auto_grow, col, el, row, text, text_input,
};

use crate::api::dto::{
    BoostRoute, BudgetMode, OrchestrationProfileKind as Tier, ReasoningEffort, StartWorkRequest,
    PermissionTier, WorkModelSelection, WorkRecord, WorkStatus, WorkspaceMode,
};
use crate::app::{Command, ConnPhase, Screen};
use crate::ui::{Root, adapter, icons, models_view, motion, shell, tokens, widgets};
use crate::ui::slash::{self, Field};

const PROJECT: &str = "work-project";
const TITLE: &str = "new-work-title";
const TIER: &str = "work-tier";
pub(super) const PROMPT: &str = "new-work-prompt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Menu {
    Project,
    Tier,
    Permission,
    BoostRoute,
    Model,
    Effort,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Scope {
    daemon: u64,
    stream: u64,
    resync: u64,
    selection: u64,
}

impl Scope {
    fn current(root: &Root) -> Self {
        let app = &root.app;
        Self {
            daemon: app.conn.daemon_generation,
            stream: app.conn.stream_generation,
            resync: app.conn.resync_generation,
            selection: app.works.selection_generation(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkUi {
    pub(in crate::ui) conversation: bool,
    history: conversation::History,
    swarm: swarm::SwarmUi,
    drafts: drafts::Drafts,
    menu: Option<Menu>,
    naming: bool,
    permission_menu: Option<permissions::LiveMenu>,
    permission_choice: u64,
    // Temporary overrides exist only when Settings specifies a fixed default.
    tier_override: Option<Tier>,
    permission_override: Option<PermissionTier>,
    boost_route: Option<BoostRoute>,
    model_override: Option<WorkModelSelection>,
    effort: Option<ReasoningEffort>,
    show_all: bool,
    pub(crate) starting: Option<u64>,
    uncertain_starts: Vec<start::Attempt>,
    pub(crate) controlling: Option<u64>,
    pub(crate) worker_selection: Option<u64>,
    pub(crate) list_for: Option<u64>,
    pub(crate) files_for: Option<u64>,
    pub(in crate::ui) drop_for: Option<u64>,
    pub(crate) cancel_for: Option<u64>,
    pub(crate) progress_for: Option<u64>,
    pub(crate) meta_for: Option<u64>,
}

impl WorkUi {
    pub(crate) fn reset_choices(&mut self) {
        self.menu = None;
        self.naming = false;
        self.tier_override = None;
        self.permission_override = None;
        self.boost_route = None;
        self.model_override = None;
        self.effort = None;
    }

    pub(super) fn reset_list(&mut self) {
        self.conversation = false;
        self.permission_menu = None;
        self.list_for = None;
        self.show_all = false;
    }

    pub(in crate::ui) fn close_menu(&mut self) {
        self.menu = None;
    }

    pub(crate) fn dismiss(&mut self) -> bool {
        self.menu.take().is_some()
            | self.permission_menu.take().is_some()
            | self.cancel_for.take().is_some()
            | self.files_for.take().is_some()
    }

    pub(in crate::ui) fn permission_menu_open(&self) -> bool {
        self.permission_menu.is_some()
    }

    fn toggle(&mut self, menu: Menu) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
    }
}

/// Approval waits live in the broker while the persisted Work stays running.
/// Apply this only to presentation, never to cancellation or resume policy.
pub(super) fn display_status(root: &Root, work: &WorkRecord) -> WorkStatus {
    if pending_approval(root, work).is_some() {
        WorkStatus::WaitingApproval
    } else {
        work.status
    }
}

pub(super) fn status_label(status: WorkStatus, work: &WorkRecord) -> &'static str {
    match status {
        WorkStatus::Queued => "排队中",
        WorkStatus::Running => "运行中",
        WorkStatus::Paused => "已暂停",
        WorkStatus::WaitingApproval => "等待审批",
        WorkStatus::Completed => "已完成",
        WorkStatus::Failed => "失败",
        WorkStatus::Cancelled => "已取消",
        WorkStatus::InterruptedResumable if work.execution_tier == Tier::Pro => "已中断",
        WorkStatus::InterruptedResumable => "可恢复",
    }
}

pub(super) fn status_color(status: WorkStatus) -> Color {
    let t = tokens::tokens();
    match status {
        WorkStatus::Running => t.accent_text,
        WorkStatus::Completed => t.success,
        WorkStatus::WaitingApproval | WorkStatus::InterruptedResumable => t.warn,
        WorkStatus::Failed => t.error,
        _ => t.text_tertiary,
    }
}

pub(super) fn phase_label(phase: &str) -> &str {
    match phase {
        "intake" => "接收",
        "queued" => "排队中",
        "resuming" => "恢复",
        "goal_blocked" => "等待补充信息",
        "goal_stalled" => "进展暂停",
        "planning" | "plan" | "decomposition" => "规划",
        "delegation" => "分派任务",
        "running" | "executing" | "execute" | "execution" | "fast_path" => "执行",
        "verifying" | "verify" | "review" | "verification" => "核验",
        "reorganization" => "复核进展",
        "synthesis" => "汇总",
        "post_synthesis_check" => "核对结果",
        "waiting_approval" => "等待审批",
        "completed" | "done" => "已完成",
        "failed" | "error" => "失败",
        "cancelled" | "canceled" => "已取消",
        "paused" => "已暂停",
        "interrupted" | "aborted" => "已中断",
        "finalizing" | "finalize" => "收尾",
        "workspace_review_required" => "工作区待核对",
        "rollback_review_required" => "回滚后待核对",
        other if other.is_ascii() && !other.contains(' ') => "",
        other => other,
    }
}

fn mode(root: &Root) -> Tier {
    let prefs = root.app.prefs.display;
    let selected = root.ui.workspace.tier_override.or(prefs.work_fixed_execution_tier)
        .unwrap_or(prefs.work_execution_tier);
    crate::app::state::DisplayPreferences::new_work_tier(selected)
}

/// Derive this launch from the current text. Never write a command's
/// temporary mode back to a parked draft or to the user's device settings.
#[derive(Clone, Copy)]
struct Launch {
    planning: bool,
    tier: Tier,
    route: Option<BoostRoute>,
}

fn launch(root: &Root) -> Launch {
    let planning = matches!(
        slash::parse(&root.ui.new_work_prompt.text),
        Some((openo1_protocol::WorkIntent::Plan, _))
    );
    let tier = if planning { Tier::Standard } else { mode(root) };
    Launch {
        planning,
        tier,
        route: root.ui.workspace.boost_route.filter(|_| tier == Tier::Boost),
    }
}

impl Launch {
    fn permission(self, root: &Root) -> Option<PermissionTier> {
        if self.planning {
            Some(PermissionTier::ReadOnly)
        } else {
            permissions::requested(root)
        }
    }
}

pub(super) fn defaults_changed(root: &mut Root, old: crate::app::state::DisplayPreferences) {
    let prefs = root.app.prefs.display;
    if prefs.work_fixed_execution_tier != old.work_fixed_execution_tier {
        root.ui.workspace.tier_override = None;
        root.ui.workspace.drafts.reset_modes();
        if mode(root) != Tier::Boost {
            root.ui.workspace.boost_route = None;
        }
        model::reconcile(root);
    }
    if prefs.work_fixed_permission_tier != old.work_fixed_permission_tier {
        root.ui.workspace.permission_override = None;
        root.ui.workspace.drafts.reset_permissions();
        root.ui.workspace.permission_choice = root.app.next_operation();
    }
}

pub(super) fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Standard => "Standard",
        Tier::Boost => "Boost",
        Tier::Workflow => "Dynamic Workflow",
        Tier::Swarm => "Swarm",
        Tier::Pro => "Pro",
    }
}

fn tier_issue(root: &Root) -> Option<&'static str> {
    let health = root.app.health.as_ref();
    match launch(root).tier {
        Tier::Swarm if health.is_none_or(|h| !h.work_swarm) => {
            Some("请更新本机服务后再使用 Swarm 团队协作。")
        }
        Tier::Workflow if health.is_none_or(|h| !h.work_dynamic_workflow) => {
            Some("请更新本机服务后再使用 Dynamic Workflow 模式。")
        }
        _ => None,
    }
}

pub(super) fn online(root: &Root) -> bool {
    !root.app.is_preview()
        && root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && !root.app.conn.epoch_changed()
        && root.app.client().is_some()
}

/// The shell owns transport diagnostics and retry. Local copy describes
/// what the user can do while the last known data is on screen.
pub(super) fn connection(root: &Root) -> El {
    let message =
        if root.app.conn.phase == ConnPhase::Connecting || root.app.conn.resync_pending.is_some() {
            "正在同步，完成后可以继续操作。"
        } else {
            "当前仅可查看上次同步的内容，连接恢复后可继续操作。"
        };
    widgets::caption(message)
        .key("work-offline")
        .role("status")
        .wrap()
}

pub(super) fn reload(root: &mut Root) {
    if online(root) && !root.app.works.loading {
        let cmd = root.app.load_works_command();
        adapter::dispatch(root, cmd);
    }
}

pub(super) fn scope(root: &Root) -> El {
    let project_only = root.app.nav.work_scope_project_only;
    let full = if root.app.nav.work_project_id.is_some() {
        "整个项目"
    } else {
        "全部任务"
    };
    if root.app.chat.chat_id.is_none() || root.app.nav.temporary {
        return widgets::caption(full).key("work-scope-summary");
    }
    row()
        .key("work-scope")
        .items_center()
        .gap(2.0)
        .child(
            widgets::chip("当前会话", !project_only, |root| {
                shell::select_work_scope(root, root.app.nav.work_project_id.clone(), false)
            })
            .key("work-scope-chat")
            .px(9.0)
            .radius(8.0),
        )
        .child(
            widgets::chip(full, project_only, |root| {
                shell::select_work_scope(root, root.app.nav.work_project_id.clone(), true)
            })
            .key("work-scope-all")
            .px(9.0)
            .radius(8.0),
        )
}

fn prompt(root: &Root) -> std::borrow::Cow<'_, str> {
    openo1_protocol::annotated_text(root.ui.new_work_prompt.text.trim(), &root.ui.launch_quotes)
}

/// Never let a fallback title include the serialized quotes from the prompt.
fn task_title(root: &Root) -> std::borrow::Cow<'_, str> {
    let title = root.ui.new_work_title.text.trim();
    if !title.is_empty() || root.ui.launch_quotes.is_empty() {
        return std::borrow::Cow::Borrowed(title);
    }
    let source = std::iter::once(root.ui.new_work_prompt.text.trim())
        .chain(root.ui.launch_quotes.iter().map(|a| a.note.trim()))
        .find(|line| !line.is_empty())
        .unwrap_or("修改选区");
    std::borrow::Cow::Owned(source.lines().next().unwrap_or_default().chars().take(48).collect::<String>().trim_end().to_owned())
}

fn has_instruction(root: &Root) -> bool {
    Field::Launch.issue(root).is_none()
        && (!root.ui.new_work_prompt.text.trim().is_empty()
            || root.ui.launch_quotes.iter().any(|a| !a.note.trim().is_empty()))
}

pub(crate) fn same_draft(root: &Root, req: &StartWorkRequest) -> bool {
    let current = launch(root);
    drafts::bound(root)
        && !root.ui.new_work_prompt.is_composing()
        && crate::ui::editor::ready(root, crate::ui::editor::work_files(root))
        && crate::ui::editor::work_spec(root) == req.dispatch_spec
        && !root.ui.new_work_title.is_composing()
        && !root.ui.launch_notes.values().any(rune::TextEdit::is_composing)
        && prompt(root) == req.prompt
        && task_title(root) == req.title
        && Some(current.tier) == req.execution_tier
        && current.permission(root) == req.permission_tier
        && current.route == req.boost_route
        && (!current.planning || req.workflow_json.is_none())
        && root.ui.workspace.model_override == req.model_override
        && root.ui.workspace.effort == req.reasoning_effort
}

pub(crate) fn accepts_request(root: &Root, req: &StartWorkRequest) -> bool {
    has_instruction(root)
        && same_draft(root, req)
        && tier_issue(root).is_none()
        && permissions::issue(root).is_none()
        && parent_node(root).is_ok_and(|node| node == req.parent_node_id.as_deref())
        && (req.boost_route.is_none() || (route::available(root) && req.workflow_json.is_none()))
}

/// Chat can receive a report, but its project never grants Work a directory.
pub(crate) fn target_project(root: &Root) -> Option<&str> {
    root.app.nav.work_project().as_deref()
}

/// A window scrolled into history has a different tail from the active
/// branch. Only associate new work with the verified branch leaf.
fn parent_node(root: &Root) -> Result<Option<&str>, &'static str> {
    let Some(chat_id) = root.app.work_chat_filter() else {
        return Ok(None);
    };
    let chat = &root.app.chat;
    const PENDING: &str = "正在确认当前分支，完成后即可启动关联任务";
    const MISSING: &str = "暂时无法确认当前分支。请刷新会话，或选择独立任务。";
    if chat.stale || chat.loading || root.app.tree_write_pending(chat_id) {
        return Err(PENDING);
    }
    if chat.error.is_some() {
        return Err(MISSING);
    }
    let branch = chat
        .branch_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or(PENDING)?;
    if !chat.has_more_after
        && let Some(leaf) = chat.nodes.last()
    {
        return (leaf.chat_id == chat_id
            && !leaf.id.is_empty()
            && leaf.visibility == crate::api::dto::NodeVisibility::Visible)
            .then_some(Some(leaf.id.as_str()))
            .ok_or(MISSING);
    }
    let tree = chat
        .tree
        .as_ref()
        .filter(|tree| {
            tree.chat_id == chat_id
                && tree.active_branch_id == branch
                && chat.tree_generation == chat.context_generation
        })
        .ok_or(MISSING)?;
    match tree.active_leaf_node_id.as_deref() {
        Some(id) if !id.is_empty() => Ok(Some(id)),
        None if chat.total_in_lineage == 0 => Ok(None),
        _ => Err(MISSING),
    }
}

fn can_submit(root: &Root) -> bool {
    online(root)
        && !root.ui.editor.receiving(&root.app)
        && drafts::bound(root)
        && crate::ui::editor::ready(root, crate::ui::editor::work_files(root))
        && parent_node(root).is_ok()
        && !shell::restoring_chat(root)
        && root.ui.workspace.starting.is_none()
        && start::allowed(root)
        && !root.ui.new_work_prompt.is_composing()
        && !root.ui.new_work_title.is_composing()
        && !root.ui.launch_notes.values().any(rune::TextEdit::is_composing)
        && has_instruction(root)
        && root.app.models.submission_blocker().is_none()
        && tier_issue(root).is_none()
        && permissions::issue(root).is_none()
        && model::issue(root).is_none()
}

pub(super) fn submit(root: &mut Root) {
    if root.app.nav.screen != Screen::Work || !can_submit(root) {
        return;
    }
    root.ui.workspace.menu = None;
    let req = request(root);
    adapter::dispatch(root, Command::StartWork { req });
}

fn request(root: &Root) -> StartWorkRequest {
    let current = launch(root);
    StartWorkRequest {
        project_id: target_project(root).map(str::to_owned),
        parent_chat_id: root.app.work_chat_filter().map(str::to_owned),
        parent_node_id: parent_node(root)
            .expect("checked by can_submit")
            .map(str::to_owned),
        title: task_title(root).into_owned(),
        prompt: prompt(root).into_owned(),
        dispatch_spec: crate::ui::editor::work_spec(root),
        execution_tier: Some(current.tier),
        permission_tier: current.permission(root),
        boost_route: current.route,
        model_override: root.ui.workspace.model_override.clone(),
        reasoning_effort: root.ui.workspace.effort,
        // Keep desktop submissions unlimited across routes and older daemons.
        budget_mode: BudgetMode::Unlimited,
        ..Default::default()
    }
}

fn project_button(root: &Root, label: &str, max: f32) -> El {
    let t = tokens::tokens();
    let open = root.ui.workspace.menu == Some(Menu::Project);
    let mut button = row()
        .key(PROJECT)
        .role("button")
        .label(format!("任务归属，{label}"))
        .has_popup(HasPopup::Menu)
        .expanded(open)
        .focusable(true)
        .items_center()
        .gap(6.0)
        .h(34.0)
        .px(9.0)
        .min_w(0.0)
        .max_w(max)
        .radius(8.0)
        .fill(if open {
            t.sidebar_bg
        } else {
            Color::TRANSPARENT
        })
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator());
    let glyph = if root.app.work_chat_filter().is_some() {
        "chat"
    } else {
        "folder"
    };
    button = button.child(icons::icon(glyph, 16.0, t.text_secondary));
    if open {
        button = button.controls("work-project-menu");
    }
    button
        .child(
            text(label)
                .font(tokens::body())
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .help_when_truncated(label)
                .truncate(),
        )
        .child(icons::icon("chevron-down", 12.0, t.text_tertiary))
        .on_press(|root: &mut Root| root.ui.workspace.toggle(Menu::Project))
}

fn option(title: &str, subtitle: &str, active: bool, choose: impl Fn(&mut Root) + 'static) -> El {
    let t = tokens::tokens();
    let mut copy = col()
        .min_w(0.0)
        .grow(1.0)
        .gap(3.0)
        .child(text(title).font(tokens::body()).color(t.text).truncate());
    if !subtitle.is_empty() {
        copy = copy.child(widgets::caption(subtitle).truncate());
    }
    row()
        .role("menuitemradio")
        .label(title)
        .checked(active)
        .focusable(true)
        .w_full()
        .items_center()
        .padding(10.0)
        .gap(8.0)
        .radius(10.0)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(copy)
        .child(if active {
            icons::icon("check", 16.0, t.text)
        } else {
            el().w(16.0)
        })
        .on_press(move |root: &mut Root| {
            root.ui.workspace.menu = None;
            choose(root);
        })
}

fn project_options(root: &Root, mut menu: El) -> El {
    let app = &root.app;
    if !app.nav.temporary
        && let Some(chat_id) = app.chat.chat_id.clone()
    {
        menu = menu.child(
            option(
                "关联当前会话",
                &app.chat_title(),
                !app.nav.work_scope_project_only,
                move |root| {
                    if root.app.chat.chat_id.as_ref() == Some(&chat_id) {
                        shell::select_work_scope(root, root.app.nav.work_project_id.clone(), false);
                    }
                },
            )
            .key("work-project-current-chat"),
        );
    }
    let independent = app.work_chat_filter().is_none();
    menu = menu.child(
        option(
            "独立任务",
            "不关联项目或会话",
            independent && app.nav.work_project_id.is_none(),
            |root| shell::select_work_scope(root, None, true),
        )
        .key("work-project-independent"),
    );
    for project in app
        .visible_projects()
        .iter()
        .filter(|p| !p.archived && p.project_kind == crate::api::dto::ProjectKind::Work)
    {
        let id = project.id.clone();
        let description = match project.workspace_mode {
            WorkspaceMode::BoundLocalDir => project.workspace_path.as_deref().unwrap_or("本地目录"),
            WorkspaceMode::ManagedSandbox => "托管沙箱",
            WorkspaceMode::None => "无工作目录",
        };
        let active = independent && app.nav.work_project_id.as_ref() == Some(&id);
        menu = menu.child(
            option(&project.name, description, active, move |root| {
                if !root.app.visible_projects().iter().any(|p| {
                    p.id == id
                        && !p.archived
                        && p.project_kind == crate::api::dto::ProjectKind::Work
                }) {
                    return;
                }
                shell::select_work_scope(root, Some(id.clone()), true);
            })
            .key(format!("work-project-{}", project.id)),
        );
    }
    menu
}

fn popup(root: &Root, menu: Menu) -> El {
    let t = tokens::tokens();
    let (key, title, anchor, side, align, width) = match menu {
        Menu::Project => (
            "work-project-menu",
            "任务归属",
            PROJECT,
            Side::Bottom,
            Align::End,
            294.0,
        ),
        Menu::Tier => (
            "work-tier-menu",
            "执行档位",
            TIER,
            Side::Top,
            Align::Start,
            248.0,
        ),
        Menu::Permission => (
            "work-permission-menu",
            "任务权限",
            "work-permission",
            Side::Top,
            Align::Start,
            252.0,
        ),
        Menu::BoostRoute => (
            "work-route-menu",
            "Boost 处理方式",
            TIER,
            Side::Top,
            Align::Start,
            218.0,
        ),
        Menu::Model => (
            "work-model-menu",
            "本次任务模型",
            model::MODEL,
            Side::Top,
            Align::Start,
            274.0,
        ),
        Menu::Effort => (
            "work-effort-menu",
            "思考强度",
            model::EFFORT,
            Side::Top,
            Align::End,
            232.0,
        ),
    };
    let mut popup = col()
        .key(key)
        .role("menu")
        .label(title)
        .anchored_fit(anchor, side, align, 8.0)
        .anchored_in("work-home")
        .w(width)
        .min_h(0.0)
        .max_h(if matches!(menu, Menu::Model | Menu::Effort | Menu::Tier) {
            308.0
        } else {
            236.0
        })
        .padding(6.0)
        .fill(t.card)
        .radius(14.0)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .focus_return(anchor)
        .modal(true, |root: &mut Root| root.ui.workspace.menu = None);
    if !tokens::display_preferences().reduced_transparency() {
        popup = popup.shadow(5.0, 20.0, t.text.alpha(0.10));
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
    let list = match menu {
        Menu::Project => project_options(root, list),
        Menu::Tier => tier_options(root, list),
        Menu::Permission => permissions::options(root, list),
        Menu::BoostRoute => route::options(root, list),
        Menu::Model => model::models(root, list),
        Menu::Effort => model::efforts(root, list),
    };
    motion::popover(popup.child(list))
}

fn tier_details(tier: Tier) -> (&'static str, &'static str, &'static str) {
    match tier {
        Tier::Standard => ("work-tier-standard", "tier-one", "普通任务"),
        Tier::Boost => ("work-tier-boost", "tier-two", "兼顾预算和质量"),
        Tier::Workflow => ("work-tier-workflow", "branch", "脚本编排多代理并发"),
        Tier::Swarm => ("work-tier-swarm", "swarm", "团队分工，交叉核验"),
        Tier::Pro => ("work-tier-pro", "tier-three", "已锁定"),
    }
}

fn tier_button(root: &Root) -> El {
    let t = tokens::tokens();
    let selected = mode(root);
    let controls = match root.ui.workspace.menu {
        Some(Menu::Tier) => Some("work-tier-menu"),
        Some(Menu::BoostRoute) => Some("work-route-menu"),
        _ => None,
    };
    let name = tier_name(selected);
    let (_, glyph, hint) = tier_details(selected);
    let route = root.ui.workspace.boost_route.filter(|_| selected == Tier::Boost);
    let title = route.map_or_else(
        || name.to_owned(),
        |r| format!("{name} · {}", route::brief(r)),
    );
    let mut button = row()
        .key(TIER)
        .role("button")
        .label(format!("执行档位，{title}"))
        .help(format!("{title} · {hint}"))
        .has_popup(HasPopup::Menu)
        .expanded(controls.is_some())
        .focusable(true)
        .h(28.0)
        .min_w(0.0)
        .shrink()
        .items_center()
        .px(6.0)
        .gap(4.0)
        .radius(tokens::RADIUS_PILL)
        .hover(t.text.alpha(0.06))
        .press(t.press_overlay)
        .motion(motion::indicator())
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(
            glyph,
            16.0,
            if route.is_some() {
                t.accent_text
            } else {
                t.text_secondary
            },
        ))
        .child(
            text(&title)
                .font(TextStyle::new(13.0, 450.0).lh(18.0))
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(&title),
        )
        .child(icons::icon("chevron-down", 11.0, t.text_tertiary))
        .on_press(|root: &mut Root| root.ui.workspace.toggle(Menu::Tier));
    if let Some(id) = controls {
        button = button.controls(id).fill(t.sidebar_bg);
    }
    button
}

fn tier_options(root: &Root, mut list: El) -> El {
    let t = tokens::tokens();
    for (index, tier) in [Tier::Standard, Tier::Boost, Tier::Workflow, Tier::Swarm, Tier::Pro]
        .into_iter()
        .enumerate()
    {
        let (key, glyph, hint) = tier_details(tier);
        let active = mode(root) == tier;
        let name = tier_name(tier);
        let submenu = active && tier == Tier::Boost && route::can_open(root);
        let title = if submenu {
            let chosen = root.ui.workspace.boost_route.map_or("自动", route::brief);
            format!("{name} · {chosen}")
        } else {
            name.to_owned()
        };
        let locked = tier == Tier::Pro;
        let ink = if locked { t.text_tertiary } else if active { t.accent_text } else { t.text };
        let mut item = row()
            .key(key)
            .role("menuitemradio")
            .label(format!("{title}，{hint}"))
            .checked(active)
            .focusable(!locked)
            .disabled(locked)
            .focus_selected(active)
            .focus_highlight(t.text.alpha(0.07))
            .w_full()
            .items_center()
            .px(10.0)
            .py(7.0)
            .gap(10.0)
            .radius(tokens::RADIUS_SM)
            .child(icons::icon(glyph, 18.0, ink))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(text(&title).font(tokens::body()).color(ink).truncate())
                    .child(widgets::caption(hint).truncate()),
            );
        // No action is registered for Pro, including accessibility invocation.
        if locked {
            let locked_row = item.child(icons::icon("lock", 15.0, t.text_tertiary));
            list = list.child(motion::popover_item(locked_row, index));
            continue;
        }
        item = item
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .on_press(move |root: &mut Root, tx: &mut rune::Tx| {
                if root.app.prefs.display_loading || root.ui.workspace.menu != Some(Menu::Tier)
                    || launch(root).planning
                {
                    return;
                }
                if submenu && route::can_open(root) {
                    root.ui.workspace.menu = Some(Menu::BoostRoute);
                    let focus = root
                        .ui
                        .workspace
                        .boost_route
                        .filter(|_| route::available(root));
                    tx.focus(route::entry_id(focus), false);
                    return;
                }
                if tier != Tier::Boost || mode(root) != Tier::Boost {
                    root.ui.workspace.boost_route = None;
                }
                if let Some(fixed) = root.app.prefs.display.work_fixed_execution_tier {
                    root.ui.workspace.tier_override = (tier != fixed).then_some(tier);
                } else if root.app.prefs.display.work_execution_tier != tier {
                    root.app.prefs.display.work_execution_tier = tier;
                    adapter::display::save(root);
                }
                model::reconcile(root);
                root.ui.workspace.menu = None;
                tx.focus(PROMPT, false);
            });
        if submenu {
            item = item
                .has_popup(HasPopup::Menu)
                .help("选择 Boost 处理方式")
                .child(icons::icon("chevron-right", 16.0, t.accent_text));
        } else if active {
            item = item.child(icons::icon("check", 16.0, t.accent_text));
        }
        list = list.child(motion::popover_item(item, index));
    }
    list
}

fn writing_area(root: &Root, width: f32) -> El {
    let compact = width < 528.0;
    let inset = tokens::writing_gutter(width);
    let t = tokens::tokens();
    let style = TextStyle::new(15.0, 400.0).lh(24.0);
    let lines = if compact { 3 } else { 4 };
    let prompt = text_input(&root.ui.new_work_prompt, style)
        .min_h(lines as f32 * style.line_px())
        .label(crate::ui::composer::input_label(root, "任务指令", "启动任务"))
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .w_full()
        .min_w(0.0)
        .color(t.text)
        .caret_blink(false)
        .no_focus_ring()
        .on_edit(|root: &mut Root| &mut root.ui.new_work_prompt)
        .on_submit(|root: &mut Root, _| submit(root));
    let prompt = Field::Launch.bind(root, prompt);
    let mut paper = col()
        .key("new-work-form")
        .w_full()
        .min_w(0.0)
        .px(inset)
        .pt(16.0)
        .pb(14.0)
        .gap(9.0)
        .radius(tokens::RADIUS_COMPOSER)
        .fill(t.card)
        .border(1.0, t.card.mix(t.text, 0.15))
        .focus_within_ring(1.0, 0.0, t.iris_b)
        .focus_within_flat()
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .px(5.0)
                .child(Field::Launch.with_badge(
                    root,
                    auto_grow(prompt, lines, 8).key("task-viewport"),
                )),
        );
    if let Some(status) = crate::ui::editor::receiving(root) {
        paper = paper.child(status);
    }
    if let Some(quotes) = crate::ui::annotations::work_list(root, false, width - 2.0 * inset) {
        paper = paper.child(quotes);
    }
    if !crate::ui::editor::work_files(root).is_empty() {
        paper = paper.child(crate::ui::editor::work_chips(
            root,
            width - 2.0 * inset - 2.0,
        ));
    }
    paper = paper.child(footer(root, width - 2.0 * inset - 2.0));
    if online(root)
        && let Err(reason) = parent_node(root)
    {
        paper = paper.child(
            widgets::caption(reason)
                .key("work-parent-issue")
                .role("status")
                .wrap_anywhere()
                .px(6.0),
        );
    }
    if let Some(review) = start::review(root) {
        paper = paper.child(review.key("work-start-review").px(6.0));
    }
    if online(root)
        && let Some(reason) = tier_issue(root).or_else(|| permissions::issue(root)).or_else(|| model::issue(root))
    {
        paper = paper.child(
            widgets::caption(reason)
                .key("work-model-issue")
                .role("status")
                .color(t.warn)
                .wrap_anywhere()
                .px(6.0),
        );
    }
    if !tokens::display_preferences().reduced_transparency() {
        paper = paper.shadow(5.0, 16.0, t.text.alpha(0.048));
    }
    paper
}

fn footer(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let enabled = can_submit(root);
    let needs_setup = online(root)
        && has_instruction(root)
        && root.app.models.needs_llm();
    let action = if root.ui.workspace.starting.is_some() {
        motion::status_text(widgets::caption("启动中…").role("status"))
    } else if needs_setup {
        models_view::setup_button()
    } else {
        let fg = if enabled { t.card } else { t.accent_text };
        let button = row()
            .key("start-work")
            .role("button")
            .label("启动后台任务")
            .help(crate::ui::composer::send_help(root, "在后台启动任务，可继续聊天"))
            .focusable(enabled)
            .disabled(!enabled)
            .h(34.0)
            .px(12.0)
            .gap(6.0)
            .items_center()
            .radius(tokens::RADIUS_MD)
            .focus_ring(2.0, 2.0, t.iris_b)
            .fill(if enabled {
                t.accent_text
            } else {
                t.card.mix(t.accent, 0.18)
            })
            .motion(motion::indicator())
            .child(text("启动任务").font(tokens::body()).color(fg))
            .child(icons::icon("arrow-right", 16.0, fg));
        if enabled {
            button
                .hover(t.text_secondary)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .on_press(submit)
        } else {
            button
        }
    };
    let controls = row()
        .w_full()
        .min_w(0.0)
        .h(34.0)
        .items_center()
        .gap(4.0)
        .child(
            icons::control("paperclip", "添加任务文件", true)
                .key("work-attach")
                .on_press(crate::ui::editor::choose_work_files),
        );
    let launch = launch(root);
    let (controls, access, tier_width, access_width) = if launch.planning {
        let access = widgets::caption("Standard · 只读")
            .key("work-plan-mode")
            .role("status")
            .label("本次规划使用 Standard，只读")
            .help("移除 /plan 后恢复原来的档位和权限")
            .color(t.text_secondary)
            .px(6.0);
        (controls, access, 0.0, 114.0)
    } else {
        let tier_width = match (launch.tier, launch.route) {
            (Tier::Workflow, _) => 176.0,
            (Tier::Boost, Some(_)) => 152.0,
            _ => 108.0,
        };
        (
            controls.child(tier_button(root)),
            permissions::trigger(root),
            tier_width,
            permissions::TRIGGER_WIDTH,
        )
    };
    let row_space = width - 32.0 - tier_width;
    let model_space = row_space - access_width - 118.0;
    if model_space < model::MIN_CONTROLS_W {
        return col()
            .key("work-launch")
            .w_full()
            .gap(4.0)
            .child(model::controls(root, controls, row_space))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .child(access)
                    .child(el().grow(1.0))
                    .child(action),
            );
    }
    model::controls(root, controls.key("work-launch").child(access), model_space)
        .child(el().grow(1.0))
        .child(action)
}

fn task_name_control(root: &Root) -> El {
    let t = tokens::tokens();
    let title = &root.ui.new_work_title;
    let style = TextStyle::new(14.0, 450.0).lh(20.0);
    if root.ui.workspace.naming {
        return text_input(title, style)
            .key(TITLE)
            .single_line()
            .label("任务名称，选填")
            .min_w(0.0)
            .grow(1.0)
            .h(30.0)
            .px(6.0)
            .py(5.0)
            .radius(tokens::RADIUS_SM)
            .color(t.text)
            .fill(t.card)
            .focus_ring(1.0, 0.0, t.iris_b)
            .caret_blink(false)
            .on_edit(|root: &mut Root| &mut root.ui.new_work_title)
            .on_focus_change(|root: &mut Root, focused, _| root.ui.workspace.naming = focused)
            .on_submit(|_: &mut Root, tx: &mut rune::Tx| tx.focus(PROMPT, false));
    }

    let name = title.text.trim();
    let control = if name.is_empty() {
        icons::control("pencil", "为任务命名", true)
    } else {
        row()
            .role("button")
            .label(format!("编辑任务名称，{name}"))
            .focusable(true)
            .items_center()
            .min_w(0.0)
            .grow(1.0)
            .h(30.0)
            .px(6.0)
            .gap(10.0)
            .radius(tokens::RADIUS_SM)
            .hover(t.press_overlay)
            .child(
                text(name)
                    .key("work-name-text")
                    .font(style)
                    .color(t.text)
                    .min_w(0.0)
                    .grow(1.0)
                    .shrink()
                    .truncate_middle_with(rune::MiddleTruncate::tail(4))
                    .help_when_truncated(name),
            )
            .child(icons::icon("pencil", 16.0, t.text))
    };
    control
        .key("work-name")
        .press_on_return()
        .on_press(|root: &mut Root, tx: &mut rune::Tx| {
            root.ui.workspace.naming = true;
            tx.focus_when_shown(TITLE, false);
        })
}

fn heading(root: &Root, width: f32) -> El {
    let chat_name;
    let project = if shell::restoring_chat(root) {
        "正在恢复会话…"
    } else if root.app.work_chat_filter().is_some() {
        chat_name = root.app.chat_title();
        chat_name.as_str()
    } else if let Some(id) = &root.app.nav.work_project_id {
        root.app
            .visible_projects()
            .iter()
            .find(|p| p.id == *id)
            .map_or("当前项目", |p| p.name.as_str())
    } else {
        "独立任务"
    };
    let mut bar = row()
        .key("work-heading")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(6.0);
    if !root.ui.workspace.naming && root.ui.new_work_title.text.trim().is_empty() {
        bar = bar.child(el().key("work-heading-space").grow(1.0));
    }
    bar.child(task_name_control(root))
        .child(project_button(root, project, (width * 0.48).min(300.0)))
}

fn work_row(root: &Root, work: &WorkRecord) -> El {
    let t = tokens::tokens();
    let id = work.id.clone();
    let title = if work.title.trim().is_empty() {
        work.prompt.lines().next().unwrap_or("未命名任务")
    } else {
        &work.title
    };
    let selected = root.app.works.selected.as_ref() == Some(&id);
    let generation = root.app.works.selection_generation();
    let phase = phase_label(&work.phase);
    let display = display_status(root, work);
    let status = status_label(display, work);
    let subtitle = if phase.is_empty() || display == WorkStatus::WaitingApproval || status == phase {
        tier_name(work.execution_tier).to_owned()
    } else {
        format!("{}  ·  {phase}", tier_name(work.execution_tier))
    };
    row()
        .key(format!("work-{id}"))
        .role("button")
        .label(format!("查看任务 {title}"))
        .focusable(true)
        .w_full()
        .min_h(56.0)
        .px(10.0)
        .gap(12.0)
        .items_center()
        .radius(10.0)
        .fill(if selected {
            t.sidebar_bg
        } else {
            Color::TRANSPARENT
        })
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(
            el().w(7.0)
                .h(7.0)
                .radius(4.0)
                .fill(status_color(display)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(text(title).font(tokens::body()).color(t.text).truncate())
                .child(widgets::caption(&subtitle).truncate()),
        )
        .child(motion::status_text(
            text(status)
                .key(format!("status-{id}-{display:?}"))
                .font(tokens::caption())
                .color(status_color(display)),
        ))
        .child(icons::icon("chevron-right", 14.0, t.text_tertiary))
        .on_press(move |root: &mut Root| {
            if generation == root.app.works.selection_generation()
                && root
                    .app
                    .visible_works()
                    .iter()
                    .any(|w| w.id == id && root.app.work_in_scope(w))
            {
                root.ui.workspace.list_for = None;
                root.ui.workspace.menu = None;
                shell::open_work(root, &id);
            }
        })
}

pub(super) fn tasks(root: &Root, home: bool) -> El {
    // Detail and creation callbacks can add rows after an archived tail.
    // Keep visibility consistent without cloning records or reordering pages.
    let works = root
        .app
        .visible_works()
        .iter()
        .filter(|w| root.app.nav.include_archived || !w.archived);
    let count = works.clone().count();
    let mut list = col().key("work-list").w_full().gap(3.0);
    if !online(root) {
        list = list.child(if home {
            widgets::caption("可以先写下任务指令，连接恢复后再手动启动。").wrap()
        } else {
            connection(root)
        });
    } else if root.app.works.loading {
        list = list.child(motion::status_text(
            widgets::caption("正在同步任务…").key("work-loading"),
        ));
    } else if let Some(error) = &root.app.works.error {
        list = list.child(motion::failure_feedback(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    widgets::caption(error)
                        .min_w(0.0)
                        .grow(1.0)
                        .wrap_anywhere()
                        .color(tokens::tokens().error),
                )
                .child(widgets::button("重试", widgets::Tone::Secondary, reload)),
        ));
    } else if count == 0 && root.app.works.next_after_id.is_none() {
        let label = if root.app.work_chat_filter().is_some() {
            "这段会话还没有后台任务"
        } else if root.app.nav.work_project().is_some() {
            "这个项目还没有后台任务"
        } else {
            "还没有后台任务"
        };
        return list.child(
            row()
                .w_full()
                .py(12.0)
                .gap(10.0)
                .items_center()
                .child(icons::icon("layers", 18.0, tokens::tokens().text_tertiary))
                .child(widgets::caption(label).wrap()),
        );
    }
    if root.app.works.list_reduced
        && root.app.works.error.is_none()
        && root.app.works.next_after_id.is_none()
    {
        list =
            list.child(widgets::caption("本次读取的任务较少，可切换项目或会话查找任务。").wrap());
    }
    let limit = if home && !root.ui.workspace.show_all {
        6
    } else {
        count
    };
    for work in works.take(limit) {
        list = list.child(work_row(root, work));
    }
    if count <= limit && root.app.works.next_after_id.is_some() {
        let busy = root.app.works.loading;
        let label = if busy {
            "正在加载…"
        } else {
            "加载更多任务"
        };
        list = list.child(
            widgets::button(label, widgets::Tone::Ghost, move |root| {
                // A reduced first page may contain fewer than six items.
                // Make newly fetched rows visible even in that case.
                if home {
                    root.ui.workspace.show_all = true;
                }
                adapter::more_works(root);
            })
            .key(if home {
                "work-home-more"
            } else {
                "work-panel-more"
            })
            .disabled(busy || !online(root)),
        );
    }
    if home && count > 6 {
        list = list.child(widgets::button(
            if root.ui.workspace.show_all {
                "收起"
            } else {
                "展开任务列表"
            },
            widgets::Tone::Ghost,
            |root| root.ui.workspace.show_all = !root.ui.workspace.show_all,
        ));
    }
    list
}

fn visible_panel_work_iter(root: &Root) -> impl Iterator<Item = &WorkRecord> {
    root.app
        .visible_works()
        .iter()
        .filter(|w| root.app.work_in_scope(w) && (root.app.nav.include_archived || !w.archived))
}

pub(super) fn visible_panel_work_count(root: &Root) -> usize {
    visible_panel_work_iter(root).count()
}

pub(super) fn visible_panel_works(root: &Root) -> Vec<&WorkRecord> {
    visible_panel_work_iter(root).collect()
}

pub(super) fn in_conversation(root: &Root) -> bool {
    root.app.nav.screen == Screen::Work
        && root.ui.workspace.conversation
        && root.app.works.selected.is_some()
}

/// Right-panel Work tab renders a Work conversation directly when not already
/// displaying a main-stage Work conversation (avoiding duplicate side-by-side views).
pub(super) fn in_panel_conversation(root: &Root) -> bool {
    !in_conversation(root)
        && !root.app.prefs.right_collapsed
        && root.app.nav.right_tab == crate::app::RightTab::Work
        && root.ui.workspace.list_for != Some(root.app.works.selection_generation())
        && root.app.selected_work().is_some()
}

pub(super) fn work_conversation_visible(root: &Root) -> bool {
    in_conversation(root) || in_panel_conversation(root)
}

pub(super) fn steering_visible(root: &Root) -> bool {
    in_panel_conversation(root) || inline_steering(root)
}

pub(in crate::ui) fn sync_panel_selection(root: &mut Root) -> bool {
    if !online(root)
        || in_conversation(root)
        || root.app.prefs.right_collapsed
        || root.app.nav.right_tab != crate::app::RightTab::Work
        || root.ui.workspace.list_for == Some(root.app.works.selection_generation())
        || root.app.works.selected.is_some()
        || root.app.works.loading
        || root.app.works.error.is_some()
        || root.app.works.next_after_id.is_some()
        || root.app.works.detail_loading
        || root.app.works.detail_failed
        || root.app.works.detail_too_large.is_some()
    {
        return false;
    }
    let single = {
        let mut iter = visible_panel_work_iter(root);
        match (iter.next(), iter.next()) {
            (Some(only), None) => Some(only.id.clone()),
            _ => None,
        }
    };
    let Some(id) = single else {
        return false;
    };
    shell::select_task_in_panel(root, &id);
    true
}

pub(super) fn pending_approval<'a>(root: &'a Root, work: &WorkRecord) -> Option<&'a crate::api::dto::PendingApprovalView> {
    root.app.visible_approvals().iter().find(|item| approval_for(work, item))
}

fn approval_for(work: &WorkRecord, item: &crate::api::dto::PendingApprovalView) -> bool {
    matches!(work.status, WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval)
        && item.work_id.as_ref() == Some(&work.id)
        && item.chat_id.as_ref().is_none_or(|id| Some(id) == work.parent_chat_id.as_ref())
}

pub(super) fn inline_steering(root: &Root) -> bool {
    in_conversation(root) || (root.app.nav.screen == Screen::Work
        && root.app.nav.right_tab == crate::app::RightTab::Editor
        && !root.app.prefs.right_collapsed
        && root.app.injection_target(root.app.works.selection_generation())
        && root.app.selected_work().is_some_and(|w| w.status == WorkStatus::Running
            || !root.app.works.injections.active.annotations.is_empty()))
}

pub fn view(root: &Root, width: f32, height: f32) -> El {
    if in_conversation(root) {
        return conversation::view(root, width, height);
    }
    let t = tokens::tokens();
    let measure = tokens::writing_width(width);
    let compact = measure < 528.0;
    let showing_list = !root.app.prefs.right_collapsed
        && root.app.nav.right_tab == crate::app::RightTab::Work
        && !in_panel_conversation(root)
        && (root.app.selected_work().is_none()
            || root.ui.workspace.list_for == Some(root.app.works.selection_generation()));
    let mut body = col()
        .key("work-home-column")
        .w(measure)
        .pt(if height < 710.0 || compact {
            24.0
        } else {
            64.0
        })
        .pb(32.0)
        .gap(if compact { 14.0 } else { 20.0 });
    if inline_steering(root) && let Some(work) = root.app.selected_work() {
        let which = if work.title.is_empty() { "当前任务" } else { &work.title };
        body = body.child(
            col().w_full().gap(8.0)
                .child(text(format!("补充指令 · {which}")).font(tokens::section()).color(t.text).truncate())
                .child(crate::ui::right_panel::injection::view(root, work, root.app.works.selection_generation(), measure))
        );
    }
    body = body.child(
        col()
            .key("work-composer")
            .w_full()
            .gap(8.0)
            .child(heading(root, measure))
            .child(writing_area(root, measure)),
    );
    let has_context = (!root.app.nav.temporary && root.app.chat.chat_id.is_some())
        || root.app.nav.work_project_id.is_some();
    let has_results = !root.app.visible_works().is_empty() || root.app.works.error.is_some();
    if !showing_list && (has_context || has_results || root.app.works.loading) {
        let mut heading = row()
            .key("recent-work-header")
            .w_full()
            .items_center()
            .gap(6.0)
            .flex_wrap()
            .child(text("近期任务").font(tokens::section()).color(t.text))
            .child(el().grow(1.0));
        if has_context {
            heading = heading.child(scope(root));
        }
        heading = heading.child(
            icons::button("refresh-cw", "刷新任务", reload)
                .key("recent-work-refresh")
                .disabled(!online(root) || root.app.works.loading),
        );
        body = body.child(
            col()
                .key("recent-work")
                .w_full()
                .gap(8.0)
                .pt(14.0)
                .child(heading)
                .child(widgets::divider())
                .child(tasks(root, true)),
        );
    }
    if let Some(menu) = root.ui.workspace.menu
        && (!matches!(menu, Menu::Tier | Menu::BoostRoute | Menu::Permission) || !launch(root).planning)
    {
        body = body.child(popup(root, menu));
    }
    col()
        .key("work-home")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .items_center()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{HealthResponse, InlineAnnotation};
    use crate::app::AttachmentDraft;
    use openo1_protocol::WorkIntent;
    use rune::TextEdit;

    #[test]
    fn locked_pro_preferences_and_parked_overrides_only_affect_new_drafts() {
        use crate::app::state::DisplayPreferences;
        for value in ["pro", "deep_research", "deep-research"] {
            let raw = serde_json::json!({
                "work_execution_tier": "boost",
                "work_fixed_execution_tier": value, "reduce_motion": true
            });
            let prefs: DisplayPreferences = serde_json::from_value(raw).unwrap();
            let mut root = Root::new();
            root.app.prefs.display = prefs.available_work_modes();
            assert_eq!(root.app.prefs.display.work_execution_tier, Tier::Boost);
            assert_eq!(root.app.prefs.display.work_fixed_execution_tier, Some(Tier::Standard));
            assert!(root.app.prefs.display.reduce_motion);
            assert_eq!(mode(&root), Tier::Standard);
            root.app.prefs.display.work_fixed_execution_tier = None;
            assert_eq!(mode(&root), Tier::Boost);
            root.ui.workspace.tier_override = Some(Tier::Pro);
            root.ui.workspace.boost_route = Some(BoostRoute::Investigator);
            assert_eq!(launch(&root).tier, Tier::Standard);
            assert_eq!(launch(&root).route, None);
        }
    }

    #[test]
    fn planning_uses_read_only_standard_without_changing_work_defaults() {
        let mut root = Root::new();
        root.app.nav.screen = Screen::Work;
        root.app.conn.phase = ConnPhase::Ready;
        root.app.health = Some(HealthResponse {
            work_intents: true,
            work_permissions: true,
            ..Default::default()
        });
        root.ui.launch_quotes.push(InlineAnnotation {
            id: "1".into(), target_node_id: "node".into(), quote: "/goal 复制的命令".into(),
            note: "/plan 引用内的命令".into(), reply: false,
            start_offset: None, end_offset: None, source_file: None, source_line: None,
        });
        root.app.work_attachments.insert((None, None), vec![AttachmentDraft {
            draft_id: 1, artifact_id: Some("artifact".into()), inline_text: None,
            name: "参考.md".into(), mime: "text/plain".into(), byte_len: 8,
            width: None, height: None, uploading: false, error: None,
        }]);
        for (tier, effective, route) in [
            (Tier::Boost, Tier::Boost, Some(BoostRoute::Investigator)),
            (Tier::Swarm, Tier::Swarm, None),
            (Tier::Pro, Tier::Standard, None),
        ] {
            root.app.prefs.display.work_execution_tier = tier;
            root.ui.workspace.boost_route = route;
            let prefs = root.app.prefs.display;
            root.ui.new_work_prompt = TextEdit::new("　/plan\n整理变更");
            let plan = request(&root);
            assert_eq!(plan.execution_tier, Some(Tier::Standard));
            assert_eq!(plan.permission_tier, Some(PermissionTier::ReadOnly));
            assert_eq!(plan.boost_route, None);
            assert!(model::issue(&root).is_none());
            assert!(accepts_request(&root, &plan));
            assert_eq!(plan.dispatch_spec.as_ref().unwrap().artifact_ids, ["artifact"]);
            assert_eq!(WorkIntent::parse(&plan.prompt).unwrap().0, WorkIntent::Plan);
            assert_eq!(openo1_protocol::work_quotes(&plan.prompt).unwrap().0, "/plan\n整理变更");
            let mut wrong = plan.clone();
            wrong.permission_tier = Some(PermissionTier::FullAccess);
            assert!(!accepts_request(&root, &wrong));
            root.app.health.as_mut().unwrap().work_intents = false;
            assert!(!accepts_request(&root, &plan));
            root.app.health.as_mut().unwrap().work_intents = true;
            for body in ["/plan　", "/goal\n"] {
                root.ui.new_work_prompt = TextEdit::new(body);
                assert!(!has_instruction(&root));
            }
            for (body, expected) in [("/goal 整理变更", Some(WorkIntent::Goal)), ("整理变更", None), ("", None)] {
                root.ui.new_work_prompt = TextEdit::new(body);
                let ordinary = request(&root);
                assert_eq!(WorkIntent::parse(&ordinary.prompt).map(|p| p.0), expected);
                assert!(same_draft(&root, &ordinary));
                assert!(!same_draft(&root, &plan));
                assert_eq!(ordinary.execution_tier, Some(effective));
                if tier == Tier::Swarm && body == "整理变更" {
                    assert!(!accepts_request(&root, &ordinary));
                    root.app.health.as_mut().unwrap().work_swarm = true;
                    assert!(accepts_request(&root, &ordinary));
                }
                let mut locked = ordinary.clone();
                locked.execution_tier = Some(Tier::Pro);
                assert!(!accepts_request(&root, &locked));
                assert_eq!(ordinary.permission_tier, Some(PermissionTier::FullAccess));
                assert_eq!(ordinary.boost_route, route);
                assert_eq!(root.app.prefs.display, prefs);
            }
        }
    }
}
