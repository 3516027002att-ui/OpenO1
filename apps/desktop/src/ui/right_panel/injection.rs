//! Users explicitly select uploaded files from the current Work or parent Chat draft.

use std::collections::HashSet;

use rune::{El, auto_grow, col, el, row, text, text_input};

use crate::api::dto::{WorkRecord, WorkStatus};
use crate::app::Command;
use crate::ui::{Root, adapter, icons, motion, tokens, widgets, workdesk::swarm};

fn file_row(
    root: &Root,
    selection: u64,
    id: u64,
    name: &str,
    status: &str,
    failed: bool,
    action: El,
) -> El {
    let t = tokens::tokens();
    let mut label = col()
        .min_w(0.0)
        .grow(1.0)
        .child(
            text(name)
                .font(tokens::caption())
                .color(t.text)
                .truncate_middle()
                .help_when_truncated(name),
        )
        .child(
            widgets::caption(status)
                .color(if failed { t.error } else { t.text_secondary })
                .truncate()
                .help_when_truncated(status),
        );
    if root.ui.editor.contains(id) {
        label = label
            .role("button")
            .key(format!("inject-open-{id}"))
            .label(format!("打开 {name}"))
            .focusable(true)
            .radius(tokens::RADIUS_SM)
            .hover(t.press_overlay)
            .on_press(move |root: &mut Root| {
                if root.app.injection_target(selection) {
                    crate::ui::editor::show(root, id);
                }
            });
    }
    row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S1)
        .child(label)
        .child(action)
}

fn file_info(bytes: u64, artifact: &str) -> String {
    let start = artifact.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
    format!("{} · {}", tokens::human_bytes(bytes), &artifact[start..])
}

fn add_file(root: &Root, selection: u64, file: &crate::app::AttachmentDraft, artifact: &str) -> El {
    let draft_id = file.draft_id;
    let id = artifact.to_owned();
    widgets::button("添加全文", widgets::Tone::Secondary, move |root| {
        if root.ui.editor.settled(draft_id) {
            root.app.add_injection_file(selection, draft_id, &id);
        }
    })
    .key(format!("inject-add-{draft_id}"))
    .label(format!("添加 {} 的全文", file.name))
    .disabled(!root.ui.editor.settled(draft_id))
}

fn file_list(root: &Root, selection: u64, expanded: bool) -> El {
    let app = &root.app;
    let draft = &app.works.injections.active;
    let mut list = col()
        .key(format!("inject-files-{selection}"))
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .max_h(78.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .gap(5.0);
    let mut seen = HashSet::new();
    let mut selected = HashSet::new();
    for file in &draft.files {
        let id = file.selection_id;
        seen.insert(file.artifact_id.as_str());
        selected.insert(file.draft_id);
        let remove = widgets::button("取消全文", widgets::Tone::Ghost, move |root| {
            root.app.remove_injection_file(selection, id);
        })
        .key(format!("inject-unselect-{id}"))
        .label(format!("取消发送 {} 的全文", file.name));
        let status = format!("已选全文 · {}", file_info(file.byte_len, &file.artifact_id));
        list = list.child(
            file_row(
                root,
                selection,
                file.draft_id,
                &file.name,
                &status,
                false,
                remove,
            )
            .key(format!("inject-selected-{id}")),
        );
    }
    if !expanded {
        return list;
    }
    for file in &draft.uploads {
        let id = file.draft_id;
        if selected.contains(&id) {
            continue;
        }
        let mut actions = row().key("actions").gap(4.0).items_center();
        let status = if let Some(error) = &file.error {
            actions = actions.children(crate::ui::editor::retry_button(root, file, Some(selection)));
            format!("失败 · {error}")
        } else if root.ui.editor.updating(file) {
            "正在更新".to_owned()
        } else if let Some(artifact) = file.artifact_id.as_deref().filter(|_| !file.uploading) {
            if seen.contains(artifact) {
                "相同内容已选".to_owned()
            } else {
                actions = actions.child(add_file(root, selection, file, artifact));
                file_info(file.byte_len, artifact)
            }
        } else {
            "准备中…".to_owned()
        };
        actions = actions.child(
            icons::button("x", &format!("移除附件 {}", file.name), move |root| {
                root.app.remove_injection_upload(selection, id);
            })
            .key(format!("inject-remove-{id}")),
        );
        list = list.child(
            file_row(
                root,
                selection,
                id,
                &file.name,
                &status,
                file.error.is_some(),
                actions,
            )
            .key(format!("inject-upload-{id}")),
        );
    }
    // A parent Chat or launch draft can supply an existing text upload. Never
    // take ownership of it or display a second copy of a local candidate.
    seen.extend(
        draft
            .uploads
            .iter()
            .filter_map(|f| f.artifact_id.as_deref()),
    );
    for (file, artifact) in app
        .injection_uploads()
        .filter(|(file, id)| file.mime.starts_with("text/") && seen.insert(*id))
    {
        let status = file_info(file.byte_len, artifact);
        let add = add_file(root, selection, file, artifact);
        list = list.child(
            file_row(
                root,
                selection,
                file.draft_id,
                &file.name,
                &status,
                false,
                add,
            )
            .key(format!("inject-upload-{}", file.draft_id)),
        );
    }
    list
}

pub(in crate::ui) fn send(root: &mut Root, selection: u64) {
    if !root.app.injection_target(selection)
        || !root.app.injection_ready()
        || !root.ui.editor.steering_ready(&root.app)
        || root.ui.inject_message.is_composing()
        || root
            .ui
            .inject_notes
            .values()
            .any(rune::TextEdit::is_composing)
    {
        return;
    }
    let Some(work_id) = root.app.works.selected.clone() else {
        return;
    };
    let Some(req) = root
        .app
        .works
        .injections
        .active
        .request(&root.ui.inject_message.text)
    else {
        return;
    };
    adapter::dispatch(root, Command::InjectWork { work_id, req });
}

pub(in crate::ui) fn view(root: &Root, work: &WorkRecord, selection: u64, width: f32) -> El {
    let app = &root.app;
    let t = tokens::tokens();
    let editor = &root.ui.inject_message;
    let draft = &app.works.injections.active;
    let sending = app.injection_sending();
    let target = draft.target();
    let target_valid = swarm::draft_deliverable(root);
    let enabled = target_valid
        && app.injection_ready()
        && app.client().is_some()
        && root.ui.editor.steering_ready(app)
        && !editor.is_composing()
        && !root
            .ui
            .inject_notes
            .values()
            .any(rune::TextEdit::is_composing)
        && (!editor.text.trim().is_empty()
            || !draft.files.is_empty()
            || draft.annotations.iter().any(|a| !a.note.trim().is_empty()));
    let show_files = root.ui.workspace.files_for == Some(selection);
    let dragging = root.ui.workspace.drop_for == Some(selection) && work.status == WorkStatus::Running;
    let attached = !draft.files.is_empty();
    let recipient = target.map(|id| (id, swarm::display_name(root, id)));
    let address = recipient.as_ref().map_or_else(
        || format!("任务「{}」", work.title),
        |(_, name)| format!("成员「{name}」"),
    );
    let field = text_input(editor, tokens::body())
        .key(format!("inject-message-{selection}"))
        .label(crate::ui::composer::input_label(
            root,
            &format!("给{address}补充指令"),
            "发送",
        ))
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .placeholder("补充指令或调整方向…", t.text_tertiary)
        .color(t.text)
        .caret_blink(false)
        .w_full()
        .on_edit_opt(move |root: &mut Root| {
            root.app
                .injection_target(selection)
                .then_some(&mut root.ui.inject_message)
        })
        .on_input_key(move |root: &mut Root, event, _| {
            if root.app.injection_target(selection) {
                root.ui.compose.inject_period.note_key(event);
            }
            false
        })
        .on_input_paste(move |root: &mut Root, _, _| {
            if root.app.injection_target(selection) {
                root.ui.compose.inject_period.note_paste();
            }
            false
        })
        .on_input_change(move |root: &mut Root, _| {
            if root.app.injection_target(selection) {
                let enabled = root.app.prefs.display.auto_normalize_period;
                crate::ui::composer::period::apply(
                    &mut root.ui.inject_message,
                    &mut root.ui.compose.inject_period,
                    enabled,
                );
            }
        })
        .on_submit(move |root: &mut Root, _| send(root, selection));
    let mut controls = row()
        .key("inject-controls")
        .w_full()
        .gap(6.0)
        .items_center()
        .child(
            icons::button("paperclip", "选择任务附件", move |root| {
                if root.app.injection_target(selection) {
                    root.ui.workspace.files_for = (!show_files).then_some(selection);
                }
            })
            .key(format!("inject-choose-{selection}"))
            .expanded(show_files)
            .disabled(sending),
        );
    if let Some(permission) = crate::ui::workdesk::permissions::task_control(root, work) {
        controls = controls.child(permission);
    }
    if attached || !draft.uploads.is_empty() {
        let status = if attached {
            format!("已选 {} 份全文", draft.files.len())
        } else if draft.uploads.iter().any(|file| file.error.is_some()) {
            "有附件失败".into()
        } else if draft.uploads.iter().any(|file| file.uploading) {
            "准备中…".into()
        } else {
            format!("{} 份待选", draft.uploads.len())
        };
        controls = controls.child(
            widgets::caption(&status)
                .key("inject-count")
                .min_w(0.0)
                .shrink()
                .help_when_truncated(&status)
                .truncate(),
        );
    }
    controls = controls.child(el().key("inject-spacer").grow(1.0));
    if let Some(ring) = crate::ui::composer::work_context_ring(root, work) {
        controls = controls.child(ring);
    }
    controls = controls.child(crate::ui::composer::send_arrow_button(
        "inject-send",
        if sending { "发送中…" } else { "发送指令" },
        crate::ui::composer::send_help(root, "发送指令"),
        enabled,
        sending,
        move |root, _| send(root, selection),
    ));
    let mut pane = col()
        .key(format!("inject-{selection}"))
        .w_full()
        .gap(tokens::S2)
        .radius(tokens::RADIUS_COMPOSER)
        .fill(if dragging { t.accent_soft } else { t.card })
        .border(1.0, if dragging { t.accent_text } else { t.separator })
        .padding(12.0)
        .focus_within_ring(1.5, 0.0, t.iris_a);
    if !crate::ui::workdesk::work_conversation_visible(root) {
        pane = crate::ui::editor::injection_drop_zone(pane, selection);
    }
    if let Some((target, name)) = recipient {
        let id = target.to_owned();
        pane = pane.child(
            row().key("swarm-target").w_full().min_w(0.0).items_center().gap(tokens::S1)
                .child(icons::icon("user", 14.0, t.accent_text))
                .child(text(format!("仅发给 {name}")).font(tokens::caption()).color(t.accent_text)
                    .min_w(0.0).grow(1.0).truncate().help_when_truncated(name))
                .child(icons::button("x", "取消定向，改发给任务", move |root| {
                    if root.app.injection_target(selection) && !root.app.injection_sending()
                        && root.app.works.injections.active.target() == Some(id.as_str())
                    {
                        root.app.works.injections.active.recipient = None;
                    }
                }).key("swarm-unset-target").disabled(sending))
        );
        if !target_valid && !sending {
            pane = pane.child(widgets::caption("暂时无法确认该成员可接收指令，已保留草稿。")
                .key("swarm-target-unavailable").color(t.warn).wrap_anywhere());
        }
    }
    if let Some(quotes) = crate::ui::annotations::work_list(root, true, width - 26.0) {
        pane = pane.child(quotes);
    }
    pane = pane.child(auto_grow(field, 2, 6)).child(controls);
    if work.status != WorkStatus::Running {
        pane = pane.child(widgets::caption("仅运行中的 Work 可接收纠偏").key("inject-status"));
    } else if !sending && (!app.injection_ready() || app.client().is_none()) {
        pane = pane.child(widgets::caption("连接恢复后可手动发送").key("inject-status"));
    }
    if !editor.is_composing()
        && let Some(review) = app.injection_review(&editor.text)
    {
        pane = pane.child(
            widgets::retry_review("已核对纠偏", review, move |root, shown| {
                if root.app.injection_target(selection) && !root.ui.inject_message.is_composing() {
                    root.app
                        .acknowledge_injection(&root.ui.inject_message.text, shown);
                }
            })
            .key(format!("inject-review-{selection}")),
        );
    }
    if let Some(error) = &draft.error {
        pane = pane.child(
            motion::failure_feedback(
                text(error.clone())
                    .font(tokens::caption())
                    .color(t.error)
                    .wrap(),
            )
            .key("inject-error"),
        );
    }
    if let Some(progress) = crate::ui::editor::receiving_injection(root) {
        pane = pane.child(progress);
    }
    if show_files && work.status == WorkStatus::Running {
        pane = pane.child(
            widgets::button_tx("选择文件", widgets::Tone::Ghost, move |root, tx| {
                crate::ui::editor::choose_injection_files(root, selection, tx);
            })
            .self_start()
            .key(format!("inject-browse-{selection}"))
            .help("添加文本附件。只发片段时，在编辑器中选中并追加即可。"),
        );
    }
    if show_files
        && work.status == WorkStatus::Running
        && draft.uploads.is_empty()
        && !attached
        && app
            .injection_uploads()
            .all(|(f, _)| !f.mime.starts_with("text/"))
    {
        pane = pane.child(
            widgets::caption("可拖入文本文件，也可以从编辑器追加选区。")
                .key("inject-hint")
                .wrap(),
        );
        return pane;
    }
    if attached || show_files {
        pane = pane.child(file_list(root, selection, show_files));
    }
    pane
}
