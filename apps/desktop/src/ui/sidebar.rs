//! Local navigation stays available on every screen. Browsing the sidebar
//! never creates a Chat or a Work. Only the Daemon owns the records below.

mod actions;
mod navigation;
mod project;
pub(super) use navigation::rail;
pub(super) use project::{ProjectEditor, form as project_form};
pub(super) use actions::active_menu;

use crate::api::dto::{Chat, WorkRecord, WorkStatus};
use crate::app::{Command, RightTab, Screen};
use crate::ui::{Root, adapter, icons, kit, motion, shell, tokens, workdesk};
use rune::{Color, El, TextStyle, Tx, col, el, row, text, text_input};
use std::rc::Rc;

pub fn close_actions(root: &mut Root) {
    root.ui.sidebar_menu_project = None;
    root.ui.sidebar_menu_chat = None;
    root.ui.sidebar_renaming = false;
    root.ui.sidebar_confirm_delete = None;
    root.ui.shell.moving_chat = false;
}

pub fn search(root: &mut Root, tx: &mut Tx) {
    search_with_caption(root, 0.0, tx);
}

pub(super) fn search_with_caption(root: &mut Root, caption_width: f32, tx: &mut Tx) {
    close_actions(root);
    root.ui.shell.searching = true;
    root.ui.shell.project_form = false;
    shell::reveal_sidebar(root, caption_width, tx);
    tx.scroll_to_y("sidebar-scroll", 0.0);
    tx.focus("sidebar-search-input", false);
}

pub(super) fn close_search(root: &mut Root, tx: &mut Tx) {
    root.ui.shell.searching = false;
    close_actions(root);
    tx.focus("sidebar-search", true);
}

pub fn new_project(root: &mut Root, tx: &mut Tx) {
    project::begin(root, None, tx);
}

fn reload_projects(root: &mut Root) {
    adapter::dispatch(
        root,
        Command::LoadProjects {
            include_archived: root.app.nav.include_archived,
        },
    );
}

fn reload_chats(root: &mut Root) {
    adapter::dispatch(
        root,
        Command::LoadChats {
            project_id: root.app.nav.project_id.clone(),
            include_archived: root.app.nav.include_archived,
        },
    );
}

pub fn toggle_archived(root: &mut Root) {
    close_actions(root);
    root.app.nav.include_archived = !root.app.nav.include_archived;
    leave_hidden_chat(root);
    reload_projects(root);
    reload_chats(root);
}

/// Keep the project selected and let normal draft binding park this branch.
pub(super) fn leave_hidden_chat(root: &mut Root) {
    if !root.app.nav.include_archived
        && !root.app.nav.temporary
        && root.app.active_chat().is_some_and(|chat| chat.archived)
    {
        root.ui.find_open = false;
        root.app.chat.select(None, None);
        adapter::sync_selection(root);
    }
}

pub(super) const UNASSIGNED: &str = "未归组会话";
const INSET: f32 = 12.0;
const INDENT: f32 = 16.0;
const ROW_H: f32 = 36.0;

pub fn view(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let searching = root.ui.shell.searching;
    let mut scroll = col()
        .key("sidebar-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(16.0)
        .px(INSET)
        .scroll_margin(8.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    let online = workdesk::online(root);
    let nav = &root.app.nav;
    let work = nav.screen == Screen::Work;
    if !searching
        && (online || root.ui.shell.project_form || !root.app.visible_projects().is_empty())
    {
        scroll = scroll.child(projects(root));
    }
    if searching
        || online
        || !root.app.visible_chats().is_empty()
        || !root.app.visible_works().is_empty()
    {
        scroll = scroll.child(loose_items(root).pb(8.0));
    }
    rune_kit::Sidebar::new()
        .inset(INSET)
        .header_padding(8.0, 8.0)
        .header(navigation::tools(root, false))
        .body(scroll)
        .footer(navigation::footer(root, false))
        .build(kit::neutral_kit())
        .role("navigation")
        .label(if work {
            "项目和任务"
        } else {
            "项目和会话"
        })
        .w(width)
        .min_w(width)
        .fill(t.sidebar_bg)
}

fn selected_surface(row: El) -> El {
    let t = tokens::tokens();
    row.fill(t.sidebar_bg.mix(t.accent, 0.16)).child(
        el().w(3.0)
            .radius(1.5)
            .fill(t.accent)
            .pin(Some(0.0), Some(9.0), None, Some(9.0))
            .inert(),
    )
}

fn button(label: &str, selected: bool) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .focusable(true)
        .h(30.0)
        .items_center()
        .gap(8.0)
        .px(10.0)
        .radius(10.0)
        .fill(if selected {
            t.sidebar_bg.mix(t.accent, 0.10)
        } else {
            Color::TRANSPARENT
        })
        .hover(t.text.alpha(0.055))
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
}

fn search_scope(root: &Root) -> &str {
    let nav = &root.app.nav;
    if let Some(id) = nav.sidebar_project() {
        return root
            .app
            .visible_projects()
            .iter()
            .find(|p| p.id == id && p.project_kind == nav.project_kind())
            .map(|p| p.name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or("当前项目");
    }
    if nav.screen == Screen::Work {
        if root.app.work_chat_filter().is_some() {
            "当前会话"
        } else {
            "全部任务"
        }
    } else if nav.unassigned_only {
        UNASSIGNED
    } else {
        "全部会话"
    }
}

fn reveal_result(root: &mut Root, tx: &mut Tx, key: String) {
    if root.app.nav.sidebar_project().is_some() {
        root.ui.shell.projects_folded = false;
    } else {
        root.ui.shell.chats_folded = false;
    }
    tx.scroll_into_view_in("sidebar-scroll", &key);
    tx.focus_when_shown_in("sidebar-scroll", key, true);
}

fn open_chat(root: &mut Root, tx: &mut Tx, id: &str) {
    let searching = root.ui.shell.searching;
    shell::open_chat(root, id);
    if searching && !root.ui.shell.searching {
        reveal_result(root, tx, format!("sidebar-chat-{id}"));
    }
}

fn open_work(root: &mut Root, tx: &mut Tx, id: &str) {
    let searching = root.ui.shell.searching;
    shell::open_work(root, id);
    if searching && !root.ui.shell.searching {
        reveal_result(root, tx, format!("sidebar-work-{id}"));
    }
}

fn open_first_match(root: &mut Root, tx: &mut Tx) {
    if root.ui.shell.query.is_composing() {
        return;
    }
    let query = root.ui.shell.query.text.trim().to_lowercase();
    if root.app.nav.screen == Screen::Work {
        if let Some(id) = root
            .app
            .visible_works()
            .iter()
            .find(|w| matches_work(root, w, &query))
            .map(|w| w.id.clone())
        {
            open_work(root, tx, &id);
        }
    } else if let Some(id) = root
        .app
        .visible_chats()
        .iter()
        .find(|c| matches_chat(root, c, &query))
        .map(|c| c.id.clone())
    {
        open_chat(root, tx, &id);
    }
}

fn search_field(root: &Root) -> El {
    let t = tokens::tokens();
    let work = root.app.nav.screen == Screen::Work;
    let label = if work {
        "查找已加载的任务"
    } else {
        "查找已加载的会话"
    };
    row()
        .key("sidebar-search-field")
        .w_full()
        .h(34.0)
        .pl(10.0)
        .pr(4.0)
        .gap(8.0)
        .items_center()
        .fill(t.card)
        .radius(10.0)
        .border(1.0, t.accent.alpha(0.45))
        .child(icons::icon("search", 16.0, t.text_secondary))
        .child(
            text_input(&root.ui.shell.query, tokens::body())
                .single_line()
                .key("sidebar-search-input")
                .label(label)
                .placeholder(label, t.text_tertiary)
                .help(format!("在「{}」中{label}标题", search_scope(root)))
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .on_mount(|_: &mut Root, tx| tx.focus("sidebar-search-input", false))
                .on_edit(|root: &mut Root| &mut root.ui.shell.query)
                .on_submit(open_first_match),
        )
        .child(
            icons::control("x", "退出查找", true)
                .key("sidebar-search-close")
                .size(26.0, 26.0)
                .on_press(close_search),
        )
}

fn heading(label: &str, folded: bool) -> El {
    let t = tokens::tokens();
    button(label, false)
        .expanded(!folded)
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(
            text(label)
                .font(TextStyle::new(13.0, 550.0).lh(18.0))
                .color(t.text_secondary)
                .min_w(0.0)
                .truncate(),
        )
        .child(icons::icon(
            if folded {
                "chevron-right"
            } else {
                "chevron-down"
            },
            13.0,
            t.text_tertiary,
        ))
}

fn projects(root: &Root) -> El {
    let folded = root.ui.shell.projects_folded;
    let nav = &root.app.nav;
    let group =
        col().key("projects").w_full().gap(1.0).child(
            row()
                .w_full()
                .items_center()
                .child(heading("项目", folded).key("toggle-projects").on_press(
                    |root: &mut Root| {
                        close_actions(root);
                        root.ui.shell.projects_folded = !root.ui.shell.projects_folded;
                        root.ui.shell.project_form = false;
                    },
                ))
                .child(filter_button(root))
                .child(
                    icons::control("plus", "新建项目", true)
                        .key("sidebar-add-project")
                        .expanded(root.ui.shell.project_form)
                        .on_press(new_project),
                ),
        );
    if folded {
        return group;
    }
    let mut list = col().key("project-list").w_full().gap(1.0);
    let mut any = false;
    for project in
        root.app.visible_projects().iter().filter(|p| {
            p.project_kind == nav.project_kind() && (nav.include_archived || !p.archived)
        })
    {
        any = true;
        let id = project.id.clone();
        let open = root.ui.sidebar_menu_project.as_deref() == Some(id.as_str());
        let selected = nav.sidebar_project() == Some(id.as_str());
        let label = if project.name.trim().is_empty() {
            "未命名项目"
        } else {
            &project.name
        };
        let t = tokens::tokens();
        let glyph = if selected {
            &rune_kit::glyphs::FOLDER_OPEN
        } else {
            &rune_kit::glyphs::FOLDER
        };
        let current = selected
            && match nav.screen {
                Screen::Chat => !nav.temporary && root.app.chat.chat_id.is_none(),
                Screen::Work => !workdesk::in_conversation(root),
                _ => false,
            };
        let entry = entry(label, selected)
            .expanded(selected)
            .key(format!("open-project-{id}"))
            .child(rune::icon(glyph, 16.0).color(if selected {
                t.accent_text
            } else {
                t.text_secondary
            }))
            .child(title(label, current))
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                let collapse = root.app.nav.sidebar_project() == Some(id.as_str());
                root.ui.shell.chats_folded = false;
                shell::select_scope(root, (!collapse).then(|| id.clone()), collapse);
                tx.scroll_into_view(format!("project-{id}"));
                tx.animated();
            });
        let kind = actions::Kind::Project;
        list = list.child(item(
            root,
            format!("project-{}", project.id),
            archive_badge(entry, project.archived),
            current,
            (
                project.pinned,
                actions::pin(
                    root,
                    kind,
                    &project.id,
                    project.updated_at_ms,
                    project.pinned,
                ),
            ),
            Some((open, actions::more(root, kind, &project.id, open))),
        ));
        if selected {
            list = list.child(motion::accordion_body(
                records(root).key(format!("project-items-{}", project.id)),
            ));
        }
    }
    if let Some(note) = list_state(
        root,
        any || root.ui.shell.project_form,
        "暂无项目",
        nav.projects_loading,
        nav.projects_error.as_deref(),
        reload_projects,
    ) {
        list = list.child(note);
    }
    group.child(motion::accordion_body(list))
}

fn in_scope(root: &Root, project_id: Option<&str>) -> bool {
    let nav = &root.app.nav;
    if let Some(id) = nav.project_id.as_deref() {
        project_id == Some(id)
    } else {
        !nav.unassigned_only || project_id.is_none()
    }
}

fn matches_chat(root: &Root, chat: &Chat, query: &str) -> bool {
    !chat.temporary
        && (root.app.nav.include_archived || !chat.archived)
        && in_scope(root, chat.project_id.as_deref())
        && (query.is_empty() || chat.display_title().to_lowercase().contains(query))
}

fn filter_button(root: &Root) -> El {
    let mut filter = icons::control("sliders-horizontal", "筛选与归档", true)
        .key("sidebar-filter")
        .has_popup(rune::HasPopup::Menu)
        .on_press(shell::scope_menu);
    if root.app.nav.include_archived {
        filter = filter.fill(tokens::tokens().accent_soft);
    }
    filter
}

fn loose_items(root: &Root) -> El {
    let nav = &root.app.nav;
    let ui = &root.ui.shell;
    let work = nav.screen == Screen::Work;
    let mut group = col().key("chats").w_full().gap(1.0);
    if ui.searching {
        return group.child(records(root));
    }
    let in_project = nav.sidebar_project().is_some();
    let title = if work && root.app.work_chat_filter().is_some() {
        "当前会话的任务"
    } else if work {
        "全部任务"
    } else if !in_project && !nav.unassigned_only {
        "全部会话"
    } else {
        UNASSIGNED
    };
    let folded = in_project || ui.chats_folded;
    group =
        group.child(
            row().w_full().items_center().child(
                heading(title, folded)
                    .key("toggle-chats")
                    .on_press(|root: &mut Root| {
                        close_actions(root);
                        if root.app.nav.sidebar_project().is_some() {
                            root.ui.shell.chats_folded = false;
                            shell::select_scope(root, None, true);
                        } else {
                            root.ui.shell.chats_folded = !root.ui.shell.chats_folded;
                        }
                    }),
            ),
        );
    if folded {
        group
    } else {
        group.child(motion::accordion_body(records(root)))
    }
}

fn work_title(work: &WorkRecord) -> &str {
    if work.title.trim().is_empty() {
        work.prompt
            .lines()
            .next()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未命名任务")
    } else {
        &work.title
    }
}

fn matches_work(root: &Root, w: &WorkRecord, query: &str) -> bool {
    (root.app.nav.include_archived || !w.archived)
        && root.app.work_in_scope(w)
        && (query.is_empty() || work_title(w).to_lowercase().contains(query))
}

fn continuation(root: &Root, work: bool) -> Option<El> {
    let (cursor, busy, action, label): (_, _, fn(&mut Root), _) = if work {
        (
            &root.app.works.next_after_id,
            root.app.works.loading,
            adapter::more_works,
            "加载更多任务",
        )
    } else {
        (
            &root.app.nav.chat_next_after,
            root.app.nav.chats_loading,
            adapter::more_chats,
            "加载更多会话",
        )
    };
    if cursor.is_none() || !workdesk::online(root) {
        return None;
    }
    if busy {
        return Some(note("正在加载更多…"));
    }
    Some(
        button(label, false)
            .w_full()
            .key(if work { "more-works" } else { "more-chats" })
            .child(icons::icon(
                "chevron-down",
                14.0,
                tokens::tokens().text_tertiary,
            ))
            .child(
                text(label)
                    .font(tokens::caption())
                    .color(tokens::tokens().text_secondary),
            )
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                action(root);
                if root.ui.shell.searching {
                    tx.focus("sidebar-search-input", false);
                }
            }),
    )
}

fn records(root: &Root) -> El {
    let nav = &root.app.nav;
    let ui = &root.ui.shell;
    let query = if ui.searching {
        ui.query.text.trim().to_lowercase()
    } else {
        String::new()
    };
    let mut list = record_list(!ui.searching && nav.sidebar_project().is_some()).key("chat-list");
    let mut count = 0;
    if nav.screen == Screen::Work {
        let works = &root.app.works;
        for work in root
            .app
            .visible_works()
            .iter()
            .filter(|w| matches_work(root, w, &query))
        {
            count += 1;
            list = list.child(work_row(root, work));
        }
        let empty = if query.is_empty() {
            "暂无任务"
        } else if works.next_after_id.is_some() {
            "已加载的任务中没有匹配项"
        } else {
            "没有匹配的任务"
        };
        if let Some(note) = list_state(
            root,
            count > 0,
            empty,
            works.loading,
            works.error.as_deref(),
            workdesk::reload,
        ) {
            list = list.child(note);
        }
        if let Some(more) = continuation(root, true) {
            list = list.child(more);
        }
        return with_search_header(root, list, count, !query.is_empty());
    }
    for chat in root
        .app
        .visible_chats()
        .iter()
        .filter(|c| matches_chat(root, c, &query))
    {
        count += 1;
        let current = root.app.chat.chat_id.as_deref() == Some(chat.id.as_str());
        let open = root.ui.sidebar_menu_chat.as_deref() == Some(chat.id.as_str());
        list = list.child(chat_row(
            root,
            chat,
            current && nav.screen == Screen::Chat,
            open,
        ));
        if current
            && !ui.searching
            && let Some(children) = children(root, &chat.id)
        {
            list = list.child(children);
        }
    }
    let empty = if query.is_empty() {
        "暂无会话"
    } else if nav.chat_next_after.is_some() {
        "已加载的会话中没有匹配项"
    } else {
        "没有匹配的会话"
    };
    let partial = nav.chat_legacy_partial && workdesk::online(root);
    if let Some(note) = list_state(
        root,
        count > 0 || partial,
        empty,
        nav.chats_loading,
        nav.chats_error.as_deref(),
        reload_chats,
    ) {
        list = list.child(note);
    }
    if partial {
        list = list.child(
            note("旧版服务仅返回部分对话")
                .key("legacy-chats-partial")
                .help("更新并重启本机服务后，可按项目查看并继续加载更早的对话。"),
        );
    }
    if let Some(more) = continuation(root, false) {
        list = list.child(more);
    }
    with_search_header(root, list, count, !query.is_empty())
}

fn with_search_header(root: &Root, list: El, count: usize, filtered: bool) -> El {
    if !root.ui.shell.searching {
        return list;
    }
    let t = tokens::tokens();
    let scope = search_scope(root);
    let mut header = row()
        .w_full()
        .pl(10.0)
        .gap(6.0)
        .h(30.0)
        .items_center()
        .child(
            text(scope)
                .key("search-scope")
                .font(TextStyle::new(13.0, 550.0).lh(18.0))
                .color(t.text_secondary)
                .min_w(0.0)
                .grow(1.0)
                .truncate_middle()
                .help_when_truncated(scope.to_owned()),
        );
    if count > 0 {
        let result = if filtered {
            format!("匹配 {count} 条")
        } else {
            format!("已加载 {count} 条")
        };
        header = header.child(
            text(result)
                .key("search-count")
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary)
                .help("只统计当前范围已加载的标题"),
        );
    }
    col()
        .w_full()
        .gap(1.0)
        .child(header.child(filter_button(root)))
        .child(list)
}

fn record_list(nested: bool) -> El {
    let list = col().w_full().gap(1.0);
    if !nested {
        return list;
    }
    let t = tokens::tokens();
    list.pl(INDENT).child(
        el().key("branch-guide")
            .w(5.0)
            .pin(Some(10.0), Some(0.0), None, Some(ROW_H / 2.0))
            .corners([0.0, 0.0, 0.0, 5.0])
            .border_sides([0.0, 0.0, 1.0, 1.0], t.sidebar_bg.mix(t.text, 0.23))
            .inert(),
    )
}

#[derive(Default)]
pub(super) struct RowActions {
    hovered: Option<Rc<str>>,
    focused: Option<Rc<str>>,
}

impl RowActions {
    fn visible(&self, key: &str) -> bool {
        self.hovered.as_deref() == Some(key) || self.focused.as_deref() == Some(key)
    }

    fn track(slot: &mut Option<Rc<str>>, id: &Rc<str>, inside: bool) {
        if inside {
            *slot = Some(id.clone());
        } else if slot.as_ref() == Some(id) {
            *slot = None;
        }
    }
}

fn chat_row(root: &Root, chat: &Chat, active: bool, open: bool) -> El {
    use rune_kit::glyphs;
    let t = tokens::tokens();
    let id = chat.id.clone();
    let label = chat.display_title();
    let tint = if active {
        t.accent_text
    } else {
        t.text_tertiary
    };
    let symbol = if chat.archived {
        icons::icon("archive", 16.0, tint).help("已归档")
    } else {
        icons::icon("chat", 16.0, tint)
    };
    let key = format!("chat-{}", chat.id);
    let actions_visible = open || root.ui.shell.row_actions.visible(&key);
    let mut select = entry(label, active)
        .key(format!("sidebar-chat-{id}"))
        .gap(4.0)
        .child(row().w(20.0).child(symbol))
        .child(title(label, active))
        .on_press(move |root: &mut Root, tx: &mut Tx| open_chat(root, tx, &id));
    for (marked, visible, glyph, hint) in [
        (
            chat.starred,
            !actions_visible,
            &glyphs::STAR_FILLED,
            "已标星",
        ),
        (chat.do_not_remember, true, &glyphs::EYE_OFF, "不记忆"),
        (
            chat.title_locked,
            !actions_visible,
            &glyphs::LOCK,
            "标题已锁定",
        ),
    ] {
        if marked {
            select = select.append_control_description(hint);
            if visible {
                select = select.child(rune::icon(glyph, 12.0).color(t.text_tertiary).help(hint));
            }
        }
    }
    let kind = actions::Kind::Chat;
    item(
        root,
        key,
        select,
        active,
        (
            chat.pinned,
            actions::pin(root, kind, &chat.id, chat.updated_at_ms, chat.pinned),
        ),
        Some((open, actions::more(root, kind, &chat.id, open))),
    )
}

fn item(
    root: &Root,
    key: String,
    content: El,
    current: bool,
    (pinned, pin): (bool, El),
    menu: Option<(bool, El)>,
) -> El {
    let t = tokens::tokens();
    let state = &root.ui.shell.row_actions;
    let show = state.visible(&key) || menu.as_ref().is_some_and(|(open, _)| *open);
    let key = Rc::<str>::from(key);
    let hover_key = key.clone();
    let focus_key = key.clone();
    // Keep action hit targets fixed. Only visible controls take space from the title.
    let mut reserved = if pinned || show { actions::PIN_W } else { 0.0 };
    let mut controls = row()
        .pin(None, Some(0.0), Some(2.0), Some(0.0))
        .items_center();
    if let Some((_, more)) = menu {
        controls = controls.child(more.keyboard_focus_only());
        if show {
            reserved += actions::MORE_W;
        }
    }
    let line = row()
        .key(key)
        .w_full()
        .h(ROW_H)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .hover_group()
        .hover(t.text.alpha(0.055))
        .motion(motion::indicator())
        .on_hover_change(move |root: &mut Root, inside, _| {
            RowActions::track(&mut root.ui.shell.row_actions.hovered, &hover_key, inside)
        })
        .on_focus_within_change(move |root: &mut Root, focused, _| {
            RowActions::track(&mut root.ui.shell.row_actions.focused, &focus_key, focused)
        })
        .pr(2.0 + reserved)
        .child(content.keyboard_focus_only())
        .child(controls.child(pin.keyboard_focus_only()));
    if current {
        selected_surface(line)
    } else {
        line
    }
}

fn entry(label: &str, selected: bool) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .checked(selected)
        .focusable(true)
        .focus_ring(1.5, 1.0, t.accent)
        .grow(1.0)
        .min_w(0.0)
        .h(ROW_H)
        .pl(10.0)
        .pr(3.0)
        .gap(8.0)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
}

fn title(label: &str, selected: bool) -> El {
    let t = tokens::tokens();
    text(label)
        .font(if selected {
            TextStyle::new(14.0, 580.0).lh(20.0)
        } else {
            tokens::body()
        })
        .color(if selected { t.accent_text } else { t.text })
        .grow(1.0)
        .min_w(0.0)
        .truncate_middle_with(rune::MiddleTruncate::tail(4))
        .help_when_truncated(label.to_owned())
}

fn archive_badge(mut entry: El, archived: bool) -> El {
    let t = tokens::tokens();
    if archived {
        entry = entry.child(icons::icon("archive", 13.0, t.text_tertiary).help("已归档"));
    }
    entry
}

fn children(root: &Root, chat_id: &str) -> Option<El> {
    let works = &root.app.works;
    let mut children = root
        .app
        .visible_works()
        .iter()
        .filter(|w| {
            w.parent_chat_id.as_deref() == Some(chat_id)
                && (root.app.nav.include_archived || !w.archived)
        })
        .peekable();
    let online = workdesk::online(root);
    if children.peek().is_none() && !(online && (works.loading || works.error.is_some())) {
        return None;
    }
    let mut branch = record_list(true)
        .key(format!("children-{chat_id}"))
        .motion(motion::container());
    for (i, work) in children.enumerate() {
        branch = branch.child(motion::popover_item(work_row(root, work), i));
    }
    if online && works.loading {
        branch = branch.child(note("正在加载任务…"));
    } else if online && works.error.is_some() {
        branch = branch.child(failure("任务加载失败", workdesk::reload));
    }
    if root.app.work_chat_filter() == Some(chat_id)
        && let Some(more) = continuation(root, true)
    {
        branch = branch.child(more);
    }
    Some(motion::accordion_body(branch))
}

fn work_row(root: &Root, work: &WorkRecord) -> El {
    let id = work.id.clone();
    let label = work_title(work);
    let selected = root.app.works.selected.as_deref() == Some(id.as_str())
        && (workdesk::in_conversation(root)
            || (!root.app.prefs.right_collapsed
                && root.app.nav.right_tab == RightTab::Work
                && root.ui.workspace.list_for != Some(root.app.works.selection_generation())));
    let current = selected && workdesk::in_conversation(root);
    let name = title(label, current);
    let display = workdesk::display_status(root, work);
    let status = workdesk::status_label(display, work);
    let status_color = if display == WorkStatus::Completed {
        tokens::tokens().text_tertiary
    } else {
        workdesk::status_color(display)
    };
    let line = entry(label, selected)
        .label(format!("{label}，{status}"))
        .key(format!("sidebar-work-{id}"))
        .child(icons::icon(
            "work",
            16.0,
            if selected {
                tokens::tokens().accent_text
            } else {
                tokens::tokens().text_tertiary
            },
        ))
        .child(
            if work.parent_chat_id.is_some() && root.app.nav.screen != Screen::Work {
                motion::status_text(name)
            } else {
                name
            },
        )
        .child(motion::status_text(
            text(status)
                .key(status)
                .font(tokens::caption())
                .color(status_color),
        ))
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if root.app.visible_works().iter().any(|w| w.id == id) {
                open_work(root, tx, &id);
            }
        });
    item(
        root,
        format!("work-row-{}", work.id),
        archive_badge(line, work.archived),
        current,
        (work.pinned, actions::work_pin(root, work)),
        None,
    )
}

fn note(label: &str) -> El {
    row()
        .h(30.0)
        .px(10.0)
        .items_center()
        .role("status")
        .child(motion::status_text(
            text(label)
                .key(label)
                .font(tokens::caption())
                .color(tokens::tokens().text_tertiary)
                .min_w(0.0)
                .truncate(),
        ))
}

fn failure(label: &str, retry: fn(&mut Root)) -> El {
    let t = tokens::tokens();
    motion::failure_feedback(
        row()
            .w_full()
            .h(30.0)
            .pl(10.0)
            .items_center()
            .child(
                text(label)
                    .role("status")
                    .font(tokens::caption())
                    .color(t.error)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(icons::button("refresh-cw", "重试", retry)),
    )
}

fn list_state(
    root: &Root,
    any: bool,
    empty: &str,
    loading: bool,
    error: Option<&str>,
    retry: fn(&mut Root),
) -> Option<El> {
    if !workdesk::online(root) {
        // The window banner owns the only connection notice and retry.
        // Don't label an unread list as empty or echo the same error twice.
        return None;
    }
    if loading {
        return (!any).then(|| note("正在加载…"));
    }
    if let Some(reason) = error {
        return Some(failure(if any { "刷新失败" } else { "加载失败" }, retry).help(reason));
    }
    (!any).then(|| note(empty))
}
