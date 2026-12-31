//! Draft context is height-bounded independently of the editor and controls.
use super::{INPUT, online};
use crate::app::Command;
use crate::ui::{Root, adapter, editor, icons, motion, tokens, widgets};
use rune::{El, ScrollSpec, SurfaceFit, Tx, col, el, row, text};

pub(super) fn view(root: &Root, width: f32) -> Option<El> {
    let app = &root.app;
    let draft = &app.composer;
    let undone = app
        .chat
        .chat_id
        .as_ref()
        .and_then(|chat| app.revert_groups.get(chat)?.last());
    let alternate = adapter::has_alternate_draft(root);
    let review = adapter::send_review(root);
    if undone.is_none()
        && !alternate
        && review.is_none()
        && draft.error.is_none()
        && draft.attachments.is_empty()
        && draft.annotations.is_empty()
        && draft.branch_from.is_none()
    {
        return None;
    }

    let mut list = col()
        .key("composer-extras")
        .w_full()
        .min_h(0.0)
        .max_h(144.0)
        .shrink()
        .gap(4.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if let Some(error) = draft.error.as_deref() {
        list = list.child(motion::failure_feedback(
            widgets::banner(error, widgets::Tone::Danger)
                .key("composer-error")
                .role("alert"),
        ));
    }
    if let Some(shown) = review {
        list = list.child(
            widgets::retry_review("已核对会话", shown, adapter::acknowledge_send)
                .key("composer-review-send"),
        );
    }
    if alternate {
        list = list.child(
            line("composer-alternate", "还有一份草稿")
                .child(action("切换草稿", adapter::switch_draft)),
        );
    }
    if let Some(parent) = draft.branch_from.as_deref() {
        let preview = app
            .chat
            .node(parent)
            .map(|n| crate::ui::inline_files::preview(root, &n.id, &n.preview_text))
            .or_else(|| {
                app.chat
                    .outline
                    .iter()
                    .find(|n| n.id == parent)
                    .map(|n| crate::ui::inline_files::preview(root, &n.id, &n.preview_text))
            })
            .filter(|s| !s.trim().is_empty());
        let label = match preview {
            Some(text) => format!("从这里分叉 · {}", text.chars().take(48).collect::<String>()),
            None => "从所选消息分叉".to_owned(),
        };
        let mut strip = line("composer-fork", &label)
            .help("新分支沿用会话的思考强度");
        if draft.sending.is_none() {
            strip = strip.child(action("取消分叉", adapter::cancel_fork));
        }
        list = list.child(strip);
    }
    if let Some(group) = undone
        && let Some(chat) = app.chat.chat_id.as_ref()
    {
        let id = group.id.clone();
        let chat_id = chat.clone();
        let enabled = online(root) && !app.tree_write_pending(chat);
        list = list.child(
            line(
                "composer-undo-revert",
                &format!("已撤回 {} 条消息", group.count),
            )
            .child(
                action("撤销撤回", move |r| {
                    if online(r)
                        && r.app.chat.chat_id.as_ref() == Some(&chat_id)
                        && r.app
                            .revert_groups
                            .get(&chat_id)
                            .and_then(|groups| groups.last())
                            .is_some_and(|g| g.id == id)
                    {
                        adapter::dispatch(
                            r,
                            Command::UndoRevert {
                                chat_id: chat_id.clone(),
                                group_id: id.clone(),
                            },
                        );
                    }
                })
                .disabled(!enabled),
            ),
        );
    }
    if !draft.annotations.is_empty()
        && app.health.as_ref().is_some_and(|h| !h.chat_annotation_snapshots)
    {
        list = list.child(widgets::caption("当前服务将以纯文字发送引用与批注，更新并重启服务后可保留来源卡片。")
            .key("legacy-annotations").wrap());
    }
    for ann in &draft.annotations {
        list = list.child(crate::ui::annotations::chat_row(root, ann, width));
    }
    if !draft.attachments.is_empty() {
        list = list.child(attachments(root, width));
    }
    Some(list)
}

fn line(key: &str, label: &str) -> El {
    let t = tokens::tokens();
    row()
        .key(key)
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(3.0)
        .px(6.0)
        .py(3.0)
        .radius(tokens::RADIUS_MD)
        .fill(t.sidebar_bg)
        .child(
            text(label)
                .font(tokens::caption())
                .color(t.text_secondary)
                .min_w(0.0)
                .grow(1.0)
                .truncate()
                .help_when_truncated(label),
        )
}

fn action(label: &str, f: impl Fn(&mut Root) + 'static) -> El {
    let t = tokens::tokens();
    el().role("button")
        .label(label)
        .focusable(true)
        .h(28.0)
        .px(7.0)
        .center()
        .radius(tokens::RADIUS_SM)
        .hover(t.text.alpha(0.06))
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(text(label).font(tokens::caption()).color(t.accent_text))
        .on_press(move |r: &mut Root, tx: &mut Tx| {
            f(r);
            tx.focus(INPUT, false);
        })
}

fn open_attachment(root: &mut Root, id: u64) {
    let Some(file) = root.app.composer.attachments.iter().find(|file| file.draft_id == id) else {
        return;
    };
    if root.ui.editor.contains(id) {
        editor::show(root, id);
    } else if let Some(artifact_id) = file.artifact_id.as_ref().filter(|key| key.starts_with("art_")) {
        let request = editor::ArtifactOpenRequest {
            artifact_id: artifact_id.clone(),
            name: file.name.clone(),
            mime_type: file.mime.clone(),
            byte_len: file.byte_len,
        };
        editor::open_artifact(root, request);
    }
}

fn attachments(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("composer-attachments")
        .w_full()
        .gap(6.0)
        .flex_wrap();
    for file in &root.app.composer.attachments {
        let id = file.draft_id;
        let retry = crate::ui::editor::retry_button(root, file, None);
        let reserve = if retry.is_some() { 142.0 } else { 80.0 };
        let state = if root.ui.editor.updating(file) {
            "正在更新".to_owned()
        } else if file.uploading && (file.inline_text.is_some() || root.app.nav.temporary) {
            "准备中".to_owned()
        } else if file.uploading {
            if online(root) {
                "上传中".to_owned()
            } else {
                "等待连接".to_owned()
            }
        } else if let Some(error) = &file.error {
            error.clone()
        } else if root.ui.editor.unsaved(id) {
            "编辑稿".to_owned()
        } else if file.inline_text.is_some() {
            "仅本轮文本".to_owned()
        } else {
            tokens::human_bytes(file.byte_len)
        };
        let local = root.ui.editor.contains(id);
        let managed = file.artifact_id.as_deref().is_some_and(|key| key.starts_with("art_"));
        let label = if !local && !managed && file.artifact_id.is_some() {
            format!("{} · 本地引用 · {state}", file.name)
        } else {
            format!("{} · {state}", file.name)
        };
        let target = if local || managed {
            row()
                .key(format!("composer-open-{id}"))
                .role("button")
                .label(format!("打开 {label}"))
                .focusable(true)
                .press_on_return()
                .on_press(move |root: &mut Root| open_attachment(root, id))
        } else {
            row()
        };
        let icon = if let Some(image) = file
            .artifact_id
            .as_ref()
            .and_then(|key| root.ui.previews.get(key))
        {
            el().size(26.0, 26.0)
                .radius(tokens::RADIUS_SM)
                .pixels_fit(image.pixels(), SurfaceFit::Fit)
        } else {
            icons::icon("file", 16.0, t.text_secondary)
        };
        bar = bar.child(
            row()
                .key(format!("composer-att-{id}"))
                .items_center()
                .max_w(width.min(304.0))
                .gap(5.0)
                .px(6.0)
                .py(3.0)
                .radius(tokens::RADIUS_MD)
                .fill(if file.error.is_some() {
                    t.diff_del_bg
                } else {
                    t.sidebar_bg
                })
                .child(
                    target
                        .items_center()
                        .gap(5.0)
                        .child(icon)
                        .child(
                            text(&label)
                                .font(tokens::tabular(tokens::caption()))
                                .color(if file.error.is_some() {
                                    t.error
                                } else {
                                    t.text_secondary
                                })
                                .max_w((width.min(304.0) - reserve).max(30.0))
                                .truncate_middle()
                                .help_when_truncated(label),
                        ),
                )
                .children(retry)
                .child(icons::button("x", "移除附件", move |r| {
                    r.app.composer.attachments.retain(|a| a.draft_id != id);
                    r.app.upload_queue.retain(|(queued, _)| *queued != id);
                    crate::ui::adapter::persist_composer_draft_immediate(r);
                }).key(format!("composer-remove-file-{id}"))),
        );
    }
    bar
}
