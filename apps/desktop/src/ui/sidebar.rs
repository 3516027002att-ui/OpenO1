//! Left sidebar: screen switcher, projects (L1) and chats (L2).

use rune::{El, col, el, row, text, text_input};

use crate::api::dto::{CreateChat, CreateProject, OrchestrationProfileKind};
use crate::app::{Command, Screen};
use crate::ui::Root;
use crate::ui::adapter;
use crate::ui::tokens;
use crate::ui::widgets::{self, Tone};

pub fn view(root: &Root, drawer: bool) -> El {
    let t = tokens::tokens();
    if root.app.prefs.sidebar_collapsed || drawer {
        return el().key("sidebar").w(0.0).h_full();
    }

    let mut pane = col()
        .key("sidebar")
        .w(tokens::SIDEBAR_W)
        // Four navigation chips plus sidebar padding must still fit.
        .min_w(228.0)
        .shrink()
        .h_full()
        .padding(tokens::S2)
        .gap(tokens::S2)
        .fill(t.sidebar_bg);

    pane = pane.child(crate::ui::shell::screen_tabs(root));

    if root.app.nav.screen == Screen::Chat {
        pane = pane
            .child(widgets::button(
                "新对话",
                Tone::Primary,
                |root: &mut Root| {
                    let req = CreateChat {
                        id: None,
                        project_id: root.app.nav.project_id.clone(),
                        title: None,
                        title_locked: false,
                        pinned: false,
                        reasoning_effort: None,
                        execution_tier: OrchestrationProfileKind::Standard,
                    };
                    let idem = root.app.next_idempotency_key();
                    adapter::dispatch(root, Command::CreateChat { req, idem });
                },
            ))
            .child(
                col()
                    .key("sidebar-scroll")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .gap(tokens::S2)
                    .scroll(rune::ScrollSpec { stick_bottom: false })
                    .child(projects(root))
                    .child(chats(root)),
            );
    } else {
        pane = pane.child(el().grow(1.0));
    }

    pane.child(footer(root))
}

fn projects(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("projects")
        .w_full()
        .gap(2.0)
        .child(widgets::caption("项目"));

    for project in root.app.visible_projects() {
        let selected = root.app.nav.project_id.as_deref() == Some(project.id.as_str());
        let id = project.id.clone();
        let label = project.name.clone();
        list = list.child(
            row()
                .key(format!("project-{id}"))
                .w_full()
                .h(28.0)
                .px(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if selected {
                    t.accent_soft
                } else {
                    rune::Color::TRANSPARENT
                })
                .press(t.press_overlay)
                .press_scale(crate::ui::motion::PRESS_SCALE)
                .motion(crate::ui::motion::indicator())
                .child(
                    text(label)
                        .font(tokens::body())
                        .color(if selected { t.text } else { t.text_secondary })
                        .truncate()
                        .grow(1.0),
                )
                .child(if project.pinned {
                    text("📌").font(tokens::caption())
                } else {
                    el().w(0.0)
                })
                .on_press(move |root: &mut Root| {
                    adapter::select_project(root, id.clone());
                }),
        );
    }

    list.child(
        row()
            .key("new-project")
            .w_full()
            .gap(tokens::S1)
            .items_center()
            .child(
                text_input(&root.ui.new_project_name, tokens::body())
                    .key("new-project-name")
                    .label("新项目名称")
                    .placeholder("新项目名称", t.text_tertiary)
                    .color(t.text)
                    .h(26.0)
                    .px(tokens::S2)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.card)
                    .grow(1.0)
                    .on_edit(|root: &mut Root| &mut root.ui.new_project_name)
                    .on_submit(|root: &mut Root, _| create_project(root)),
            )
            .child(
                el().role("button")
                    .label("创建项目")
                    .focusable(true)
                    .w(26.0)
                    .h(26.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .fill(t.accent_soft)
                    .press(t.press_overlay)
                    .press_scale(crate::ui::motion::PRESS_SCALE)
                    .child(text("+").font(tokens::body()).color(t.text))
                    .on_press(|root: &mut Root| create_project(root)),
            ),
    )
}

fn create_project(root: &mut Root) {
    let name = root.ui.new_project_name.text.trim().to_string();
    if name.is_empty() {
        return;
    }
    root.ui.new_project_name = rune::TextEdit::new("");
    let req = CreateProject {
        id: None,
        name,
        description: String::new(),
        workspace_mode: Default::default(),
        workspace_path: None,
        permission_tier: Default::default(),
        capability_policy: None,
        pinned: false,
    };
    adapter::dispatch(root, Command::CreateProject { req });
}

fn chats(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("chats")
        .w_full()
        .gap(2.0)
        .child(widgets::caption("会话"));

    let visible = root.app.visible_chats().iter().filter(|chat| {
        match (&root.app.nav.project_id, &chat.project_id) {
            (Some(pid), Some(cid)) => pid == cid,
            (Some(_), None) => false,
            (None, _) => true,
        }
    });

    let mut any = false;
    for chat in visible {
        any = true;
        let active = root.app.chat.chat_id.as_deref() == Some(chat.id.as_str());
        let id = chat.id.clone();
        let title = if chat.title.trim().is_empty() {
            "未命名会话".to_string()
        } else {
            chat.title.clone()
        };
        list = list.child(
            row()
                .key(format!("chat-{id}"))
                .w_full()
                .h(30.0)
                .px(tokens::S2)
                .gap(tokens::S1)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if active {
                    t.accent_soft
                } else {
                    rune::Color::TRANSPARENT
                })
                .press(t.press_overlay)
                .press_scale(crate::ui::motion::PRESS_SCALE)
                .motion(crate::ui::motion::indicator())
                .child(
                    text(title)
                        .font(tokens::body())
                        .color(if active { t.text } else { t.text_secondary })
                        .truncate()
                        .grow(1.0),
                )
                .child(if chat.pinned {
                    text("📌").font(tokens::caption())
                } else {
                    el().w(0.0)
                })
                .on_press(move |root: &mut Root| adapter::select_chat(root, id.clone())),
        );
    }

    if !any {
        list = list.child(widgets::caption("暂无会话"));
    }
    list
}

fn footer(root: &Root) -> El {
    let t = tokens::tokens();
    row()
        .key("sidebar-footer")
        .w_full()
        .gap(tokens::S1)
        .items_center()
        .child(
            text(
                root.app
                    .conn
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "未发现守护进程".into()),
            )
            .font(tokens::caption())
            .color(t.text_tertiary)
            .truncate()
            .grow(1.0),
        )
        .child(
            el().role("button")
                .label("快捷键")
                .focusable(true)
                .w(22.0)
                .h(22.0)
                .center()
                .radius(tokens::RADIUS_SM)
                .press(t.press_overlay)
                .press_scale(crate::ui::motion::PRESS_SCALE)
                .child(text("?").font(tokens::caption()).color(t.text_secondary))
                .on_press(|root: &mut Root| {
                    root.ui.shortcuts_open = !root.ui.shortcuts_open;
                }),
        )
}
