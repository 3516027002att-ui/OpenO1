//! Left sidebar: screen switcher, projects (L1), scope filters and chats (L2).

use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    CreateChat, CreateProject, PermissionTier, UpdateChat, UpdateProject,
};
use crate::app::{Command, RightTab, Screen, ToastKind};
use crate::ui::Root;
use crate::ui::adapter;
use crate::ui::motion;
use crate::ui::tokens;
use crate::ui::widgets::{self, Tone};

pub fn view(root: &Root, drawer: bool, narrow: bool) -> El {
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
                        project_id: root.app.nav.project_id.clone(),
                        ..Default::default()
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
                    .child(chats(root, narrow)),
            );
    } else {
        pane = pane.child(el().grow(1.0));
    }

    pane.child(footer(root))
}

fn scope_bar(root: &Root) -> El {
    let all_selected = root.app.nav.project_id.is_none() && !root.app.nav.unassigned_only;
    let unassigned_selected = root.app.nav.project_id.is_none() && root.app.nav.unassigned_only;
    let archived = root.app.nav.include_archived;
    row()
        .key("sidebar-scope")
        .w_full()
        .gap(tokens::S1)
        .flex_wrap()
        .child(
            widgets::chip("全部", all_selected, |root| {
                adapter::select_project_all(root);
            })
            .key("scope-all")
            .h(22.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip("无项目", unassigned_selected, |root| {
                adapter::select_project_unassigned(root);
            })
            .key("scope-unassigned")
            .h(22.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip(
                if archived { "含归档" } else { "归档" },
                archived,
                |root| {
                    root.app.nav.include_archived = !root.app.nav.include_archived;
                    let inc = root.app.nav.include_archived;
                    adapter::dispatch(root, Command::LoadProjects { include_archived: inc });
                    adapter::dispatch(
                        root,
                        Command::LoadChats {
                            project_id: root.app.nav.project_id.clone(),
                            include_archived: inc,
                        },
                    );
                },
            )
            .key("scope-archived")
            .h(22.0)
            .px(tokens::S2),
        )
}

fn projects(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("projects")
        .w_full()
        .gap(2.0)
        .child(widgets::caption("项目"))
        .child(scope_bar(root));

    for project in root.app.visible_projects() {
        let selected = root.app.nav.project_id.as_deref() == Some(project.id.as_str());
        let menu_open = root.ui.sidebar_menu_project.as_deref() == Some(project.id.as_str());
        let id = project.id.clone();
        let menu_id = project.id.clone();
        let name_for_edit = project.name.clone();
        let mut label = project.name.clone();
        if project.archived {
            label.push_str("（归档）");
        }
        list = list.child(
            row()
                .key(format!("project-{id}"))
                .w_full()
                .h(28.0)
                .px(tokens::S2)
                .gap(tokens::S1)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if selected {
                    t.accent_soft
                } else {
                    rune::Color::TRANSPARENT
                })
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .motion(motion::indicator())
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
                .child(
                    el().role("button")
                        .label("项目操作")
                        .focusable(true)
                        .w(20.0)
                        .h(20.0)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .child(text("⋯").font(tokens::caption()).color(t.text_tertiary))
                        .on_press(move |root: &mut Root| {
                            if root.ui.sidebar_menu_project.as_deref() == Some(menu_id.as_str()) {
                                root.ui.sidebar_menu_project = None;
                                root.ui.sidebar_confirm_delete = None;
                            } else {
                                root.ui.sidebar_menu_project = Some(menu_id.clone());
                                root.ui.sidebar_menu_chat = None;
                                root.ui.sidebar_confirm_delete = None;
                                root.ui.sidebar_rename_draft = TextEdit::new(name_for_edit.clone());
                            }
                        }),
                )
                .on_press(move |root: &mut Root| {
                    adapter::select_project(root, id.clone());
                }),
        );

        if menu_open {
            list = list.child(project_menu(root, project));
        }
    }

    let pending = root.app.create_project_busy();
    let mut create_box = col().key("new-project-box").w_full().gap(tokens::S1);
    create_box = create_box.child(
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
                    .min_w(0.0)
                    .on_edit(|root: &mut Root| &mut root.ui.new_project_name)
                    .on_submit(|root: &mut Root, _| create_project(root)),
            )
            .child(
                el().role("button")
                    .label("新建项目选项")
                    .expanded(root.ui.new_project_options_open)
                    .focusable(true)
                    .w(24.0)
                    .h(26.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .fill(if root.ui.new_project_options_open {
                        t.accent_soft
                    } else {
                        t.card
                    })
                    .press(t.press_overlay)
                    .child(text("⚙").font(tokens::caption()).color(t.text_secondary))
                    .on_press(|root: &mut Root| {
                        root.ui.new_project_options_open = !root.ui.new_project_options_open;
                    }),
            )
            .child(
                el().role("button")
                    .label("创建项目")
                    .focusable(true)
                    .disabled(pending)
                    .w(26.0)
                    .h(26.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .fill(t.accent_soft)
                    .press(t.press_overlay)
                    .press_scale(motion::PRESS_SCALE)
                    .child(text(if pending { "…" } else { "+" }).font(tokens::body()).color(t.text))
                    .on_press(|root: &mut Root| create_project(root)),
            ),
    );
    if root.ui.new_project_options_open {
        let perm_label = match root.ui.new_project_permission {
            PermissionTier::ReadOnly => "权限：只读",
            PermissionTier::Restricted => "权限：受限",
            PermissionTier::FullAccess => "权限：完全访问",
        };
        create_box = create_box.child(
            col()
                .key("new-project-options")
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S1)
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .border(1.0, t.separator)
                .child(
                    text_input(&root.ui.new_project_workspace, tokens::caption())
                        .key("new-project-workspace")
                        .label("工作区路径")
                        .placeholder("工作区路径（可选）", t.text_tertiary)
                        .color(t.text)
                        .h(24.0)
                        .px(tokens::S1)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .w_full()
                        .on_edit(|root: &mut Root| &mut root.ui.new_project_workspace),
                )
                .child(
                    widgets::chip(perm_label, false, |root: &mut Root| {
                        root.ui.new_project_permission = match root.ui.new_project_permission {
                            PermissionTier::ReadOnly => PermissionTier::Restricted,
                            PermissionTier::Restricted => PermissionTier::FullAccess,
                            PermissionTier::FullAccess => PermissionTier::ReadOnly,
                        };
                    })
                    .h(22.0),
                ),
        );
    }
    list.child(create_box)
}

fn project_menu(root: &Root, project: &crate::api::dto::Project) -> El {
    let t = tokens::tokens();
    let pid = project.id.clone();
    let pin_id = project.id.clone();
    let arch_id = project.id.clone();
    let del_id = project.id.clone();
    let pinned = project.pinned;
    let archived = project.archived;
    let confirm_key = format!("project:{pid}");
    let confirming = root.ui.sidebar_confirm_delete.as_deref() == Some(confirm_key.as_str());
    motion::accordion_body(
        col()
            .key(format!("project-menu-{pid}"))
            .w_full()
            .padding(tokens::S2)
            .gap(tokens::S1)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                row()
                    .gap(tokens::S1)
                    .items_center()
                    .child(
                        text_input(&root.ui.sidebar_rename_draft, tokens::caption())
                            .label("重命名项目")
                            .color(t.text)
                            .h(22.0)
                            .px(tokens::S1)
                            .radius(tokens::RADIUS_SM)
                            .fill(t.bg)
                            .grow(1.0)
                            .min_w(0.0)
                            .on_edit(|root: &mut Root| &mut root.ui.sidebar_rename_draft)
                            .on_submit({
                                let pid = pid.clone();
                                move |root: &mut Root, _| submit_rename_project(root, &pid)
                            }),
                    )
                    .child(mini_btn("改名", {
                        let pid = pid.clone();
                        move |root| submit_rename_project(root, &pid)
                    })),
            )
            .child(
                row()
                    .gap(tokens::S1)
                    .flex_wrap()
                    .child(mini_btn(if pinned { "取消置顶" } else { "置顶" }, move |root| {
                        root.ui.sidebar_menu_project = None;
                        adapter::dispatch(
                            root,
                            Command::UpdateProject {
                                project_id: pin_id.clone(),
                                req: UpdateProject {
                                    pinned: Some(!pinned),
                                    ..Default::default()
                                },
                            },
                        );
                    }))
                    .child(mini_btn(if archived { "恢复" } else { "归档" }, move |root| {
                        root.ui.sidebar_menu_project = None;
                        adapter::dispatch(
                            root,
                            Command::UpdateProject {
                                project_id: arch_id.clone(),
                                req: UpdateProject {
                                    archived: Some(!archived),
                                    ..Default::default()
                                },
                            },
                        );
                    }))
                    .child(if confirming {
                        row()
                            .gap(tokens::S1)
                            .child(mini_btn("确认删除", move |root| {
                                root.ui.sidebar_menu_project = None;
                                root.ui.sidebar_confirm_delete = None;
                                adapter::dispatch(
                                    root,
                                    Command::DeleteProject {
                                        project_id: del_id.clone(),
                                    },
                                );
                            }))
                            .child(mini_btn("取消", |root| {
                                root.ui.sidebar_confirm_delete = None;
                            }))
                    } else {
                        mini_btn("删除", move |root| {
                            root.ui.sidebar_confirm_delete = Some(confirm_key.clone());
                        })
                    }),
            ),
    )
}

fn submit_rename_project(root: &mut Root, pid: &str) {
    if root.ui.sidebar_rename_draft.is_composing() {
        return;
    }
    let name = root.ui.sidebar_rename_draft.text.trim().to_owned();
    if name.is_empty() {
        root.app.toast(ToastKind::Warning, "项目名称不能为空");
        return;
    }
    root.ui.sidebar_menu_project = None;
    adapter::dispatch(
        root,
        Command::UpdateProject {
            project_id: pid.to_owned(),
            req: UpdateProject {
                name: Some(name),
                ..Default::default()
            },
        },
    );
}

fn create_project(root: &mut Root) {
    if root.app.create_project_busy() || root.ui.new_project_name.is_composing() {
        return;
    }
    let name = root.ui.new_project_name.text.trim().to_string();
    if name.is_empty() {
        root.app.toast(ToastKind::Warning, "请输入项目名称");
        return;
    }
    let ws = root.ui.new_project_workspace.text.trim().to_string();
    let workspace_path = (!ws.is_empty()).then_some(ws);
    // Do NOT clear `new_project_name` here: clear only after the daemon confirms
    // creation so a failed request never loses what the user typed.
    let req = CreateProject {
        id: None,
        name,
        description: String::new(),
        workspace_mode: Default::default(),
        workspace_path,
        permission_tier: root.ui.new_project_permission,
        capability_policy: None,
        pinned: false,
    };
    adapter::dispatch(root, Command::CreateProject { req });
}

fn chats(root: &Root, narrow: bool) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("chats")
        .w_full()
        .gap(2.0)
        .child(widgets::caption("会话"));

    let visible = root.app.visible_chats().iter().filter(|chat| {
        if let Some(pid) = &root.app.nav.project_id {
            chat.project_id.as_deref() == Some(pid.as_str())
        } else if root.app.nav.unassigned_only {
            chat.project_id.is_none()
        } else {
            true
        }
    });

    let mut any = false;
    for chat in visible {
        any = true;
        let active = root.app.chat.chat_id.as_deref() == Some(chat.id.as_str());
        let menu_open = root.ui.sidebar_menu_chat.as_deref() == Some(chat.id.as_str());
        let id = chat.id.clone();
        let menu_id = chat.id.clone();
        let raw_title = if chat.title.trim().is_empty() {
            "未命名会话".to_string()
        } else {
            chat.title.clone()
        };
        let mut display_title = raw_title.clone();
        if chat.archived {
            display_title.push_str("（归档）");
        }
        let child_works = root
            .app
            .visible_works()
            .iter()
            .filter(|w| w.parent_chat_id.as_deref() == Some(chat.id.as_str()))
            .count();

        let mut row_el = row()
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
            .press_scale(motion::PRESS_SCALE)
            .motion(motion::indicator())
            .child(
                text(display_title)
                    .font(tokens::body())
                    .color(if active { t.text } else { t.text_secondary })
                    .truncate()
                    .grow(1.0),
            );
        if chat.starred {
            row_el = row_el.child(text("★").font(tokens::caption()).color(t.warn));
        }
        if chat.do_not_remember {
            row_el = row_el.child(text("⊘").font(tokens::caption()).color(t.text_tertiary));
        }
        if chat.pinned {
            row_el = row_el.child(text("📌").font(tokens::caption()));
        }
        if active && child_works > 0 {
            row_el = row_el.child(
                el().role("button")
                    .label(format!("查看 {child_works} 个子 Work"))
                    .focusable(true)
                    .h(18.0)
                    .px(tokens::S1)
                    .center()
                    .radius(tokens::RADIUS_PILL)
                    .fill(t.card)
                    .child(
                        text(format!("W{child_works}"))
                            .font(tokens::tabular(tokens::caption()))
                            .color(t.accent_text),
                    )
                    .on_press(move |root: &mut Root| {
                        root.app.nav.work_scope_project_only = false;
                        root.app.nav.right_tab = RightTab::Work;
                        if narrow {
                            root.ui.right_drawer_open = true;
                        } else {
                            root.app.prefs.right_collapsed = false;
                        }
                        let cmd = root.app.load_works_command();
                        adapter::dispatch(root, cmd);
                    }),
            );
        }
        row_el = row_el
            .child(
                el().role("button")
                    .label("会话操作")
                    .focusable(true)
                    .w(20.0)
                    .h(20.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .press(t.press_overlay)
                    .child(text("⋯").font(tokens::caption()).color(t.text_tertiary))
                    .on_press(move |root: &mut Root| {
                        if root.ui.sidebar_menu_chat.as_deref() == Some(menu_id.as_str()) {
                            root.ui.sidebar_menu_chat = None;
                            root.ui.sidebar_confirm_delete = None;
                        } else {
                            root.ui.sidebar_menu_chat = Some(menu_id.clone());
                            root.ui.sidebar_menu_project = None;
                            root.ui.sidebar_confirm_delete = None;
                            root.ui.sidebar_rename_draft = TextEdit::new(raw_title.clone());
                        }
                    }),
            )
            .on_press(move |root: &mut Root| adapter::select_chat(root, id.clone()));
        list = list.child(row_el);

        if menu_open {
            list = list.child(chat_menu(root, chat));
        }
    }

    if !any {
        list = list.child(widgets::caption("暂无会话"));
    }
    list
}

fn chat_menu(root: &Root, chat: &crate::api::dto::Chat) -> El {
    let t = tokens::tokens();
    let cid = chat.id.clone();
    let pin_id = cid.clone();
    let star_id = cid.clone();
    let lock_id = cid.clone();
    let dnr_id = cid.clone();
    let unbind_id = cid.clone();
    let arch_id = cid.clone();
    let del_id = cid.clone();
    let pinned = chat.pinned;
    let starred = chat.starred;
    let title_locked = chat.title_locked;
    let do_not_remember = chat.do_not_remember;
    let archived = chat.archived;
    let has_project = chat.project_id.is_some();
    let confirm_key = format!("chat:{cid}");
    let confirming = root.ui.sidebar_confirm_delete.as_deref() == Some(confirm_key.as_str());
    let mut actions = row()
        .gap(tokens::S1)
        .flex_wrap()
        .child(mini_btn(if pinned { "取消置顶" } else { "置顶" }, move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: pin_id.clone(),
                    req: UpdateChat {
                        pinned: Some(!pinned),
                        ..Default::default()
                    },
                },
            );
        }))
        .child(mini_btn(if starred { "取消标星" } else { "标星" }, move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: star_id.clone(),
                    req: UpdateChat {
                        starred: Some(!starred),
                        ..Default::default()
                    },
                },
            );
        }))
        .child(mini_btn(if title_locked { "解锁标题" } else { "锁定标题" }, move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: lock_id.clone(),
                    req: UpdateChat {
                        title_locked: Some(!title_locked),
                        ..Default::default()
                    },
                },
            );
        }))
        .child(mini_btn(if do_not_remember { "允许记忆" } else { "不记" }, move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: dnr_id.clone(),
                    req: UpdateChat {
                        do_not_remember: Some(!do_not_remember),
                        ..Default::default()
                    },
                },
            );
        }));
    if has_project {
        actions = actions.child(mini_btn("移出项目", move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: unbind_id.clone(),
                    req: UpdateChat {
                        project_id: Some(None),
                        ..Default::default()
                    },
                },
            );
        }));
    }
    actions = actions
        .child(mini_btn(if archived { "取消归档" } else { "归档" }, move |root| {
            root.ui.sidebar_menu_chat = None;
            adapter::dispatch(
                root,
                Command::UpdateChat {
                    chat_id: arch_id.clone(),
                    req: UpdateChat {
                        archived: Some(!archived),
                        ..Default::default()
                    },
                },
            );
        }))
        .child(if confirming {
            row()
                .gap(tokens::S1)
                .child(mini_btn("确认删除", move |root| {
                    root.ui.sidebar_menu_chat = None;
                    root.ui.sidebar_confirm_delete = None;
                    adapter::dispatch(
                        root,
                        Command::DeleteChat {
                            chat_id: del_id.clone(),
                        },
                    );
                }))
                .child(mini_btn("取消", |root| {
                    root.ui.sidebar_confirm_delete = None;
                }))
        } else {
            mini_btn("删除", move |root| {
                root.ui.sidebar_confirm_delete = Some(confirm_key.clone());
            })
        });
    motion::accordion_body(
        col()
            .key(format!("chat-menu-{cid}"))
            .w_full()
            .padding(tokens::S2)
            .gap(tokens::S1)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                row()
                    .gap(tokens::S1)
                    .items_center()
                    .child(
                        text_input(&root.ui.sidebar_rename_draft, tokens::caption())
                            .label("重命名会话")
                            .color(t.text)
                            .h(22.0)
                            .px(tokens::S1)
                            .radius(tokens::RADIUS_SM)
                            .fill(t.bg)
                            .grow(1.0)
                            .min_w(0.0)
                            .on_edit(|root: &mut Root| &mut root.ui.sidebar_rename_draft)
                            .on_submit({
                                let cid = cid.clone();
                                move |root: &mut Root, _| submit_rename_chat(root, &cid)
                            }),
                    )
                    .child(mini_btn("改名", {
                        let cid = cid.clone();
                        move |root| submit_rename_chat(root, &cid)
                    })),
            )
            .child(actions),
    )
}

fn submit_rename_chat(root: &mut Root, cid: &str) {
    if root.ui.sidebar_rename_draft.is_composing() {
        return;
    }
    let title = root.ui.sidebar_rename_draft.text.trim().to_owned();
    if title.is_empty() {
        root.app.toast(ToastKind::Warning, "会话标题不能为空");
        return;
    }
    root.ui.sidebar_menu_chat = None;
    adapter::dispatch(
        root,
        Command::UpdateChat {
            chat_id: cid.to_owned(),
            req: UpdateChat {
                title: Some(title),
                title_locked: Some(true),
                ..Default::default()
            },
        },
    );
}

fn mini_btn(label: &'static str, on_press: impl Fn(&mut Root) + 'static) -> El {
    let t = tokens::tokens();
    el().role("button")
        .label(label)
        .focusable(true)
        .h(22.0)
        .px(tokens::S1)
        .center()
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(text(label).font(tokens::caption()).color(t.text_secondary))
        .on_press(on_press)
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
                .press_scale(motion::PRESS_SCALE)
                .child(text("?").font(tokens::caption()).color(t.text_secondary))
                .on_press(|root: &mut Root| {
                    root.ui.shortcuts_open = !root.ui.shortcuts_open;
                }),
        )
}
