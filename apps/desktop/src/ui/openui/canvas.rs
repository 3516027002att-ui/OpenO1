//! Right-panel `Canvas` tab (5th tab alongside Tasks / Changes / Approvals / Workspace).
//!
//! Includes Visual-to-Source CAS annotations pinned to `(doc_revision, component_id,
//! expected_slice_hash)` and atomic Edit Mode merge via `POST /v1/openui/documents/{id}/patch`.

use rune::{El, ScrollSpec, col, el, row, text, text_input};

use crate::ui::openui::{
    CachedDoc, acknowledge_patch, empty_canvas_notice, patch_review, render, submit_canvas_patch,
};
use crate::ui::{Root, icons, tokens, widgets};

pub fn panel(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let Some(doc) = root.app.openui.active_canvas() else {
        return empty_canvas_notice();
    };
    let doc_id = doc.doc_id.clone();
    let title = if doc.title.trim().is_empty() {
        "未命名画布".to_owned()
    } else {
        doc.title.clone()
    };
    let rev = doc.effective_source_revision();
    let cached = root.ui.openui.docs.get(&doc_id);
    let annotate_on = cached.is_some_and(|c| c.annotate_mode);
    let busy = root.ui.openui.patch_in_flight.contains(&doc_id);

    let doc_id_toggle = doc_id.clone();
    let doc_dto = doc.clone();
    let header = row()
        .key("canvas-header")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(tokens::S2)
        .items_center()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(text(title).font(tokens::section()).color(t.text).truncate())
                .child(widgets::caption(&format!("{} · rev {rev}", doc.library_id))),
        )
        .child(widgets::chip(
            if annotate_on { "退出批注" } else { "视觉批注" },
            annotate_on,
            move |root| {
                let port = crate::ui::openui::daemon_port(root);
                let c = root.ui.openui.ensure_doc(&doc_id_toggle, &doc_dto, port);
                c.annotate_mode = !c.annotate_mode;
            },
        ));

    // Switcher bar when multiple canvas docs exist for the active chat/work.
    let mut tabs = row().w_full().px(14.0).gap(4.0).flex_wrap();
    let canvas_docs = root.app.openui.canvas_docs();
    if canvas_docs.len() > 1 {
        for d in &canvas_docs {
            let id_c = d.doc_id.clone();
            let lbl = if d.title.trim().is_empty() { &d.doc_id } else { &d.title };
            tabs = tabs.child(widgets::chip(lbl, d.doc_id == doc_id, move |root| {
                root.app.openui.active_canvas_doc = Some(id_c.clone());
            }));
        }
    }

    let rendered = if let Some(c) = cached {
        render::render_document(root, &doc_id, c, (width - 36.0).max(160.0), true)
    } else {
        let port = crate::ui::openui::daemon_port(root);
        let mut tmp = CachedDoc::new(openo1_openui::ParseMode::OpenUiOnly, port);
        tmp.sync_from_dto(doc);
        render::render_document(root, &doc_id, &tmp, (width - 36.0).max(160.0), false)
    };

    let mut body = col()
        .key("canvas-scroll")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .padding(18.0)
        .gap(14.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(rendered);

    // Surface uncertain Edit Mode patch outcomes even after the annotation box is closed.
    if let Some(shown) = patch_review(root, &doc_id) {
        let doc_id_ack = doc_id.clone();
        body = body.child(widgets::retry_review(
            "确认补丁结果未明",
            shown,
            move |root, review| acknowledge_patch(root, &doc_id_ack, review),
        ));
    }

    // Visual-to-Source CAS annotation & atomic Edit Mode patch panel.
    if let Some(note) = root
        .app
        .openui
        .annotation
        .as_ref()
        .filter(|n| n.doc_id == doc_id)
    {
        let short_hash: String = note.expected_slice_hash.chars().take(12).collect();
        let edit_ref = cached
            .map(|c| &c.edit_draft)
            .unwrap_or(&root.ui.openui.fallback_edit);
        let doc_id_edit = doc_id.clone();
        let doc_dto_edit = doc.clone();
        let doc_id_apply = doc_id.clone();
        let panel_box = col()
            .key("canvas-annotation-cas")
            .w_full()
            .padding(tokens::S3)
            .gap(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(t.sidebar_bg)
            .border(1.0, t.accent)
            .child(
                row().w_full().items_center().gap(tokens::S2)
                    .child(icons::icon("pencil", 14.0, t.accent_text))
                    .child(widgets::caption(&format!(
                        "CAS 锚点 · {} · rev {} · {}..{} · #{short_hash}",
                        note.component_id, note.doc_revision, note.span_start, note.span_end
                    )).grow(1.0))
                    .child(icons::button("x", "取消锚点", |root| {
                        root.app.openui.annotation = None;
                    })),
            )
            .child(
                text(note.snippet.clone())
                    .font(tokens::mono())
                    .color(t.text_secondary)
                    .wrap_anywhere(),
            )
            .child(
                el().w_full()
                    .px(tokens::S2)
                    .py(6.0)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.bg)
                    .border(1.0, t.separator)
                    .child(
                        text_input(edit_ref, tokens::mono())
                            .placeholder("输入 OpenUI 补丁语句（例如 root = Text(\"新版\")）", t.text_tertiary)
                            .color(t.text)
                            .w_full()
                            .on_edit(move |root: &mut Root| {
                                let port = crate::ui::openui::daemon_port(root);
                                &mut root
                                    .ui
                                    .openui
                                    .ensure_doc(&doc_id_edit, &doc_dto_edit, port)
                                    .edit_draft
                            }),
                    ),
            )
            .child(
                row().w_full().justify_end().child(
                    widgets::button_tx(
                        if busy { "合并中…" } else { "原子合并补丁" },
                        widgets::Tone::Primary,
                        move |root, _| {
                            if !busy {
                                submit_canvas_patch(root, &doc_id_apply);
                            }
                        },
                    )
                    .disabled(busy),
                ),
            );
        body = body.child(panel_box);
    }

    let mut out = col().key("canvas-panel").w_full().h_full().min_w(0.0).child(header);
    if canvas_docs.len() > 1 {
        out = out.child(tabs);
    }
    out.child(widgets::divider()).child(body)
}
