//! Mutations are scoped to the visible row, the daemon generation and the
//! record version the user actually saw. A stale menu callback cannot confirm a
//! deletion for a different selection, even if an identifier is reused.

use rune::{El, TextEdit, Tx, col, row, text, text_input};

use super::{button, close_actions};
use crate::api::dto::{Chat, Project, ProjectKind, UpdateChat, UpdateProject, WorkRecord};
use crate::app::{Command, ToastKind, state::ChatWrite};
use crate::ui::{Root, adapter, icons, motion, tokens, workdesk};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Project,
    Chat,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::Chat => "会话",
        }
    }

    fn menu<'a>(self, root: &'a Root) -> Option<&'a str> {
        match self {
            Self::Project => root.ui.sidebar_menu_project.as_deref(),
            Self::Chat => root.ui.sidebar_menu_chat.as_deref(),
        }
    }

    fn busy(self, root: &Root, id: &str) -> bool {
        let app = &root.app;
        match self {
            Self::Project => app
                .project_writes
                .get(id)
                .is_some_and(|w| w.daemon.same_daemon(app)),
            Self::Chat => app.tree_write_pending(id) || app.chat_write_busy(id, ChatWrite::Meta),
        }
    }
}

pub(super) fn more(root: &Root, kind: Kind, id: &str, open: bool) -> El {
    let id = id.to_owned();
    let epoch = root.app.conn.daemon_generation;
    let mut control = icons::control("more", &format!("{}操作", kind.label()), true)
        .key(format!("{}-actions-{id}", kind.label()))
        .size(26.0, 26.0)
        .expanded(open)
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if root.app.conn.daemon_generation != epoch {
                return;
            }
            let was_open = kind.menu(root) == Some(id.as_str());
            close_actions(root);
            if was_open {
                return;
            }
            let title = match kind {
                Kind::Project => root
                    .app
                    .visible_projects()
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.name.as_str()),
                Kind::Chat => root
                    .app
                    .visible_chats()
                    .iter()
                    .find(|c| c.id == id)
                    .map(|chat| chat.display_title()),
            };
            let Some(title) = title else { return };
            root.ui.sidebar_rename_draft = TextEdit::new(title.to_owned());
            match kind {
                Kind::Project => root.ui.sidebar_menu_project = Some(id.clone()),
                Kind::Chat => root.ui.sidebar_menu_chat = Some(id.clone()),
            }
            tx.scroll_into_view("sidebar-actions");
        });
    if !open {
        control = control.group_opacity(0.0, 1.0);
    }
    control
}

#[derive(Clone)]
struct Target {
    kind: Kind,
    id: String,
    epoch: u64,
    modified: u64,
}

impl Target {
    fn new(root: &Root, kind: Kind, id: &str, modified: u64) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            epoch: root.app.conn.daemon_generation,
            modified,
        }
    }

    fn validate(&self, root: &mut Root) -> bool {
        self.kind.menu(root) == Some(self.id.as_str()) && self.current(root, None)
    }

    fn current(&self, root: &mut Root, expected_pin: Option<bool>) -> bool {
        if !workdesk::online(root) || self.kind.busy(root, &self.id) {
            return false;
        }
        let nav = &root.app.nav;
        let version = match self.kind {
            Kind::Project => root
                .app
                .visible_projects()
                .iter()
                .find(|p| p.id == self.id && p.project_kind == nav.project_kind()
                    && (nav.include_archived || !p.archived))
                .map(|p| (p.updated_at_ms, p.pinned)),
            Kind::Chat => root
                .app
                .visible_chats()
                .iter()
                .find(|c| c.id == self.id && nav.screen == crate::app::Screen::Chat
                    && super::matches_chat(root, c, ""))
                .map(|c| (c.updated_at_ms, c.pinned)),
        };
        if root.app.conn.daemon_generation != self.epoch || version.is_none_or(|(modified, pinned)|
            modified != self.modified || expected_pin.is_some_and(|value| pinned != value))
        {
            close_actions(root);
            root.app
                .toast(ToastKind::Warning, "内容已更新，请重新操作");
            return false;
        }
        true
    }

    fn confirm_key(&self) -> String {
        let kind = match self.kind {
            Kind::Project => "project",
            Kind::Chat => "chat",
        };
        format!("{kind}:{}:{}:{}", self.epoch, self.modified, self.id)
    }

    fn rename(&self, root: &mut Root) {
        if root.ui.sidebar_rename_draft.is_composing() || !self.validate(root) {
            return;
        }
        let name = root.ui.sidebar_rename_draft.text.trim();
        if name.is_empty() {
            root.app.toast(ToastKind::Warning, "名称不能为空");
            return;
        }
        let cmd = match self.kind {
            Kind::Project => Command::UpdateProject {
                project_id: self.id.clone(),
                req: UpdateProject {
                    name: Some(name.to_owned()),
                    ..Default::default()
                },
            },
            Kind::Chat => Command::UpdateChat {
                chat_id: self.id.clone(),
                req: UpdateChat {
                    title: Some(name.to_owned()),
                    title_locked: Some(true),
                    ..Default::default()
                },
            },
        };
        close_actions(root);
        adapter::dispatch(root, cmd);
    }

    fn delete(&self, root: &mut Root) {
        if !self.validate(root)
            || root.ui.sidebar_confirm_delete.as_deref() != Some(self.confirm_key().as_str())
        {
            return;
        }
        let cmd = match self.kind {
            Kind::Project => Command::DeleteProject {
                project_id: self.id.clone(),
            },
            Kind::Chat => Command::DeleteChat {
                chat_id: self.id.clone(),
            },
        };
        close_actions(root);
        adapter::dispatch(root, cmd);
    }

    fn action(&self, label: &str, command: impl Fn(String) -> Command + 'static) -> El {
        let target = self.clone();
        small(label, false).on_press(move |root: &mut Root| {
            if target.validate(root) {
                close_actions(root);
                adapter::dispatch(root, command(target.id.clone()));
            }
        })
    }
}

fn pin_button(key: String, kind: &str, pinned: bool, enabled: bool) -> El {
    let action = if pinned { "取消置顶" } else { "置顶" };
    let button = icons::control("pin", &format!("{action}{kind}"), enabled)
        .key(key)
        .size(25.0, 25.0)
        .checked(pinned);
    if pinned {
        button.fill(tokens::tokens().accent_soft)
    } else {
        button.group_opacity(0.0, 1.0)
    }
}

pub(super) fn pin(root: &Root, kind: Kind, id: &str, modified: u64, pinned: bool) -> El {
    let prefix = match kind { Kind::Project => "project", Kind::Chat => "chat" };
    let enabled = workdesk::online(root) && !kind.busy(root, id);
    let target = Target::new(root, kind, id, modified);
    pin_button(format!("pin-{prefix}-{id}"), kind.label(), pinned, enabled)
        .on_press(move |root: &mut Root| {
            if !enabled || !target.current(root, Some(pinned)) {
                return;
            }
            let cmd = match kind {
                Kind::Project => Command::UpdateProject {
                    project_id: target.id.clone(),
                    req: UpdateProject { pinned: Some(!pinned), ..Default::default() },
                },
                Kind::Chat => Command::UpdateChat {
                    chat_id: target.id.clone(),
                    req: UpdateChat { pinned: Some(!pinned), ..Default::default() },
                },
            };
            close_actions(root);
            adapter::dispatch(root, cmd);
        })
}

pub(super) fn work_pin(root: &Root, work: &WorkRecord) -> El {
    let id = work.id.clone();
    let epoch = root.app.conn.daemon_generation;
    let pinned = work.pinned;
    let enabled = workdesk::online(root) && !root.app.work_busy(&id);
    pin_button(format!("pin-work-{id}"), "任务", pinned, enabled)
        .on_press(move |root: &mut Root| {
            // Execution can update the timestamp while the pointer is down.
            // Validate identity and placement, independently of live status.
            if enabled && workdesk::online(root) && epoch == root.app.conn.daemon_generation
                && root.app.visible_works().iter().any(|w| w.id == id && w.pinned == pinned
                    && super::matches_work(root, w, ""))
            {
                close_actions(root);
                adapter::dispatch(root, Command::PinWork { work_id: id.clone(), pinned: !pinned });
            }
        })
}

fn small(label: &str, danger: bool) -> El {
    let t = tokens::tokens();
    button(label, false).h(27.0).px(7.0).radius(7.0).child(
        text(label)
            .font(tokens::caption())
            .color(if danger { t.error } else { t.text_secondary }),
    )
}

fn rename(root: &Root, target: &Target) -> El {
    let t = tokens::tokens();
    let label = format!("重命名{}", target.kind.label());
    let enter = target.clone();
    let submit = target.clone();
    row()
        .w_full()
        .items_center()
        .gap(4.0)
        .child(
            text_input(&root.ui.sidebar_rename_draft, tokens::body())
                .single_line()
                .key("sidebar-rename")
                .label(&label)
                .placeholder("输入新名称", t.text_tertiary)
                .h(28.0)
                .px(6.0)
                .min_w(0.0)
                .grow(1.0)
                .radius(7.0)
                .fill(t.sidebar_bg)
                .color(t.text)
                .on_edit(|root: &mut Root| &mut root.ui.sidebar_rename_draft)
                .on_submit(move |root: &mut Root, _| enter.rename(root)),
        )
        .child(
            icons::button("check", &label, move |root| submit.rename(root))
                .key("sidebar-rename-submit"),
        )
}

fn menu(root: &Root, target: Target, actions: El) -> El {
    let t = tokens::tokens();
    let mut panel = col()
        .key("sidebar-actions")
        .w_full()
        .padding(7.0)
        .gap(4.0)
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .on_mount(|_: &mut Root, tx| tx.scroll_into_view("sidebar-actions"));
    if !workdesk::online(root) || target.kind.busy(root, &target.id) {
        let msg = if workdesk::online(root) {
            "正在保存…"
        } else {
            "连接恢复后可编辑"
        };
        return motion::accordion_body(panel.child(super::note(msg)));
    }
    let confirm = target.confirm_key();
    if root.ui.sidebar_confirm_delete.as_deref() == Some(confirm.as_str()) {
        let question = match target.kind {
            Kind::Project => "永久删除这个项目及其项目记忆？",
            Kind::Chat => "永久删除这个会话及其所有分支？",
        };
        panel = panel
            .child(text(question).font(tokens::caption()).color(t.text).wrap())
            .child(
                row()
                    .w_full()
                    .gap(4.0)
                    .child(
                        small("取消", false)
                            .key("sidebar-delete-cancel")
                            .on_press(|root: &mut Root| root.ui.sidebar_confirm_delete = None),
                    )
                    .child(
                        small("确认删除", true)
                            .key("sidebar-delete-confirm")
                            .on_press(move |root: &mut Root| target.delete(root)),
                    ),
            );
    } else {
        panel = panel.child(rename(root, &target)).child(
            actions.child(small("删除", true).key("sidebar-delete").on_press(
                move |root: &mut Root| {
                    if target.validate(root) {
                        root.ui.sidebar_confirm_delete = Some(confirm.clone());
                    }
                },
            )),
        );
    }
    motion::accordion_body(panel)
}

pub(super) fn project_menu(root: &Root, project: &Project) -> El {
    let target = Target::new(root, Kind::Project, &project.id, project.updated_at_ms);
    let edit_id = project.id.clone();
    let pinned = project.pinned;
    let archived = project.archived;
    let actions = row()
        .w_full()
        .gap(2.0)
        .flex_wrap()
        .child(
            small("项目设置", false)
                .key("edit-project-settings")
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    super::project::begin(root, Some(&edit_id), tx);
                }),
        )
        .child(target.action(
            if pinned { "取消置顶" } else { "置顶" },
            move |project_id| Command::UpdateProject {
                project_id,
                req: UpdateProject {
                    pinned: Some(!pinned),
                    ..Default::default()
                },
            },
        ))
        .child(target.action(
            if archived { "恢复" } else { "归档" },
            move |project_id| Command::UpdateProject {
                project_id,
                req: UpdateProject {
                    archived: Some(!archived),
                    ..Default::default()
                },
            },
        ));
    menu(root, target, actions)
}

pub(super) fn chat_menu(root: &Root, chat: &Chat) -> El {
    let target = Target::new(root, Kind::Chat, &chat.id, chat.updated_at_ms);
    let destinations = || {
        root.app.visible_projects().iter().filter(|p| {
            p.project_kind == ProjectKind::Chat
                && !p.archived
                && Some(&p.id) != chat.project_id.as_ref()
        })
    };
    if root.ui.shell.moving_chat && workdesk::online(root) && !target.kind.busy(root, &chat.id) {
        let t = tokens::tokens();
        let mut picker = col()
            .key("sidebar-actions")
            .w_full()
            .padding(6.0)
            .gap(2.0)
            .radius(10.0)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                button("返回会话操作", false)
                    .key("move-chat-back")
                    .child(icons::icon("chevron-left", 13.0, t.text_secondary))
                    .child(text("移到项目").font(tokens::caption()).color(t.text))
                    .on_press(|root: &mut Root| root.ui.shell.moving_chat = false),
            );
        for project in destinations() {
            let destination = project.id.clone();
            let move_target = target.clone();
            picker = picker.child(
                button(&project.name, false)
                    .w_full()
                    .key(format!("move-to-{}", project.id))
                    .help(&project.name)
                    .child(icons::icon("folder", 14.0, t.text_secondary))
                    .child(super::title(&project.name, false))
                    .on_press(move |root: &mut Root| {
                        if !root.ui.shell.moving_chat
                            || !move_target.validate(root)
                            || !root.app.visible_projects().iter().any(|p| {
                                p.id == destination
                                    && p.project_kind == ProjectKind::Chat
                                    && !p.archived
                            })
                        {
                            return;
                        }
                        close_actions(root);
                        adapter::dispatch(
                            root,
                            Command::UpdateChat {
                                chat_id: move_target.id.clone(),
                                req: UpdateChat {
                                    project_id: Some(Some(destination.clone())),
                                    ..Default::default()
                                },
                            },
                        );
                    }),
            );
        }
        return motion::accordion_body(picker);
    }
    let mut actions = row().w_full().gap(2.0).flex_wrap();
    if destinations().next().is_some() {
        let open_target = target.clone();
        actions = actions.child(small("移到项目", false).key("move-chat").on_press(
            move |root: &mut Root| {
                if open_target.validate(root) {
                    root.ui.shell.moving_chat = true;
                }
            },
        ));
    }
    let update = |label: &str, req: UpdateChat| {
        target.action(label, move |chat_id| Command::UpdateChat {
            chat_id,
            req: req.clone(),
        })
    };
    for (label, req) in [
        (
            if chat.pinned {
                "取消置顶"
            } else {
                "置顶"
            },
            UpdateChat {
                pinned: Some(!chat.pinned),
                ..Default::default()
            },
        ),
        (
            if chat.starred {
                "取消标星"
            } else {
                "标星"
            },
            UpdateChat {
                starred: Some(!chat.starred),
                ..Default::default()
            },
        ),
        (
            if chat.title_locked {
                "解锁标题"
            } else {
                "锁定标题"
            },
            UpdateChat {
                title_locked: Some(!chat.title_locked),
                ..Default::default()
            },
        ),
        (
            if chat.do_not_remember {
                "允许记忆"
            } else {
                "不记忆"
            },
            UpdateChat {
                do_not_remember: Some(!chat.do_not_remember),
                ..Default::default()
            },
        ),
        (
            if chat.archived { "恢复" } else { "归档" },
            UpdateChat {
                archived: Some(!chat.archived),
                ..Default::default()
            },
        ),
    ] {
        actions = actions.child(update(label, req));
    }
    if chat.project_id.is_some() {
        actions = actions.child(update(
            "移出项目",
            UpdateChat {
                project_id: Some(None),
                ..Default::default()
            },
        ));
    }
    menu(root, target, actions)
}
