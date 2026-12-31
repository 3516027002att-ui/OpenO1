//! A project can be edited without leaving the active conversation.
use crate::api::dto::{
    ChatProjectMemory, CreateProject, PermissionTier, ProjectKind, UpdateProject, WorkspaceMode,
};
use crate::app::{Command, ToastKind};
use crate::ui::{Root, adapter, icons, motion, tokens, widgets, workdesk};
use rune::{El, TextEdit, Tx, col, el, row, text, text_input};

#[derive(Default)]
pub(in crate::ui) struct ProjectEditor {
    pub id: Option<String>,
    pub kind: ProjectKind,
    pub generation: u64,
    pub epoch: u64,
    pub modified: u64,
    pub permission_edited: bool,
    pub loading: bool,
    pub confirm: Option<String>,
    pub memories: Vec<ChatProjectMemory>,
    pub error: Option<String>,
}

impl ProjectEditor {
    pub(in crate::ui) fn initial_permission(&self, preferred: PermissionTier) -> PermissionTier {
        match self.kind {
            ProjectKind::Chat => PermissionTier::Restricted,
            ProjectKind::Work => preferred,
        }
    }
}

pub(super) fn begin(root: &mut Root, id: Option<&str>, tx: &mut Tx) {
    let kind = root.app.nav.project_kind();
    let ui = &mut root.ui;
    let same = ui.project_editor.id.as_deref() == id
        && ui.project_editor.kind == kind
        && root.app.conn.daemon_generation == ui.project_editor.epoch;
    let mut editor = ProjectEditor {
        kind,
        id: id.map(str::to_owned),
        epoch: root.app.conn.daemon_generation,
        generation: ui.project_editor.generation.wrapping_add(1),
        ..Default::default()
    };
    if let Some(id) = id {
        let Some(p) = root
            .app
            .visible_projects()
            .iter()
            .find(|p| p.id == id && p.project_kind == kind)
        else {
            return;
        };
        ui.new_project_name = TextEdit::new(p.name.clone());
        ui.new_project_workspace = TextEdit::new(p.workspace_path.clone().unwrap_or_default());
        ui.new_project_instructions = TextEdit::new(p.instructions.clone());
        ui.new_project_permission = p.permission_tier;
        editor.modified = p.updated_at_ms;
    } else if !same {
        ui.new_project_name = TextEdit::new("");
        ui.new_project_workspace = TextEdit::new("");
        ui.new_project_instructions = TextEdit::new("");
    }
    if id.is_none() {
        editor.permission_edited = same && ui.project_editor.permission_edited;
        if !editor.permission_edited {
            ui.new_project_permission = editor.initial_permission(root.app.prefs.display.work_permission());
        }
    }
    ui.project_editor = editor;
    ui.shell.project_form = true;
    ui.shell.projects_folded = false;
    ui.shell.searching = false;
    super::close_actions(root);
    if kind == ProjectKind::Chat
        && let Some(id) = id
    {
        adapter::project_memory(root, id.to_owned(), None);
    }
    tx.focus("new-project-name", false);
}

fn busy(root: &Root) -> bool {
    root.app.create_project_busy()
        || root
            .ui
            .project_editor
            .id
            .as_ref()
            .is_some_and(|id| root.app.project_writes.contains_key(id))
}

fn close(root: &mut Root) {
    root.ui.shell.project_form = false;
}

/// Derive the suggestion from the current path. Browsing a second time or
/// pasting a path should not leave the previous folder's name in the draft.
fn project_name(root: &Root) -> &str {
    let ui = &root.ui;
    let name = ui.new_project_name.text.trim();
    if !name.is_empty()
        || ui.project_editor.id.is_some()
        || ui.project_editor.kind != ProjectKind::Work
    {
        return name;
    }
    std::path::Path::new(ui.new_project_workspace.text.trim())
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .unwrap_or_default()
}

/// New projects bind a folder. A pre-existing managed or directory-free
/// project can be renamed or have its permissions edited without rebinding it.
fn workspace_valid(root: &Root) -> bool {
    let ui = &root.ui;
    if ui.project_editor.kind != ProjectKind::Work {
        return true;
    }
    let path = ui.new_project_workspace.text.trim();
    let existing = ui.project_editor.id.as_ref().and_then(|id| {
        root.app
            .visible_projects()
            .iter()
            .find(|p| p.id == *id && p.project_kind == ProjectKind::Work)
    });
    if path.is_empty() {
        return existing.is_some_and(|p| {
            p.workspace_mode != WorkspaceMode::BoundLocalDir
                && p.workspace_path
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty())
        });
    }
    std::path::Path::new(path).is_absolute()
}

pub(in crate::ui) fn form(root: &Root, width: f32, height: f32) -> El {
    let ui = &root.ui;
    let editor = &ui.project_editor;
    let editing = editor.id.is_some();
    let work = editor.kind == ProjectKind::Work;
    let pending = busy(root);
    let title = match (work, editing) {
        (false, false) => "新建 Chat 项目",
        (false, true) => "Chat 项目设置",
        (true, false) => "新建 Work 项目",
        (true, true) => "Work 项目设置",
    };
    let t = tokens::tokens();
    let w = (width - 40.0).clamp(280.0, 520.0);
    let h = (height - tokens::CHROME_H - 40.0).min(if work {
        450.0
    } else if editing {
        590.0
    } else {
        386.0
    });
    let name = project_name(root);
    let valid = workdesk::online(root)
        && !pending
        && !name.is_empty()
        && workspace_valid(root)
        && editor.epoch == root.app.conn.daemon_generation;
    let mut body = col()
        .key("project-settings-body")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .gap(9.0)
        .child(widgets::caption("项目名称"))
        .child(
            text_input(&ui.new_project_name, tokens::body())
                .single_line()
                .key("new-project-name")
                .label("项目名称")
                .placeholder(
                    match (work && !editing, name.is_empty()) {
                        (true, false) => name,
                        (true, true) => "默认使用文件夹名",
                        _ => "给项目起个名字",
                    },
                    t.text_tertiary,
                )
                .w_full()
                .h(36.0)
                .px(10.0)
                .fill(t.sidebar_bg)
                .radius(tokens::RADIUS_SM)
                .color(t.text)
                .disabled(pending)
                .on_edit(|root: &mut Root| &mut root.ui.new_project_name)
                .on_mount(|_: &mut Root, tx| tx.focus("new-project-name", false))
                .on_submit(|root: &mut Root, _| submit(root)),
        );
    if work {
        body = body.child(workspace(root, pending));
    } else {
        body = body.child(widgets::caption("项目指令")).child(
            text_input(&ui.new_project_instructions, tokens::body())
                .key("project-instructions")
                .label("项目指令")
                .return_inserts_newline(true)
                .placeholder("只在本项目中使用的背景、要求和回答偏好", t.text_tertiary)
                .w_full()
                .h(120.0)
                .padding(10.0)
                .fill(t.sidebar_bg)
                .radius(tokens::RADIUS_SM)
                .color(t.text)
                .disabled(pending)
                .on_edit(|root: &mut Root| &mut root.ui.new_project_instructions),
        );
        if let Some(id) = editor.id.as_deref() {
            body = body.child(memories(root, id));
        }
    }
    let mut footer = row().w_full().items_center().gap(8.0);
    if !workdesk::online(root) {
        footer = footer.child(widgets::caption("连接恢复后可保存"));
    }
    let panel = col()
        .key("new-project-box")
        .role("dialog")
        .label(title)
        .size(w, h)
        .pin(
            Some((width - w) * 0.5),
            Some((height - h + tokens::CHROME_H) * 0.5),
            None,
            None,
        )
        .hit()
        .raise()
        .padding(22.0)
        .gap(15.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .radius(19.0)
        .child(
            row()
                .w_full()
                .items_center()
                .child(widgets::section_title(title))
                .child(el().grow(1.0))
                .child(icons::button("x", "关闭项目设置", close).key("new-project-close")),
        )
        .child(body)
        .child(
            footer
                .child(el().grow(1.0))
                .child(widgets::button("取消", widgets::Tone::Ghost, close))
                .child(
                    widgets::button(
                        if pending {
                            "保存中…"
                        } else if editing {
                            "保存"
                        } else {
                            "创建"
                        },
                        widgets::Tone::Primary,
                        submit,
                    )
                    .key("new-project-submit")
                    .disabled(!valid)
                    .opacity(if valid { 1.0 } else { 0.45 }),
                ),
        )
        .modal(true, close);
    motion::popover(panel)
}

fn workspace(root: &Root, pending: bool) -> El {
    use PermissionTier::*;
    let ui = &root.ui;
    let t = tokens::tokens();
    let generation = ui.project_editor.generation;
    let mode = ui.project_editor.id.as_ref().and_then(|id| {
        root.app
            .visible_projects()
            .iter()
            .find(|p| &p.id == id)
            .map(|p| p.workspace_mode)
    });
    let placeholder = match mode {
        Some(WorkspaceMode::ManagedSandbox) => "使用托管工作目录",
        Some(WorkspaceMode::None) => "未绑定文件夹",
        _ => "选择本地文件夹",
    };
    let path = text_input(&ui.new_project_workspace, tokens::body())
        .single_line()
        .key("new-project-workspace")
        .label("项目文件夹")
        .placeholder(placeholder, t.text_tertiary)
        .min_w(0.0)
        .grow(1.0)
        .h(36.0)
        .px(10.0)
        .fill(t.sidebar_bg)
        .radius(tokens::RADIUS_SM)
        .color(t.text)
        .disabled(pending)
        .on_edit(|root: &mut Root| &mut root.ui.new_project_workspace);
    let browse = widgets::button_tx(
        "选择文件夹",
        widgets::Tone::Secondary,
        move |_: &mut Root, tx| {
            tx.open_folder(
                rune::FileDialogOptions {
                    title: "选择 Work 项目文件夹".into(),
                    ..Default::default()
                },
                move |root: &mut Root, result, _| {
                    if !root.ui.shell.project_form
                        || generation != root.ui.project_editor.generation
                        || busy(root)
                    {
                        return;
                    }
                    match result {
                        Ok(Some(path)) => {
                            root.ui.new_project_workspace =
                                TextEdit::new(path.to_string_lossy().into_owned());
                        }
                        Err(_) => root.app.toast(ToastKind::Warning, "无法打开文件夹选择器"),
                        Ok(None) => {}
                    }
                },
            );
        },
    )
    .key("project-browse")
    .disabled(pending);
    let mut choices = row().w_full().gap(5.0).role("radiogroup").label("项目权限");
    for (tier, label) in [
        (ReadOnly, "只读"),
        (Restricted, "项目内修改"),
        (FullAccess, "完全权限"),
    ] {
        let selected = ui.new_project_permission == tier;
        choices = choices.child(
            super::button(label, selected)
                .role("radio")
                .checked(selected)
                .key(format!("permission-{tier:?}"))
                .grow(1.0)
                .center()
                .disabled(pending)
                .child(text(label).font(tokens::body()).color(if selected {
                    t.accent_text
                } else {
                    t.text_secondary
                }))
                .on_press(move |root: &mut Root| {
                    if !busy(root) {
                        root.ui.project_editor.permission_edited = true;
                        root.ui.new_project_permission = tier;
                    }
                }),
        );
    }
    let hint = match ui.new_project_permission {
        ReadOnly => "可查看和检索文件，不能修改文件或运行主机命令。",
        Restricted => "仅可修改项目目录内的文件，不能运行主机命令。",
        FullAccess => "可修改项目外的文件，并可直接运行策略允许的本机命令。请仅用于可信项目。",
    };
    let fields = col()
        .w_full()
        .gap(9.0)
        .child(widgets::caption("工作目录"))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(path)
                .child(browse),
        );
    let empty = ui.new_project_workspace.text.trim().is_empty();
    let note = if !empty && !workspace_valid(root) {
        widgets::caption("请填写绝对路径，或选择本地文件夹。").color(t.warn)
    } else if empty && mode == Some(WorkspaceMode::None) {
        widgets::caption("绑定文件夹后，任务才能读取文件和 AGENTS.md。")
    } else {
        widgets::caption("任务启动和续跑时读取工作目录中的 AGENTS.md。")
    };
    fields
        .child(note.wrap())
        .child(widgets::caption("项目权限"))
        .child(choices)
        .child(
            widgets::caption(hint)
                .wrap()
                .color(if ui.new_project_permission == FullAccess {
                    t.warn
                } else {
                    t.text_secondary
                }),
        )
}

fn memories(root: &Root, id: &str) -> El {
    let editor = &root.ui.project_editor;
    let project_id = id.to_owned();
    let mut body = col()
        .key("project-memories")
        .w_full()
        .gap(8.0)
        .child(widgets::divider())
        .child(
            row()
                .w_full()
                .items_center()
                .child(widgets::section_title("项目记忆"))
                .child(el().grow(1.0))
                .child(
                    icons::button("refresh-cw", "刷新项目记忆", move |root| {
                        adapter::project_memory(root, project_id.clone(), None);
                    })
                    .disabled(editor.loading),
                ),
        );
    if editor.loading {
        return body.child(widgets::caption("正在读取…"));
    }
    if let Some(e) = &editor.error {
        return body.child(widgets::caption(e).wrap());
    }
    if editor.memories.is_empty() {
        return body
            .child(widgets::caption("Dream 整理本项目的对话后，专属记忆会显示在这里。").wrap());
    }
    for m in &editor.memories {
        let project = id.to_owned();
        let mid = m.id.clone();
        let confirming = editor.confirm.as_ref() == Some(&mid);
        let mut entry = col().w_full().gap(4.0);
        if !m.title.trim().is_empty() {
            entry = entry.child(widgets::section_title(&m.title));
        }
        entry = entry.child(
            text(&m.content)
                .font(tokens::body())
                .color(tokens::tokens().text_secondary)
                .wrap_anywhere(),
        );
        let button = widgets::button(
            if confirming { "确认删除" } else { "删除" },
            if confirming {
                widgets::Tone::Danger
            } else {
                widgets::Tone::Ghost
            },
            move |root| {
                if root.ui.project_editor.confirm.as_ref() == Some(&mid) {
                    adapter::project_memory(root, project.clone(), Some(mid.clone()));
                } else {
                    root.ui.project_editor.confirm = Some(mid.clone());
                }
            },
        );
        body = body.child(
            row()
                .key(format!("pm-{}", m.id))
                .w_full()
                .gap(6.0)
                .child(entry.grow(1.0).min_w(0.0))
                .child(button),
        );
    }
    body
}

fn submit(root: &mut Root) {
    let ui = &root.ui;
    let form = &ui.project_editor;
    if !ui.shell.project_form
        || busy(root)
        || !workdesk::online(root)
        || ui.new_project_name.is_composing()
        || ui.new_project_workspace.is_composing()
        || ui.new_project_instructions.is_composing()
        || form.epoch != root.app.conn.daemon_generation
    {
        return;
    }
    let name = project_name(root).to_owned();
    let work = form.kind == ProjectKind::Work;
    let path = ui.new_project_workspace.text.trim();
    let instructions = ui.new_project_instructions.text.trim().to_owned();
    if name.is_empty() || !workspace_valid(root) {
        return;
    }
    let mode = if work && !path.is_empty() {
        WorkspaceMode::BoundLocalDir
    } else {
        WorkspaceMode::None
    };
    let workspace_path = (work && !path.is_empty()).then(|| path.to_owned());
    let permission = ui.new_project_permission;
    if let Some(id) = form.id.as_deref() {
        let Some(p) = root
            .app
            .visible_projects()
            .iter()
            .find(|p| p.id == id && p.updated_at_ms == form.modified)
        else {
            root.app
                .toast(ToastKind::Warning, "项目已变化，请重新打开设置。");
            return;
        };
        // Preserve a managed sandbox on a name or permission edit. Only
        // an explicit path change converts it to a bound local directory.
        let changed_path = work && workspace_path.is_some() && p.workspace_path != workspace_path;
        let req = UpdateProject {
            name: (p.name != name).then_some(name),
            instructions: (!work && p.instructions != instructions).then_some(instructions),
            workspace_mode: changed_path.then_some(mode),
            workspace_path: changed_path.then_some(workspace_path),
            permission_tier: (work && permission != p.permission_tier).then_some(permission),
            ..Default::default()
        };
        adapter::dispatch(
            root,
            Command::UpdateProject {
                project_id: id.to_owned(),
                req,
            },
        );
    } else {
        let req = CreateProject {
            id: None,
            name,
            project_kind: Some(form.kind),
            instructions,
            description: String::new(),
            workspace_mode: mode,
            workspace_path,
            permission_tier: permission,
            capability_policy: None,
            pinned: false,
        };
        adapter::dispatch(root, Command::CreateProject { req });
    }
}
