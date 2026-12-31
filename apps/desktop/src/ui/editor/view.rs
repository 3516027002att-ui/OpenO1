use super::{Buffer, changed, close, preview, show, terminal, work_files, work_owner, workspace};
use crate::ui::{Root, icons, kit, motion, tokens, widgets};
use rune::{El, SurfaceFit, Tx, col, el, row, text};
use rune_kit::CodeEditor;

pub(in crate::ui) fn retry_button(
    root: &Root,
    file: &crate::app::AttachmentDraft,
    selection: Option<u64>,
) -> Option<El> {
    let id = file.draft_id;
    if file.error.is_none() || file.uploading || !root.ui.editor.docs.get(&id).is_some_and(super::can_retry) {
        return None;
    }
    Some(
        widgets::button_tx("重试", widgets::Tone::Secondary, move |root, tx| {
            super::retry_upload(root, id, selection);
            tx.request_poll();
        })
        .key(format!("retry-upload-{id}"))
        .label(format!("重新上传 {}", file.name)),
    )
}

pub(in crate::ui) fn work_chips(root: &Root, width: f32) -> El {
    let mut bar = row()
        .key("work-attachments")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .flex_wrap();
    let t = tokens::tokens();
    for file in work_files(root) {
        let id = file.draft_id;
        let retry = retry_button(root, file, None);
        let reserve = if retry.is_some() { 140.0 } else { 78.0 };
        let state = match &file.error {
            Some(error) => error.clone(),
            None if root.ui.editor.updating(file) => "正在更新".into(),
            None if file.uploading => "准备中".into(),
            None if root.ui.editor.unsaved(id) => "编辑稿".into(),
            None => tokens::human_bytes(file.byte_len),
        };
        let label = format!("{} · {state}", file.name);
        let fg = if file.error.is_some() {
            t.error
        } else {
            t.text_secondary
        };
        bar = bar.child(
            row()
                .key(format!("work-file-{id}"))
                .items_center()
                .gap(4.0)
                .px(5.0)
                .py(2.0)
                .radius(tokens::RADIUS_MD)
                .fill(t.sidebar_bg)
                .child(
                    row()
                        .role("button")
                        .label(&label)
                        .focusable(true)
                        .items_center()
                        .gap(5.0)
                        .child(icons::icon("file", 16.0, fg))
                        .child(
                            text(&label)
                                .font(tokens::caption())
                                .color(fg)
                                .max_w((width - reserve).clamp(36.0, 225.0))
                                .truncate_middle()
                                .help_when_truncated(label),
                        )
                        .on_press(move |root: &mut Root| show(root, id)),
                )
                .children(retry)
                .child(icons::button("x", "移除附件", move |root| {
                    let owner = work_owner(root);
                    if let Some(files) = root.app.work_attachments.get_mut(&owner) {
                        files.retain(|file| file.draft_id != id);
                        if files.is_empty() {
                            root.app.work_attachments.remove(&owner);
                        }
                    }
                    root.app.upload_queue.retain(|(queued, _)| *queued != id);
                }).key(format!("work-remove-file-{id}"))),
        );
    }
    bar
}

fn file_tabs(root: &Root, id: u64, doc: &super::Document) -> El {
    let ed = &root.ui.editor;
    let t = tokens::tokens();
    let mut list = row()
        .key("editor-tabs")
        .role("tablist")
        .label("打开的文件")
        .grow(1.0)
        .min_w(0.0)
        .h(40.0)
        .scroll_x()
        .items_center()
        .gap(4.0)
        .px(7.0)
        .child(
            icons::control("plus", "打开本地文件    Ctrl + O", true)
                .key("editor-open")
                .on_press(workspace::pick_files),
        );
    for &id in &ed.tabs {
        let Some(doc) = ed.docs.get(&id) else {
            continue;
        };
        let active = ed.active == Some(id);
        let fg = if active {
            t.accent_text
        } else {
            t.text_secondary
        };
        let name = doc.name();
        let label = if doc.dirty() {
            format!("● {name}")
        } else {
            name
        };
        list = list.child(
            row()
                .key(format!("file-tab-{id}"))
                .h(30.0)
                .items_center()
                .radius(8.0)
                .gap(2.0)
                .pl(8.0)
                .fill(if active { t.accent_soft } else { t.sidebar_bg })
                .motion(motion::indicator())
                .child(
                    text(&label)
                        .font(tokens::body())
                        .color(fg)
                        .max_w(133.0)
                        .truncate_middle()
                        .label(label)
                        .role("tab")
                        .checked(active)
                        .focusable(true)
                        .help(if doc.artifact.is_some() {
                            format!("资料库 · {}", doc.name())
                        } else {
                            doc.path.to_string_lossy().to_string()
                        })
                        .on_press(move |root: &mut Root| show(root, id)),
                )
                .child(
                    icons::control("x", "关闭文件", !doc.saving)
                        .on_press(move |root: &mut Root, tx: &mut Tx| close(root, id, tx)),
                ),
        );
    }
    let mut bar = row()
        .key("editor-file-bar")
        .w_full()
        .min_w(0.0)
        .items_center()
        .pr(7.0)
        .gap(3.0)
        .child(list);
    if !ed.drafts.closed.is_empty() {
        bar = bar.child(icons::button("clock", "已关闭的草稿    Ctrl + Shift + T 恢复最近一份", |r| {
            let drafts = &mut r.ui.editor.drafts;
            drafts.list = !drafts.list;
            drafts.confirm_remove = None;
        }).key("editor-closed-drafts"));
    }
    if !matches!(doc.buffer, Buffer::Text { .. }) {
        return bar;
    }
    if !doc.scratch && doc.artifact.is_none() {
        bar = bar.child(
            icons::control("refresh-cw", "检查并重新加载磁盘文件", !doc.saving && !doc.disk_check.manual)
                .key("editor-reload")
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    super::reload_from_disk(root, id, false, tx);
                }),
        );
    }
    if preview::supported(doc) {
        bar = bar.child(
            icons::control("run", "运行当前编辑稿", true)
                .key("editor-run")
                .on_press(preview::run),
        );
    }
    if !doc.scratch && terminal::supports(&doc.path) {
        let hint = if doc.dirty() {
            "请先保存再准备终端命令"
        } else {
            "在终端准备命令，确认后运行"
        };
        bar = bar.child(
            icons::control("terminal", hint, !doc.dirty() && !doc.saving)
                .key("editor-run-terminal")
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    if let Some(doc) = root.ui.editor.docs.get(&id)
                        && !doc.scratch
                        && !doc.dirty()
                        && !doc.saving
                    {
                        terminal::prepare_script(root, doc.path.clone(), tx);
                    }
                }),
        );
    }
    bar
}

fn closed_drafts(root: &Root) -> El {
    let ed = &root.ui.editor;
    let mut rows = col().key("closed-drafts").w_full().min_w(0.0).max_h(188.0)
        .scroll(rune::ScrollSpec { stick_bottom: false }).padding(8.0).gap(3.0);
    for &id in ed.drafts.closed.iter().rev() {
        let Some(doc) = ed.docs.get(&id) else { continue };
        let removing = doc.backup.removing;
        let can_remove = super::drafts::removable(root, id);
        let mut line = row().w_full().min_w(0.0).items_center().gap(6.0)
            .child(icons::icon("file", 15.0, tokens::tokens().text_secondary))
            .child(text(doc.name()).key(format!("draft-{id}")).grow(1.0).min_w(0.0)
                .font(tokens::body()).truncate_middle().focusable(!removing).role("button")
                .disabled(removing)
                .help(doc.path.to_string_lossy().to_string())
                .on_press(move |root: &mut Root| show(root, id)));
        if removing {
            line = line.child(widgets::caption("正在移除…"));
        } else if can_remove && ed.drafts.confirm_remove == Some(id) {
            line = line.child(widgets::button("取消", widgets::Tone::Ghost, |root| {
                root.ui.editor.drafts.confirm_remove = None;
            })).child(widgets::button_tx("删除草稿", widgets::Tone::Danger,
                move |root, tx| super::drafts::remove(root, id, tx))
                .key(format!("draft-confirm-{id}")).help("仅删除编辑稿，原文件保持不变"));
        } else {
            line = line.child(widgets::button("恢复", widgets::Tone::Ghost, move |r| show(r, id)))
                .child(icons::control("trash", if can_remove {
                    "删除本地草稿，原文件保持不变"
                } else {
                    "仍作为附件使用，移除附件后可删除草稿"
                }, can_remove)
                .key(format!("draft-remove-{id}"))
                .on_press(move |root: &mut Root, tx: &mut Tx| super::drafts::remove(root, id, tx)));
        }
        rows = rows.child(line);
    }
    rows
}

pub(in crate::ui) fn panel(root: &Root, width: f32) -> El {
    let ed = &root.ui.editor;
    let mut pane = col()
        .key("editor-pane")
        .role("region")
        .label("文件编辑器")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0);
    let Some((id, doc)) = ed
        .active
        .and_then(|id| ed.docs.get(&id).map(|doc| (id, doc)))
    else {
        if !ed.drafts.closed.is_empty() {
            pane = pane.child(widgets::caption("最近关闭的草稿").padding(9.0))
                .child(closed_drafts(root)).child(widgets::divider());
        }
        return pane.child(workspace::empty());
    };
    pane = pane
        .child(file_tabs(root, id, doc))
        .child(widgets::divider());
    if let Some(review) = super::collaboration::review(root, id) {
        pane = pane.child(motion::accordion_body(review));
    }
    if ed.drafts.list && !ed.drafts.closed.is_empty() {
        pane = pane.child(motion::accordion_body(closed_drafts(root)));
    }
    if doc.external_change && !doc.scratch && doc.artifact.is_none() {
        let t = tokens::tokens();
        let keep = widgets::button("继续编辑", widgets::Tone::Secondary, move |root| {
            if let Some(doc) = root.ui.editor.docs.get_mut(&id)
                && !doc.disk_check.manual
            {
                doc.external_change = false;
                doc.dismissed_external_stamp = doc.external_pending_stamp.clone();
            }
        })
        .key("editor-external-keep")
        .disabled(doc.disk_check.manual)
        .help("保留当前编辑稿，保存时仍会检查磁盘冲突");
        let reload = widgets::button_tx("放弃修改并重载", widgets::Tone::Ghost, move |root, tx| {
            super::reload_from_disk(root, id, true, tx);
        })
        .key("editor-external-reload")
        .disabled(doc.saving || doc.disk_check.manual)
        .help("放弃当前未保存修改，从磁盘加载最新内容");
        pane = pane.child(
            col()
                .key(format!("editor-external-change-{id}"))
                .role("status")
                .w_full()
                .min_w(0.0)
                .gap(5.0)
                .px(10.0)
                .py(7.0)
                .fill(t.warn.alpha(0.10))
                .child(text("磁盘文件已更改，当前编辑稿尚未保存。")
                    .font(tokens::caption()).color(t.text).wrap())
                .child(row().w_full().flex_wrap().gap(6.0).child(keep).child(reload)),
        );
    }
    if let Some(error) = &doc.error {
        pane = pane.child(
            widgets::caption(error)
                .color(tokens::tokens().error)
                .wrap()
                .padding(8.0),
        );
    }
    match &doc.buffer {
        Buffer::Loading => pane.child(motion::status_text(
            widgets::caption("正在读取文件…").padding(14.0),
        )),
        Buffer::Failed(reason) | Buffer::External(reason) => {
            if let Some(image) = &doc.preview {
                pane = pane.child(
                    el().min_h(0.0)
                        .grow(1.0)
                        .w_full()
                        .pixels_fit(image.pixels(), SurfaceFit::Fit),
                );
                pane.child(widgets::caption(reason).wrap().padding(10.0))
            } else if let Some(art) = doc.artifact.clone() {
                let suggested = crate::ui::message::sanitize_save_name(&doc.name(), "artifact");
                let mut empty = col()
                    .w_full()
                    .grow(1.0)
                    .center()
                    .gap(12.0)
                    .padding(16.0)
                    .child(widgets::empty_state("无法直接预览", reason));
                empty = empty.child(widgets::button_tx(
                    "另存为",
                    widgets::Tone::Secondary,
                    move |_root: &mut Root, tx: &mut Tx| {
                        let art_id = art.id.clone();
                        let options = rune::FileDialogOptions {
                            title: "另存为".into(),
                            file_name: Some(suggested.clone()),
                            ..Default::default()
                        };
                        tx.save_file(options, move |root: &mut Root, result, _| {
                            if let Ok(Some(dest)) = result {
                                crate::ui::adapter::download_artifact(root, art_id, dest);
                            } else if let Err(err) = result {
                                root.app.toast(
                                    crate::app::ToastKind::Warning,
                                    format!("无法打开保存对话框：{err}"),
                                );
                            }
                        });
                    },
                ));
                pane.child(empty)
            } else {
                pane.child(widgets::empty_state("文件无法打开", reason))
            }
        }
        Buffer::Image(bytes) => {
            if let Some(image) = &doc.preview {
                pane = pane.child(
                    el().min_h(0.0)
                        .grow(1.0)
                        .w_full()
                        .pixels_fit(image.pixels(), SurfaceFit::Fit),
                );
            }
            let mut footer = row()
                .w_full()
                .items_center()
                .gap(8.0)
                .px(10.0)
                .h(34.0)
                .child(widgets::caption(&format!(
                    "{} · {} · 只读",
                    if doc.artifact.is_some() { "资料库图片" } else { "图片附件" },
                    tokens::human_bytes(bytes.len() as u64)
                )));
            if let Some(art) = doc.artifact.clone() {
                let suggested = crate::ui::message::sanitize_save_name(&doc.name(), "artifact");
                footer = footer.child(el().grow(1.0)).child(widgets::button_tx(
                    "另存为",
                    widgets::Tone::Ghost,
                    move |_root: &mut Root, tx: &mut Tx| {
                        let art_id = art.id.clone();
                        let options = rune::FileDialogOptions {
                            title: "另存为".into(),
                            file_name: Some(suggested.clone()),
                            ..Default::default()
                        };
                        tx.save_file(options, move |root: &mut Root, result, _| {
                            if let Ok(Some(dest)) = result {
                                crate::ui::adapter::download_artifact(root, art_id, dest);
                            } else if let Err(err) = result {
                                root.app.toast(
                                    crate::app::ToastKind::Warning,
                                    format!("无法打开保存对话框：{err}"),
                                );
                            }
                        });
                    },
                ));
            }
            pane.child(footer)
        }
        Buffer::Text { edit, source, .. } => {
            let lang = doc
                .path
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("txt")
                .to_ascii_lowercase();
            let syntax = match lang.as_str() {
                "rs" => "rust",
                "py" => "python",
                "js" => "javascript",
                "ts" => "typescript",
                "md" => "markdown",
                "yml" => "yaml",
                "txt" | "log" => "",
                other => other,
            };
            let field = CodeEditor::new(edit)
                .reveal_caret_on_focus(true)
                .label(doc.name())
                .read_only(crate::ui::adapter::first_turn_has_file(
                    &root.ui.first_turn,
                    id,
                ))
                .width(Some(width))
                .plain()
                .language(syntax)
                .highlight_key((id, doc.revision))
                .style(tokens::mono().lh(20.0))
                .wrap(doc.wrap)
                .wrap_anywhere(doc.wrap)
                .on_edit_opt(move |root: &mut Root| {
                    if crate::ui::adapter::first_turn_has_file(&root.ui.first_turn, id) {
                        return None;
                    }
                    let editor = &mut root.ui.editor;
                    if editor.active != Some(id) {
                        return None;
                    }
                    match &mut editor.docs.get_mut(&id)?.buffer {
                        Buffer::Text { edit, .. } => Some(edit),
                        _ => None,
                    }
                })
                .on_change(move |root: &mut Root, tx: &mut Tx| changed(root, id, tx))
                .on_input_selection(move |root: &mut Root, _| {
                    if let Some(doc) = root.ui.editor.docs.get_mut(&id) {
                        doc.update_caret();
                    }
                })
                .build(kit::neutral_kit())
                .key(format!("editor-text-{id}"));
            let (line, column) = doc.caret;
            let status = if doc.saving {
                "保存中…"
            } else if doc.artifact.is_some() && doc.dirty() {
                "资料库 · 已修改"
            } else if doc.artifact.is_some() {
                "资料库"
            } else if doc.backup.error {
                "备份失败"
            } else if doc.dirty() && doc.temporary {
                "临时编辑"
            } else if doc.dirty() && doc.backup.backed {
                "草稿已保留"
            } else if doc.dirty() {
                "编辑中"
            } else if doc.scratch {
                "预览稿"
            } else {
                "已保存"
            };
            let bottom = row()
                .key("editor-footer")
                .w_full()
                .items_center()
                .gap(8.0)
                .px(10.0)
                .h(30.0)
                .child(
                    widgets::caption(&format!("行 {line}，列 {column}"))
                        .min_w(0.0)
                        .truncate()
                        .help(if doc.wrap {
                            "已开启自动换行    Alt + Z 切换"
                        } else {
                            "已关闭自动换行    Alt + Z 切换"
                        }),
                )
                .child(
                    widgets::caption(status)
                        .role("status")
                        .help(if doc.artifact.is_some() {
                            "资料库原件不会被覆盖    Ctrl + Shift + S 另存为"
                        } else if doc.temporary {
                            "临时编辑只保留到应用退出    Ctrl + Shift + S 另存为"
                        } else {
                            "Ctrl + S 保存    Ctrl + Shift + S 另存为"
                        }),
                )
                .child(el().grow(1.0))
                .child(widgets::caption(&lang).max_w(68.0).truncate())
                .child(widgets::caption(if doc.artifact.is_some() {
                    "资料库"
                } else {
                    source.label()
                }));
            pane.child(
                col()
                    .key(format!("editor-scroll-{id}"))
                    .grow(1.0)
                    .min_h(0.0)
                    .min_w(0.0)
                    .w_full()
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(field),
            )
            .child(widgets::divider())
            .child(bottom)
        }
    }
}
