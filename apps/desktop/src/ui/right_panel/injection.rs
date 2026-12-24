//! Explicit Work attachments. Chat files are only a source for the picker.

use std::collections::HashSet;

use rune::{El, col, row, text, text_input};

use crate::api::dto::{WorkRecord, WorkStatus};
use crate::app::Command;
use crate::ui::{Root, adapter, motion, tokens, widgets};

fn file_row(name: &str, bytes: u64, artifact: &str, action: El) -> El {
    let t = tokens::tokens();
    let start = artifact.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
    row()
        .w_full()
        .items_center()
        .gap(tokens::S1)
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .child(text(name).font(tokens::caption()).color(t.text).truncate())
                .child(widgets::caption(&format!(
                    "{} · {}",
                    tokens::human_bytes(bytes),
                    &artifact[start..]
                ))),
        )
        .child(action)
}

fn send(root: &mut Root, selection: u64) {
    if !root.app.injection_target(selection)
        || !root.app.injection_ready()
        || root.ui.inject_message.is_composing()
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

pub(super) fn view(root: &Root, work: &WorkRecord, selection: u64) -> El {
    let app = &root.app;
    let t = tokens::tokens();
    let editor = &root.ui.inject_message;
    let draft = &app.works.injections.active;
    let sending = app.injection_sending();
    let enabled = app.injection_ready()
        && app.client().is_some()
        && !editor.is_composing()
        && (!editor.text.trim().is_empty() || !draft.files.is_empty());
    let mut pane = col()
        .key(format!("inject-{selection}"))
        .w_full()
        .gap(tokens::S1)
        .child(widgets::divider())
        .child(widgets::kv("纠偏目标", &work.title))
        .child(widgets::kv("Work ID", &work.id))
        .child(
            row()
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(
                    text_input(editor, tokens::caption())
                        .key(format!("inject-message-{selection}"))
                        .label("纠偏指令")
                        .placeholder("中途纠偏…", t.text_tertiary)
                        .color(t.text)
                        .h(24.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .on_edit_opt(move |root: &mut Root| {
                            root.app
                                .injection_target(selection)
                                .then_some(&mut root.ui.inject_message)
                        }),
                )
                .child(
                    widgets::button(
                        if sending { "发送中" } else { "发送纠偏" },
                        widgets::Tone::Secondary,
                        move |root| {
                            if enabled {
                                send(root, selection);
                            }
                        },
                    )
                    .disabled(!enabled),
                ),
        );
    if work.status != WorkStatus::Running {
        pane = pane.child(widgets::caption("仅运行中的 Work 可接收纠偏"));
    } else if !sending && (!app.injection_ready() || app.client().is_none()) {
        pane = pane.child(widgets::caption("连接恢复后可手动发送"));
    }
    if !editor.is_composing()
        && let Some(review) = app.injection_review(&editor.text)
    {
        pane = pane.child(
            widgets::retry_review("已核对纠偏", review, move |root, shown| {
                if root.app.injection_target(selection) && !root.ui.inject_message.is_composing() {
                    root.app.acknowledge_injection(&root.ui.inject_message.text, shown);
                }
            })
            .key(format!("inject-review-{selection}")),
        );
    }
    if let Some(error) = &draft.error {
        pane = pane.child(motion::failure_feedback(
            text(error.clone())
                .font(tokens::caption())
                .color(t.error)
                .wrap(),
        ));
    }
    pane = pane
        .child(widgets::caption(&format!(
            "本次纠偏附件 · {} 个",
            draft.files.len()
        )))
        .child(
            text("提示：当前 Work 执行侧仅将 artifact_id 作为引用文本注入提示词，不会自动读取附件文件内容。")
                .font(tokens::caption())
                .color(t.warn)
                .wrap(),
        );
    let mut seen = HashSet::new();
    for file in &draft.files {
        let id = file.selection_id;
        seen.insert(file.artifact_id.as_str());
        let remove = widgets::button("移除", widgets::Tone::Ghost, move |root| {
            root.app.remove_injection_file(selection, id);
        })
        .label(format!("从本次纠偏移除 {}", file.name));
        pane = pane.child(
            file_row(&file.name, file.byte_len, &file.artifact_id, remove)
                .key(format!("inject-selected-{id}")),
        );
    }
    let mut uploads = app
        .injection_uploads()
        .filter(|(_, id)| seen.insert(*id))
        .peekable();
    if uploads.peek().is_some() {
        pane = pane.child(widgets::caption("从当前聊天添加 · 原附件保留"));
    }
    for (file, artifact) in uploads {
        let draft_id = file.draft_id;
        let id = artifact.to_owned();
        let add = widgets::button("添加", widgets::Tone::Secondary, move |root| {
            root.app.add_injection_file(selection, draft_id, &id);
        })
        .label(format!("将 {} 添加到本次纠偏", file.name));
        pane = pane.child(
            file_row(&file.name, file.byte_len, artifact, add)
                .key(format!("inject-upload-{draft_id}")),
        );
    }
    pane
}
