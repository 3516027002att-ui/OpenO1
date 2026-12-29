//! Local navigation stays available on every screen. Browsing the sidebar
//! never creates a Chat or a Work. Only the Daemon owns the records below.

mod actions;
mod project;
pub(super) use project::{ProjectEditor, form as project_form};

use crate::api::dto::{Chat, WorkRecord};
use crate::app::{Command, RightTab, Screen};
use crate::ui::{Root, adapter, icons, motion, shell, tokens, workdesk};
use rune::{Color, El, Tx, col, row, text, text_input};

pub fn close_actions(root: &mut Root) {
    root.ui.sidebar_menu_project = None;
    root.ui.sidebar_menu_chat = None;
    root.ui.sidebar_confirm_delete = None;
    root.ui.shell.moving_chat = false;
}

fn reveal(root: &mut Root, tx: &mut Tx, field: &'static str) {
    close_actions(root);
    // A drawer borrows the sidebar's space. Leave a docked inspector open
    // when the sidebar is already present.
    root.app.prefs.sidebar_collapsed = false;
    if !root.app.prefs.right_collapsed {
        tx.read_layout("sidebar", |root: &mut Root, rect, _| {
            if rect.is_none() {
                crate::ui::editor::stop_preview(root);
                root.app.prefs.right_collapsed = true;
            }
        });
    }
    tx.scroll_to_y("sidebar-scroll", 0.0);
    tx.focus(field, false);
}

pub fn search(root: &mut Root, tx: &mut Tx) {
    root.ui.shell.searching = true;
    root.ui.shell.chats_folded = false;
    root.ui.shell.project_form = false;
    reveal(root, tx, "sidebar-search-input");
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
    if !root.app.nav.include_archived && !root.app.nav.temporary
        && root.app.active_chat().is_some_and(|chat| chat.archived)
    {
        root.ui.find_open = false;
        root.app.chat.select(None, None);
        adapter::sync_selection(root);
    }
}

pub fn view(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let searching = root.ui.shell.searching;
    let mut scroll = col()
        .key("sidebar-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(22.0)
        .px(12.0)
        .pb(12.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    let online = workdesk::online(root);
    let nav = &root.app.nav;
    let work = nav.screen == Screen::Work;
    if !searching && (online || root.ui.shell.project_form || !root.app.visible_projects().is_empty()) {
        scroll = scroll.child(projects(root));
    }
    if searching || online || !root.app.visible_chats().is_empty() || !root.app.visible_works().is_empty() {
        scroll = scroll.child(loose_items(root));
    }
    let label = if work { "新建任务" } else { "新对话" };
    let create = button(label, false)
        .key(if work { "sidebar-new-work" } else { "sidebar-new-chat" })
        .grow(1.0).h(38.0).gap(9.0).px(12.0)
        .fill(t.card).border(1.0, t.separator)
        .child(icons::icon("plus", 18.0, t.accent_text))
        .child(text(label).font(tokens::body()).color(t.text).grow(1.0))
        .child(text("Ctrl + N").font(tokens::caption()).color(t.text_tertiary));
    let mut tools = col().w_full().px(14.0).pt(14.0).pb(12.0).gap(6.0)
        .child(row().w_full().gap(6.0).items_center()
            .child(if work { create.on_press(shell::new_work) } else { create.on_press(shell::new_chat) })
            .child(icons::control("search", if work { "查找任务   Ctrl + K" } else { "查找会话   Ctrl + K" }, true)
                .key("sidebar-search").size(36.0, 36.0).expanded(searching).on_press(search)));
    if !work {
        let label = if nav.temporary { "结束临时聊天" } else { "临时聊天" };
        tools = tools.child(button(label, nav.temporary).key("sidebar-temporary-chat")
            .w_full().h(32.0).px(12.0).gap(9.0).checked(nav.temporary)
            .child(icons::icon("clock", 17.0, t.text_secondary))
            .child(text(label).font(tokens::body()).color(t.text_secondary))
            .on_press(shell::temporary_chat));
    }
    let in_library = nav.screen == Screen::Library;
    tools = tools.child(
        button("资料库", in_library)
            .key("sidebar-library")
            .w_full()
            .h(32.0)
            .px(12.0)
            .gap(9.0)
            .checked(in_library)
            .child(icons::icon(
                "folder",
                17.0,
                if in_library { t.accent_text } else { t.text_secondary },
            ))
            .child(
                text("资料库")
                    .font(tokens::body())
                    .color(if in_library { t.accent_text } else { t.text_secondary }),
            )
            .on_press(|root: &mut Root, tx: &mut rune::Tx| shell::go(root, Screen::Library, tx)),
    );
    if searching { tools = tools.child(search_field(root)); }
    col()
        .key("sidebar")
        .role("navigation")
        .label(if work { "项目和任务" } else { "项目和会话" })
        .w(width)
        .min_w(width)
        .h_full()
        .fill(t.sidebar_bg)
        .child(tools)
        .child(scroll)
        .child(footer())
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

fn search_field(root: &Root) -> El {
    let t = tokens::tokens();
    let work = root.app.nav.screen == Screen::Work;
    let scope = root.app.nav.sidebar_project()
        .and_then(|id| root.app.visible_projects().iter().find(|p| p.id == id))
        .map(|p| p.name.as_str()).unwrap_or(if work {
            if root.app.work_chat_filter().is_some() { "当前会话" } else { "全部任务" }
        } else if root.app.nav.unassigned_only { "无项目" } else { "全部会话" });
    let label = if work { "查找已加载的任务" } else { "查找已加载的会话" };
    row()
        .key("sidebar-search-field")
        .w_full()
        .h(30.0)
        .pl(9.0)
        .pr(2.0)
        .gap(6.0)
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
                .help(format!("在「{scope}」中{label}标题"))
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .on_mount(|_: &mut Root, tx| tx.focus("sidebar-search-input", false))
                .on_edit(|root: &mut Root| &mut root.ui.shell.query)
                .on_submit(|root: &mut Root, _| {
                    if root.ui.shell.query.is_composing() {
                        return;
                    }
                    let query = root.ui.shell.query.text.trim().to_lowercase();
                    if root.app.nav.screen == Screen::Work {
                        if let Some(id) = root.app.visible_works().iter()
                            .find(|w| matches_work(root, w, &query)).map(|w| w.id.clone()) {
                            root.ui.shell.searching = false;
                            shell::open_work(root, &id);
                        }
                        return;
                    }
                    if let Some(id) = root
                        .app
                        .visible_chats()
                        .iter()
                        .find(|c| matches_chat(root, c, &query))
                        .map(|c| c.id.clone())
                    {
                        shell::open_chat(root, &id);
                    }
                }),
        )
        .child(
            icons::button("x", "退出查找", |root| {
                root.ui.shell.searching = false;
                close_actions(root);
            })
            .key("sidebar-search-close")
            .size(26.0, 26.0),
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
                .font(tokens::caption())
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
    for project in root
        .app
        .visible_projects()
        .iter()
        .filter(|p| p.project_kind == nav.project_kind() && (nav.include_archived || !p.archived))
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
        let entry = entry(label, selected).expanded(selected).gap(6.0).pl(5.0)
            .key(format!("open-project-{id}"))
            .child(icons::icon(if selected { "chevron-down" } else { "chevron-right" }, 13.0, tokens::tokens().text_tertiary))
            .child(icons::icon("folder", 16.0, tokens::tokens().text_secondary))
            .child(title(label, selected))
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                let collapse = root.app.nav.sidebar_project() == Some(id.as_str());
                root.ui.shell.chats_folded = false;
                shell::select_scope(root, (!collapse).then(|| id.clone()), collapse);
                tx.scroll_into_view(format!("project-{id}"));
                tx.animated();
            });
        let line = item(selected || open)
            .key(format!("project-{}", project.id))
            .child(entry);
        list = list.child(
            archive_badge(line, project.archived)
                .child(actions::pin(root, actions::Kind::Project, &project.id, project.updated_at_ms, project.pinned))
                .child(actions::more(
                    root,
                    actions::Kind::Project,
                    &project.id,
                    open,
                )),
        );
        if open {
            list = list.child(actions::project_menu(root, project));
        }
        // The daemon loads a single open branch. Build its children exactly
        // once, even for imports containing hundreds of projects.
        if selected {
            list = list.child(motion::accordion_body(
                records(root).key(format!("project-items-{}", project.id)).pl(20.0),
            ));
        }
    }
    if let Some(note) = list_state(
        root,
        any || root.ui.shell.project_form,
        if nav.screen == Screen::Work { "选择文件夹新建项目" } else { "用项目整理相关对话" },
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
    !chat.temporary && (root.app.nav.include_archived || !chat.archived)
        && in_scope(root, chat.project_id.as_deref())
        && (query.is_empty() || chat.display_title().to_lowercase().contains(query))
}

fn filter_button(root: &Root) -> El {
    let mut filter = icons::control("sliders-horizontal", "筛选与归档", true)
        .key("sidebar-filter").has_popup(rune::HasPopup::Menu)
        .on_press(shell::scope_menu);
    if root.app.nav.include_archived { filter = filter.fill(tokens::tokens().accent_soft); }
    filter
}

fn loose_items(root: &Root) -> El {
    let nav = &root.app.nav;
    let ui = &root.ui.shell;
    let work = nav.screen == Screen::Work;
    let mut group = col().key("chats").w_full().gap(1.0);
    if ui.searching {
        let header = if work { "已加载的任务" } else { "已加载的会话" };
        return group.child(row().w_full().items_center().child(note(header).grow(1.0))
            .child(filter_button(root))).child(records(root));
    }
    let in_project = nav.sidebar_project().is_some();
    let title = if work && root.app.work_chat_filter().is_some() {
        "当前会话的任务"
    } else if work { "全部任务" }
    else if !in_project && !nav.unassigned_only { "全部会话" }
    else { "未归入项目的聊天" };
    let folded = in_project || ui.chats_folded;
    group = group.child(row().w_full().items_center().child(
        heading(title, folded).key("toggle-chats").on_press(|root: &mut Root| {
            close_actions(root);
            if root.app.nav.sidebar_project().is_some() {
                root.ui.shell.chats_folded = false;
                shell::select_scope(root, None, true);
            } else {
                root.ui.shell.chats_folded = !root.ui.shell.chats_folded;
            }
        }),
    ));
    if folded { group } else { group.child(motion::accordion_body(records(root))) }
}

fn matches_work(root: &Root, w: &WorkRecord, query: &str) -> bool {
    (root.app.nav.include_archived || !w.archived)
        && root.app.work_in_scope(w)
        && (query.is_empty() || w.title.to_lowercase().contains(query))
}

fn continuation(root: &Root, work: bool) -> Option<El> {
    let (cursor, busy, action, label): (_, _, fn(&mut Root), _) = if work {
        (&root.app.works.next_after_id, root.app.works.loading, adapter::more_works, "加载更多任务")
    } else {
        (&root.app.nav.chat_next_after, root.app.nav.chats_loading, adapter::more_chats, "加载更多聊天")
    };
    if cursor.is_none() || !workdesk::online(root) { return None; }
    if busy { return Some(note("正在加载更多…")); }
    Some(button(label, false).w_full().key(if work { "more-works" } else { "more-chats" })
        .child(icons::icon("chevron-down", 14.0, tokens::tokens().text_tertiary))
        .child(text(label).font(tokens::caption()).color(tokens::tokens().text_secondary))
        .on_press(action))
}

fn records(root: &Root) -> El {
    let nav = &root.app.nav;
    let ui = &root.ui.shell;
    let query = if ui.searching { ui.query.text.trim().to_lowercase() } else { String::new() };
    let mut list = col().key("chat-list").w_full().gap(1.0);
    if nav.screen == Screen::Work {
        let works = &root.app.works;
        let mut any = false;
        for work in root.app.visible_works().iter().filter(|w| matches_work(root, w, &query)) {
            any = true;
            list = list.child(work_row(root, work, false));
        }
        let empty = if !query.is_empty() { "没有匹配的任务" } else { "还没有任务" };
        if let Some(note) = list_state(root, any, empty, works.loading, works.error.as_deref(), workdesk::reload) {
            list = list.child(note);
        }
        if let Some(more) = continuation(root, true) { list = list.child(more); }
        return list;
    }
    let mut any = false;
    for chat in root
        .app
        .visible_chats()
        .iter()
        .filter(|c| matches_chat(root, c, &query))
    {
        any = true;
        let current = root.app.chat.chat_id.as_deref() == Some(chat.id.as_str());
        let open = root.ui.sidebar_menu_chat.as_deref() == Some(chat.id.as_str());
        list = list.child(chat_row(
            root,
            chat,
            current && nav.screen == Screen::Chat,
            open,
        ));
        if open {
            list = list.child(actions::chat_menu(root, chat));
        }
        // Only the selected thread can own an expanded branch. The total
        // cost stays linear in the two lists even for a large project.
        if current {
            if let Some(children) = children(root, &chat.id) {
                list = list.child(children);
            }
        }
    }
    let empty = if !query.is_empty() {
        "没有匹配的会话"
    } else if nav.project_id.is_some() {
        "项目里还没有对话"
    } else if nav.unassigned_only {
        "没有未归入项目的对话"
    } else {
        "发送后，对话会保存在这里"
    };
    let partial = nav.chat_legacy_partial && workdesk::online(root);
    if let Some(note) = list_state(
        root,
        any || partial,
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
    if let Some(more) = continuation(root, false) { list = list.child(more); }
    list
}

fn chat_row(root: &Root, chat: &Chat, active: bool, open: bool) -> El {
    use rune_kit::glyphs;
    let t = tokens::tokens();
    let id = chat.id.clone();
    let label = chat.display_title();
    let mut select = entry(label, active)
        .gap(8.0)
        .child(icons::icon("chat", 15.0, if active { t.accent_text } else { t.text_tertiary }))
        .child(title(label, active))
        .on_press(move |root: &mut Root| shell::open_chat(root, &id));
    for (show, glyph, hint) in [
        (chat.starred, &glyphs::STAR_FILLED, "已标星"),
        (chat.do_not_remember, &glyphs::EYE_OFF, "不记忆"),
        (chat.title_locked, &glyphs::LOCK, "标题已锁定"),
    ] {
        if show {
            select = select.child(rune::icon(glyph, 12.0).color(t.text_tertiary).help(hint));
        }
    }
    item(active || open)
        .key(format!("chat-{}", chat.id))
        .child(archive_badge(select, chat.archived))
        .child(actions::pin(root, actions::Kind::Chat, &chat.id, chat.updated_at_ms, chat.pinned))
        .child(actions::more(root, actions::Kind::Chat, &chat.id, open))
}

fn item(selected: bool) -> El {
    let t = tokens::tokens();
    row()
        .w_full()
        .h(36.0)
        .pr(2.0)
        .items_center()
        .radius(10.0)
        .hover_group()
        .fill(if selected {
            t.sidebar_bg.mix(t.accent, 0.10)
        } else {
            Color::TRANSPARENT
        })
        .hover(t.text.alpha(0.055))
        .motion(motion::indicator())
}

fn entry(label: &str, selected: bool) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .checked(selected)
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .h(36.0)
        .pl(10.0)
        .pr(4.0)
        .gap(8.0)
        .items_center()
        .radius(10.0)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
}

fn title(label: &str, selected: bool) -> El {
    let t = tokens::tokens();
    text(label)
        .font(tokens::body())
        .color(if selected { t.accent_text } else { t.text_secondary })
        .grow(1.0)
        .min_w(0.0)
        .truncate()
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
    let mut branch = col()
        .key(format!("children-{chat_id}"))
        .w_full()
        .pl(16.0)
        .gap(1.0)
        .motion(motion::container());
    for (i, work) in children.enumerate() {
        branch = branch.child(motion::popover_item(work_row(root, work, true), i));
    }
    if online && works.loading {
        branch = branch.child(note("正在加载任务…"));
    } else if online && works.error.is_some() {
        branch = branch.child(failure("任务加载失败", workdesk::reload));
    }
    if root.app.work_chat_filter() == Some(chat_id)
        && let Some(more) = continuation(root, true) { branch = branch.child(more); }
    Some(motion::accordion_body(branch))
}

fn work_row(root: &Root, work: &WorkRecord, nested: bool) -> El {
    let id = work.id.clone();
    let label = if work.title.trim().is_empty() {
        work.prompt.lines().next().filter(|s| !s.trim().is_empty()).unwrap_or("未命名任务")
    } else {
        &work.title
    };
    let selected = root.app.works.selected.as_deref() == Some(id.as_str())
        && (workdesk::in_conversation(root)
            || (!root.app.prefs.right_collapsed && root.app.nav.right_tab == RightTab::Work
                && root.ui.workspace.list_for != Some(root.app.works.selection_generation())));
    let name = title(label, selected);
    let display = workdesk::display_status(root, work);
    let status = workdesk::status_label(display, work);
    let line = entry(label, selected)
        .key(format!("sidebar-work-{id}"))
        .child(icons::icon("work", 14.0, tokens::tokens().text_secondary))
        .child(if nested {
            motion::status_text(name)
        } else {
            name
        })
        .child(motion::status_text(
            text(status)
                .key(status)
                .font(tokens::caption())
                .color(workdesk::status_color(display)),
        ))
        .on_press(move |root: &mut Root| {
            if root.app.visible_works().iter().any(|w| w.id == id) {
                close_actions(root);
                root.ui.shell.searching = false;
                shell::open_work(root, &id);
            }
        });
    item(selected)
        .key(format!("work-row-{}", work.id))
        .child(archive_badge(line, work.archived))
        .child(actions::work_pin(root, work))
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

fn footer() -> El {
    let t = tokens::tokens();
    let settings = button("设置", false)
        .key("sidebar-preferences")
        .h(36.0)
        .grow(1.0)
        .child(icons::icon("settings", 17.0, t.text_secondary))
        .child(text("设置").font(tokens::body()).color(t.text))
        .on_press(shell::preferences_menu);
    row()
        .key("sidebar-footer")
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(2.0)
        .items_center()
        .child(settings)
        .child(
            icons::button("keyboard", "键盘快捷键", |root| {
                root.ui.shortcuts_open = true
            })
            .key("sidebar-shortcuts")
            .size(36.0, 36.0)
            .radius(18.0),
        )
}
