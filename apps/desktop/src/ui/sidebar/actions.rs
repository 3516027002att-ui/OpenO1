//! Mutations are scoped to the visible row, the daemon generation and the
//! record version the user actually saw. A stale menu callback cannot confirm a
//! deletion for a different selection, even if an identifier is reused.

use rune::{El, Key, KeyEvent, Mods, TextEdit, Tx, col, el, row, text, text_input};

use super::{button, close_actions};
use crate::api::dto::{Chat, Project, ProjectKind, UpdateChat, UpdateProject, WorkRecord};
use crate::app::{Command, ToastKind, state::ChatWrite};
use crate::ui::{Root, adapter, chat_window, icons, motion, tokens, widgets, workdesk};

pub(super) const PIN_W: f32 = 25.0;
pub(super) const MORE_W: f32 = 26.0;

#[derive(Clone, Copy, PartialEq, Eq)]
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
    let control = icons::control("more", &format!("{}操作", kind.label()), true)
        .key(format!("{}-actions-{id}", kind.label()))
        .size(MORE_W, MORE_W)
        .expanded(open)
        .has_popup(rune::HasPopup::Menu)
        .on_press(move |root: &mut Root, _tx: &mut Tx| {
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
        });
    if open {
        control.fill(tokens::tokens().accent_soft)
    } else {
        control.group_opacity(0.0, 1.0)
    }
}

/// Renders the currently open Chat or Project `...` menu as a root-level
/// vertical `.modal(true, ...)` popup so sidebar scrolling never clips it.
pub(in crate::ui) fn active_menu(root: &Root) -> Option<El> {
    if let Some(chat_id) = root.ui.sidebar_menu_chat.as_deref()
        && let Some(chat) = root.app.visible_chats().iter().find(|c| c.id == chat_id)
    {
        return Some(chat_menu(root, chat));
    }
    if let Some(project_id) = root.ui.sidebar_menu_project.as_deref()
        && let Some(project) = root
            .app
            .visible_projects()
            .iter()
            .find(|p| p.id == project_id)
    {
        return Some(project_menu(root, project));
    }
    None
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

    fn anchor_key(&self) -> String {
        format!("{}-actions-{}", self.kind.label(), self.id)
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
                .find(|p| {
                    p.id == self.id
                        && p.project_kind == nav.project_kind()
                        && (nav.include_archived || !p.archived)
                })
                .map(|p| (p.updated_at_ms, p.pinned)),
            Kind::Chat => root
                .app
                .visible_chats()
                .iter()
                .find(|c| {
                    c.id == self.id
                        && nav.project_kind() == ProjectKind::Chat
                        && super::matches_chat(root, c, "")
                })
                .map(|c| (c.updated_at_ms, c.pinned)),
        };
        if root.app.conn.daemon_generation != self.epoch
            || version.is_none_or(|(modified, pinned)| {
                modified != self.modified || expected_pin.is_some_and(|value| pinned != value)
            })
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

    fn begin_rename(&self, root: &mut Root, tx: &mut Tx) {
        if !self.validate(root) {
            return;
        }
        let title = match self.kind {
            Kind::Project => root
                .app
                .visible_projects()
                .iter()
                .find(|p| p.id == self.id)
                .map(|p| p.name.as_str()),
            Kind::Chat => root
                .app
                .visible_chats()
                .iter()
                .find(|c| c.id == self.id)
                .map(|c| c.display_title()),
        };
        if let Some(title) = title {
            root.ui.sidebar_rename_draft = TextEdit::new(title.to_owned());
        }
        root.ui.sidebar_renaming = true;
        root.ui.sidebar_confirm_delete = None;
        root.ui.shell.moving_chat = false;
        tx.focus("sidebar-rename", false);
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

    fn toggle_pin(&self, root: &mut Root, pinned: bool) {
        if !self.validate(root) {
            return;
        }
        let cmd = match self.kind {
            Kind::Project => Command::UpdateProject {
                project_id: self.id.clone(),
                req: UpdateProject {
                    pinned: Some(!pinned),
                    ..Default::default()
                },
            },
            Kind::Chat => Command::UpdateChat {
                chat_id: self.id.clone(),
                req: UpdateChat {
                    pinned: Some(!pinned),
                    ..Default::default()
                },
            },
        };
        close_actions(root);
        adapter::dispatch(root, cmd);
    }

    fn toggle_archive(&self, root: &mut Root, archived: bool) {
        if !self.validate(root) {
            return;
        }
        let cmd = match self.kind {
            Kind::Project => Command::UpdateProject {
                project_id: self.id.clone(),
                req: UpdateProject {
                    archived: Some(!archived),
                    ..Default::default()
                },
            },
            Kind::Chat => Command::UpdateChat {
                chat_id: self.id.clone(),
                req: UpdateChat {
                    archived: Some(!archived),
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
}

fn pin_button(key: String, kind: &str, pinned: bool, enabled: bool) -> El {
    let action = if pinned { "取消置顶" } else { "置顶" };
    let button = icons::control("pin", &format!("{action}{kind}"), enabled)
        .key(key)
        .size(PIN_W, PIN_W)
        .checked(pinned);
    if pinned {
        button.fill(tokens::tokens().accent_soft)
    } else {
        button.group_opacity(0.0, 1.0)
    }
}

pub(super) fn pin(root: &Root, kind: Kind, id: &str, modified: u64, pinned: bool) -> El {
    let prefix = match kind {
        Kind::Project => "project",
        Kind::Chat => "chat",
    };
    let enabled = workdesk::online(root) && !kind.busy(root, id);
    let target = Target::new(root, kind, id, modified);
    pin_button(format!("pin-{prefix}-{id}"), kind.label(), pinned, enabled).on_press(
        move |root: &mut Root| {
            if !enabled || !target.current(root, Some(pinned)) {
                return;
            }
            let cmd = match kind {
                Kind::Project => Command::UpdateProject {
                    project_id: target.id.clone(),
                    req: UpdateProject {
                        pinned: Some(!pinned),
                        ..Default::default()
                    },
                },
                Kind::Chat => Command::UpdateChat {
                    chat_id: target.id.clone(),
                    req: UpdateChat {
                        pinned: Some(!pinned),
                        ..Default::default()
                    },
                },
            };
            close_actions(root);
            adapter::dispatch(root, cmd);
        },
    )
}

pub(super) fn work_pin(root: &Root, work: &WorkRecord) -> El {
    let id = work.id.clone();
    let epoch = root.app.conn.daemon_generation;
    let pinned = work.pinned;
    let enabled = workdesk::online(root) && !root.app.work_busy(&id);
    pin_button(format!("pin-work-{id}"), "任务", pinned, enabled).on_press(
        move |root: &mut Root| {
            if enabled
                && workdesk::online(root)
                && epoch == root.app.conn.daemon_generation
                && root.app.visible_works().iter().any(|w| {
                    w.id == id && w.pinned == pinned && super::matches_work(root, w, "")
                })
            {
                close_actions(root);
                adapter::dispatch(
                    root,
                    Command::PinWork {
                        work_id: id.clone(),
                        pinned: !pinned,
                    },
                );
            }
        },
    )
}

fn menu_row(
    icon: &'static str,
    label: &str,
    shortcut: &'static str,
    danger: bool,
    trailing_chevron: bool,
    on_press: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    let t = tokens::tokens();
    let fg = if danger { t.error } else { t.text };
    let icon_color = if danger { t.error } else { t.text_secondary };
    let mut line = row()
        .role("menuitem")
        .label(label)
        .focusable(true)
        .w_full()
        .h(32.0)
        .px(10.0)
        .gap(10.0)
        .radius(8.0)
        .items_center()
        .hover(if danger { t.diff_del_bg } else { t.sidebar_bg })
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(icon, 15.0, icon_color))
        .child(
            text(label)
                .font(tokens::body())
                .color(fg)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if !shortcut.is_empty() {
        line = line.child(
            text(shortcut)
                .font(tokens::caption())
                .color(t.text_tertiary),
        );
    } else if trailing_chevron {
        line = line.child(icons::icon("chevron-right", 14.0, t.text_tertiary));
    }
    line.on_press(on_press)
}

fn popup_shell(target: &Target, content: El, on_key: impl Fn(&mut Root, &KeyEvent, &mut Tx) -> bool + 'static) -> El {
    let t = tokens::tokens();
    let anchor = target.anchor_key();
    let mut panel = col()
        .key("sidebar-actions")
        .role("menu")
        .label(format!("{}操作", target.kind.label()))
        .w(224.0)
        .padding(6.0)
        .gap(1.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .anchored_fit(&anchor, rune::Side::Bottom, rune::Align::Start, 4.0)
        .focus_return(&anchor)
        .on_key(on_key)
        .child(content)
        .modal(true, close_actions);
    if !tokens::display_preferences().reduced_transparency() {
        panel = panel.shadow(5.0, 20.0, t.text.alpha(0.10));
    }
    motion::popover(panel)
}

fn rename_body(root: &Root, target: &Target) -> El {
    let t = tokens::tokens();
    let label = format!("重命名{}", target.kind.label());
    let enter = target.clone();
    let submit = target.clone();
    col()
        .w_full()
        .padding(4.0)
        .gap(8.0)
        .child(
            text_input(&root.ui.sidebar_rename_draft, tokens::body())
                .single_line()
                .key("sidebar-rename")
                .label(&label)
                .placeholder("输入新名称", t.text_tertiary)
                .w_full()
                .h(32.0)
                .px(8.0)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .border(1.0, t.accent.alpha(0.45))
                .color(t.text)
                .on_mount(|_: &mut Root, tx| tx.focus("sidebar-rename", false))
                .on_edit(|root: &mut Root| &mut root.ui.sidebar_rename_draft)
                .on_submit(move |root: &mut Root, _| enter.rename(root)),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(el().grow(1.0))
                .child(
                    widgets::button("取消", widgets::Tone::Ghost, |r| {
                        r.ui.sidebar_renaming = false;
                    })
                    .h(28.0),
                )
                .child(
                    widgets::button("保存", widgets::Tone::Primary, move |r| submit.rename(r))
                        .key("sidebar-rename-submit")
                        .h(28.0),
                ),
        )
}

fn delete_confirm_body(target: Target) -> El {
    let t = tokens::tokens();
    let question = match target.kind {
        Kind::Project => "永久删除这个项目及其项目记忆？",
        Kind::Chat => "永久删除这个会话及其所有分支？",
    };
    col()
        .w_full()
        .padding(6.0)
        .gap(10.0)
        .child(text(question).font(tokens::caption()).color(t.text).wrap())
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(el().grow(1.0))
                .child(
                    widgets::button("取消", widgets::Tone::Ghost, |r| {
                        r.ui.sidebar_confirm_delete = None;
                    })
                    .key("sidebar-delete-cancel")
                    .h(28.0),
                )
                .child(
                    widgets::button("确认删除", widgets::Tone::Danger, move |r| {
                        target.delete(r);
                    })
                    .key("sidebar-delete-confirm")
                    .h(28.0),
                ),
        )
}

fn menu_shortcut(
    root: &mut Root,
    event: &KeyEvent,
    tx: &mut Tx,
    target: &Target,
    pinned: bool,
    archived: bool,
    allow_new_window: bool,
) -> bool {
    if event.mods != Mods::NONE
        || root.ui.sidebar_renaming
        || root.ui.sidebar_confirm_delete.is_some()
        || root.ui.shell.moving_chat
        || root.ui.sidebar_rename_draft.is_composing()
    {
        return false;
    }
    let Key::Text(ref ch) = event.key else {
        return false;
    };
    match ch.to_ascii_lowercase().as_str() {
        "p" => {
            target.toggle_pin(root, pinned);
            true
        }
        "r" => {
            target.begin_rename(root, tx);
            true
        }
        "a" => {
            target.toggle_archive(root, archived);
            true
        }
        "w" if allow_new_window => {
            if target.validate(root) {
                let id = target.id.clone();
                close_actions(root);
                chat_window::open(root, id, tx);
            }
            true
        }
        _ => false,
    }
}

fn project_menu(root: &Root, project: &Project) -> El {
    let target = Target::new(root, Kind::Project, &project.id, project.updated_at_ms);
    let pinned = project.pinned;
    let archived = project.archived;
    let key_target = target.clone();
    let on_key = move |root: &mut Root, event: &KeyEvent, tx: &mut Tx| {
        menu_shortcut(root, event, tx, &key_target, pinned, archived, false)
    };

    if !workdesk::online(root) || target.kind.busy(root, &target.id) {
        let msg = if workdesk::online(root) {
            "正在保存…"
        } else {
            "连接恢复后可编辑"
        };
        return popup_shell(&target, super::note(msg), on_key);
    }

    let confirm = target.confirm_key();
    let body = if root.ui.sidebar_confirm_delete.as_deref() == Some(confirm.as_str()) {
        delete_confirm_body(target.clone())
    } else if root.ui.sidebar_renaming {
        rename_body(root, &target)
    } else {
        let t_pin = target.clone();
        let t_rename = target.clone();
        let t_arch = target.clone();
        let t_del = target.clone();
        let edit_id = project.id.clone();
        col()
            .w_full()
            .gap(1.0)
            .child(
                menu_row(
                    "pin",
                    if pinned { "取消置顶" } else { "置顶" },
                    "P",
                    false,
                    false,
                    move |r, _| t_pin.toggle_pin(r, pinned),
                )
                .key("sidebar-pin"),
            )
            .child(
                menu_row("pencil", "重命名", "R", false, false, move |r, tx| {
                    t_rename.begin_rename(r, tx);
                })
                .key("sidebar-rename-action"),
            )
            .child(
                menu_row("settings", "项目设置", "", false, false, move |r, tx| {
                    super::project::begin(r, Some(&edit_id), tx);
                })
                .key("edit-project-settings"),
            )
            .child(widgets::divider())
            .child(
                menu_row(
                    "archive",
                    if archived { "恢复" } else { "归档" },
                    "A",
                    false,
                    false,
                    move |r, _| t_arch.toggle_archive(r, archived),
                )
                .key("sidebar-archive"),
            )
            .child(
                menu_row("trash", "删除", "", true, false, move |r, _| {
                    if t_del.validate(r) {
                        r.ui.sidebar_confirm_delete = Some(confirm.clone());
                    }
                })
                .key("sidebar-delete"),
            )
    };
    popup_shell(&target, body, on_key)
}

fn chat_menu(root: &Root, chat: &Chat) -> El {
    let target = Target::new(root, Kind::Chat, &chat.id, chat.updated_at_ms);
    let pinned = chat.pinned;
    let archived = chat.archived;
    let key_target = target.clone();
    let on_key = move |root: &mut Root, event: &KeyEvent, tx: &mut Tx| {
        menu_shortcut(root, event, tx, &key_target, pinned, archived, true)
    };

    if !workdesk::online(root) || target.kind.busy(root, &chat.id) {
        let msg = if workdesk::online(root) {
            "正在保存…"
        } else {
            "连接恢复后可编辑"
        };
        return popup_shell(&target, super::note(msg), on_key);
    }

    let confirm = target.confirm_key();
    if root.ui.sidebar_confirm_delete.as_deref() == Some(confirm.as_str()) {
        return popup_shell(&target, delete_confirm_body(target.clone()), on_key);
    }
    if root.ui.sidebar_renaming {
        return popup_shell(&target, rename_body(root, &target), on_key);
    }

    let destinations: Vec<_> = root
        .app
        .visible_projects()
        .iter()
        .filter(|p| {
            p.project_kind == ProjectKind::Chat
                && !p.archived
                && Some(&p.id) != chat.project_id.as_ref()
        })
        .collect();
    if root.ui.shell.moving_chat {
        let t = tokens::tokens();
        let mut picker = col()
            .w_full()
            .gap(1.0)
            .child(
                button("返回会话操作", false)
                    .key("move-chat-back")
                    .w_full()
                    .child(icons::icon("chevron-left", 13.0, t.text_secondary))
                    .child(text("移至项目").font(tokens::caption()).color(t.text))
                    .on_press(|r: &mut Root| r.ui.shell.moving_chat = false),
            )
            .child(widgets::divider());
        if chat.project_id.is_some() {
            let remove_target = target.clone();
            picker = picker.child(
                menu_row("x", "移出项目", "", false, false, move |r, _| {
                    if remove_target.validate(r) {
                        close_actions(r);
                        adapter::dispatch(
                            r,
                            Command::UpdateChat {
                                chat_id: remove_target.id.clone(),
                                req: UpdateChat {
                                    project_id: Some(None),
                                    ..Default::default()
                                },
                            },
                        );
                    }
                })
                .key("move-chat-remove"),
            );
        }
        for project in destinations {
            let destination = project.id.clone();
            let move_target = target.clone();
            picker = picker.child(
                menu_row("folder", &project.name, "", false, false, move |r, _| {
                    if !r.ui.shell.moving_chat
                        || !move_target.validate(r)
                        || !r.app.visible_projects().iter().any(|p| {
                            p.id == destination
                                && p.project_kind == ProjectKind::Chat
                                && !p.archived
                        })
                    {
                        return;
                    }
                    close_actions(r);
                    adapter::dispatch(
                        r,
                        Command::UpdateChat {
                            chat_id: move_target.id.clone(),
                            req: UpdateChat {
                                project_id: Some(Some(destination.clone())),
                                ..Default::default()
                            },
                        },
                    );
                })
                .key(format!("move-to-{}", project.id)),
            );
        }
        return popup_shell(&target, picker, on_key);
    }

    let can_move = !chat.temporary && (!destinations.is_empty() || chat.project_id.is_some());
    let t_pin = target.clone();
    let t_rename = target.clone();
    let t_star = target.clone();
    let t_lock = target.clone();
    let t_move = target.clone();
    let t_dnr = target.clone();
    let t_fork = target.clone();
    let t_win = target.clone();
    let t_arch = target.clone();
    let t_del = target.clone();
    let starred = chat.starred;
    let locked = chat.title_locked;
    let dnr = chat.do_not_remember;

    let mut body = col()
        .w_full()
        .gap(1.0)
        .child(
            menu_row(
                "pin",
                if pinned { "取消置顶" } else { "置顶" },
                "P",
                false,
                false,
                move |r, _| t_pin.toggle_pin(r, pinned),
            )
            .key("sidebar-pin"),
        )
        .child(
            menu_row("pencil", "重命名", "R", false, false, move |r, tx| {
                t_rename.begin_rename(r, tx);
            })
            .key("sidebar-rename-action"),
        )
        .child(
            menu_row(
                "star",
                if starred { "取消标星" } else { "标星" },
                "",
                false,
                false,
                move |r, _| {
                    if t_star.validate(r) {
                        close_actions(r);
                        adapter::dispatch(
                            r,
                            Command::UpdateChat {
                                chat_id: t_star.id.clone(),
                                req: UpdateChat {
                                    starred: Some(!starred),
                                    ..Default::default()
                                },
                            },
                        );
                    }
                },
            )
            .key("sidebar-star"),
        )
        .child(
            menu_row(
                "lock",
                if locked { "解锁标题" } else { "锁定标题" },
                "",
                false,
                false,
                move |r, _| {
                    if t_lock.validate(r) {
                        close_actions(r);
                        adapter::dispatch(
                            r,
                            Command::UpdateChat {
                                chat_id: t_lock.id.clone(),
                                req: UpdateChat {
                                    title_locked: Some(!locked),
                                    ..Default::default()
                                },
                            },
                        );
                    }
                },
            )
            .key("sidebar-lock-title"),
        );

    if can_move || !chat.temporary {
        body = body.child(widgets::divider());
    }

    if can_move {
        body = body.child(
            menu_row("folder", "移至项目", "", false, true, move |r, _| {
                if t_move.validate(r) {
                    r.ui.shell.moving_chat = true;
                }
            })
            .key("move-chat"),
        );
    }

    if !chat.temporary {
        body = body.child(
            menu_row(
                "eye-off",
                if dnr { "允许记忆" } else { "不记忆" },
                "",
                false,
                false,
                move |r, _| {
                    if t_dnr.validate(r) {
                        close_actions(r);
                        adapter::dispatch(
                            r,
                            Command::UpdateChat {
                                chat_id: t_dnr.id.clone(),
                                req: UpdateChat {
                                    do_not_remember: Some(!dnr),
                                    ..Default::default()
                                },
                            },
                        );
                    }
                },
            )
            .key("sidebar-do-not-remember"),
        );
    }

    body = body
        .child(widgets::divider())
        .child(
            menu_row("branch", "分叉", "", false, false, move |r, _| {
                if t_fork.validate(r) {
                    let id = t_fork.id.clone();
                    close_actions(r);
                    adapter::dispatch(r, Command::ForkChat { chat_id: id });
                }
            })
            .key("sidebar-fork"),
        )
        .child(
            menu_row(
                "external-link",
                "在新窗口中打开",
                "W",
                false,
                false,
                move |r, tx| {
                    if t_win.validate(r) {
                        let id = t_win.id.clone();
                        close_actions(r);
                        chat_window::open(r, id, tx);
                    }
                },
            )
            .key("sidebar-open-window"),
        )
        .child(widgets::divider())
        .child(
            menu_row(
                "archive",
                if archived { "恢复" } else { "归档" },
                "A",
                false,
                false,
                move |r, _| t_arch.toggle_archive(r, archived),
            )
            .key("sidebar-archive"),
        )
        .child(
            menu_row("trash", "删除", "", true, false, move |r, _| {
                if t_del.validate(r) {
                    r.ui.sidebar_confirm_delete = Some(confirm.clone());
                }
            })
            .key("sidebar-delete"),
        );

    popup_shell(&target, body, on_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{ConnPhase, Screen};

    #[test]
    fn sidebar_chat_actions_follow_visible_scope_and_reject_stale_writes() {
        let mut root = Root::new();
        crate::ui::scenes::shell(&mut root);
        root.app.chats = root.app.preview.take().unwrap().chats;
        root.app.nav.project_id = root.app.chats[1].project_id.clone();
        root.app.nav.unassigned_only = false;
        root.app.client = Some(crate::api::Client::new(
            "http://localhost".into(),
            "fixture".into(),
        ));
        root.app.conn.phase = ConnPhase::Ready;
        let chat = &root.app.chats[1];
        let target = Target::new(&root, Kind::Chat, &chat.id, chat.updated_at_ms);
        root.ui.sidebar_menu_chat = Some(chat.id.clone());
        for screen in [Screen::Chat, Screen::Library, Screen::Settings] {
            root.app.nav.screen = screen;
            for pinned in [false, true] {
                root.app.chats[1].pinned = pinned;
                assert!(
                    target.current(&mut root, Some(pinned)),
                    "{screen:?} pinned {pinned}"
                );
                assert!(target.validate(&mut root));
            }
        }
        for write in [ChatWrite::Tree, ChatWrite::Meta] {
            let key = (target.id.clone(), write);
            let pending = root.app.begin_chat_write(&key).unwrap();
            assert!(!target.current(&mut root, Some(true)));
            assert!(root.app.finish_chat_write(&key, pending.operation));
        }
        assert!(root.app.toasts.is_empty());
        assert!(!target.current(&mut root, Some(false)));
        root.app.nav.screen = Screen::Work;
        assert!(!target.current(&mut root, None));
        root.app.nav.screen = Screen::Settings;
        root.app.nav.project_id = Some("another".into());
        assert!(!target.current(&mut root, None));
        root.app.nav.project_id = root.app.chats[1].project_id.clone();
        root.app.chats[1].archived = true;
        assert!(!target.current(&mut root, None));
        root.app.chats[1].archived = false;
        root.app.chats[1].updated_at_ms += 1;
        assert!(!target.current(&mut root, None));
        root.app.chats[1].updated_at_ms -= 1;
        root.app.conn.daemon_generation += 1;
        assert!(!target.current(&mut root, None));
    }
}
