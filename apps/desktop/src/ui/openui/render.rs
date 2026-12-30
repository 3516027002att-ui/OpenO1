//! Pure Rune component mapper for `openo1-openui` AST/evaluated values.
//!
//! Covers layout, display, forms (with all 9 OpenUI validators), controls,
//! charts (native `rune-kit` `BarChart` vertical/horizontal for single-series bars
//! and `LineChart`; Rune layout bars for multi-series grouped/stacked `BarChart`;
//! native `rune::canvas(Shape)` vector plots for `AreaChart` with non-finite gap
//! splitting, `PieChart` with full-circle polygon handling, `ScatterChart`, and
//! `RadarChart` with series legend), `AssetImage` (reusing `ui.previews`),
//! and `openo1-math` extension components (`ProofSummary`, `VerificationBadge`,
//! `CandidateList`, `EvidenceCard`, `GoalControl`).

use std::f32::consts::{PI, TAU};

use openo1_openui::{
    ComponentNode, Val, eval::validators::parse_rules_json, slice_hash, to_boolean, to_number,
    to_string_js, validate_open_url, validate_value,
};
use rune::{Color, El, LineCap, Shape, TextStyle, canvas, col, el, row, text, text_input};
use rune_kit::{BarChart, LineChart};

use crate::app::openui::CanvasSourceNote;
use crate::ui::openui::{
    CachedDoc, acknowledge_event, event_review, set_state_and_sync, trigger_action,
};
use crate::ui::{Root, icons, kit, motion, tokens, widgets};

pub fn render_document(
    root: &Root,
    doc_id: &str,
    cached: &CachedDoc,
    width: f32,
    allow_annotate: bool,
) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(format!("openui-doc-{doc_id}"))
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2);

    if let Some(Val::Component(node)) = cached.runtime.root_value() {
        wrap = wrap.child(render_component(
            root,
            doc_id,
            cached,
            node,
            width,
            allow_annotate,
            0,
        ));
    } else if let Some(val) = cached.runtime.root_value() {
        wrap = wrap.child(
            text(to_string_js(val))
                .font(tokens::body())
                .color(t.text)
                .wrap_anywhere(),
        );
    } else {
        wrap = wrap.child(widgets::caption("正在解析 OpenUI 文档…"));
    }

    // Surface non-empty deduplicated diagnostics cleanly (errors recover automatically).
    if !cached.runtime.diagnostics.is_empty() {
        let mut diag_box = col()
            .key(format!("openui-diags-{doc_id}"))
            .w_full()
            .padding(tokens::S2)
            .gap(4.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .border(1.0, t.separator);
        for (i, d) in cached.runtime.diagnostics.iter().take(4).enumerate() {
            diag_box = diag_box.child(
                text(format!("[{}] {}", d.code.as_str(), d.message))
                    .key(format!("diag-{doc_id}-{i}"))
                    .font(tokens::caption())
                    .color(if matches!(d.severity, openo1_openui::Severity::Error) {
                        t.error
                    } else {
                        t.warn
                    })
                    .wrap_anywhere(),
            );
        }
        wrap = wrap.child(diag_box);
    }

    if let Some(shown) = event_review(root, doc_id) {
        let doc_id_ack = doc_id.to_owned();
        wrap = wrap.child(widgets::retry_review(
            "确认结果未明",
            shown,
            move |root, review| acknowledge_event(root, &doc_id_ack, review),
        ));
    }

    wrap
}

fn str_prop(node: &ComponentNode, key: &str) -> Option<String> {
    node.props.get(key).map(to_string_js).filter(|s| !s.is_empty())
}

fn num_prop(node: &ComponentNode, key: &str, default: f64) -> f64 {
    node.props.get(key).map(to_number).filter(|n| n.is_finite()).unwrap_or(default)
}

fn bool_prop(node: &ComponentNode, key: &str, default: bool) -> bool {
    node.props.get(key).map(to_boolean).unwrap_or(default)
}

fn children_prop(node: &ComponentNode) -> &[Val] {
    node.props
        .get("children")
        .and_then(Val::as_array)
        .unwrap_or(&[])
}

fn render_component(
    root: &Root,
    doc_id: &str,
    cached: &CachedDoc,
    node: &ComponentNode,
    width: f32,
    allow_annotate: bool,
    depth: usize,
) -> El {
    if depth > 48 {
        return widgets::caption("嵌套层级超过渲染上限");
    }
    let t = tokens::tokens();
    let key = format!("oui-{doc_id}-{}", node.id);

    let inner = match node.name.as_str() {
        "Stack" => {
            let dir = str_prop(node, "direction").unwrap_or_else(|| "vertical".into());
            let gap = num_prop(node, "gap", 10.0).clamp(0.0, 48.0) as f32;
            let mut container = if dir == "horizontal" {
                row().key(key.clone()).w_full().min_w(0.0).gap(gap).flex_wrap().items_center()
            } else {
                col().key(key.clone()).w_full().min_w(0.0).gap(gap)
            };
            for ch in children_prop(node) {
                container = container.child(render_val_child(root, doc_id, cached, ch, width, allow_annotate, depth + 1));
            }
            container
        }
        "Card" => {
            let mut c = col()
                .key(key.clone())
                .w_full()
                .min_w(0.0)
                .padding(tokens::S3)
                .gap(tokens::S2)
                .radius(tokens::RADIUS_MD)
                .fill(t.card)
                .border(1.0, t.separator)
                .motion(motion::container());
            if let Some(title) = str_prop(node, "title") {
                c = c.child(text(title).font(tokens::section()).color(t.text).wrap_anywhere());
            }
            if let Some(sub) = str_prop(node, "subtitle") {
                c = c.child(widgets::caption(&sub).wrap_anywhere());
            }
            for ch in children_prop(node) {
                c = c.child(render_val_child(root, doc_id, cached, ch, (width - 24.0).max(80.0), allow_annotate, depth + 1));
            }
            c
        }
        "Collapsible" => {
            let title = str_prop(node, "title").unwrap_or_else(|| "展开".into());
            let default_open = bool_prop(node, "open", false);
            let is_open = if cached.collapsed.contains(&node.id) {
                !default_open
            } else {
                default_open
            };
            let doc_id_c = doc_id.to_owned();
            let nid = node.id.clone();
            let mut wrap = col()
                .key(key.clone())
                .w_full()
                .radius(tokens::RADIUS_MD)
                .border(1.0, t.separator)
                .fill(t.card);
            wrap = wrap.child(
                row()
                    .role("button")
                    .label(&title)
                    .focusable(true)
                    .w_full()
                    .px(tokens::S3)
                    .py(tokens::S2)
                    .items_center()
                    .gap(tokens::S2)
                    .press(t.press_overlay)
                    .child(icons::icon(if is_open { "chevron-down" } else { "chevron-right" }, 14.0, t.text_tertiary))
                    .child(text(title).font(tokens::body()).color(t.text).grow(1.0).truncate())
                    .on_press(move |root: &mut Root| {
                        if let Some(doc) = root.ui.openui.docs.get_mut(&doc_id_c) {
                            if !doc.collapsed.remove(&nid) {
                                doc.collapsed.insert(nid.clone());
                            }
                        } else if let Ok(mut cache) = root.ui.openui.inline_docs.lock()
                            && let Some(doc) = cache.get_mut(&doc_id_c)
                            && !doc.collapsed.remove(&nid)
                        {
                            doc.collapsed.insert(nid.clone());
                        }
                    }),
            );
            if is_open {
                let mut body = col().w_full().px(tokens::S3).pb(tokens::S3).gap(tokens::S2);
                for ch in children_prop(node) {
                    body = body.child(render_val_child(root, doc_id, cached, ch, (width - 24.0).max(80.0), allow_annotate, depth + 1));
                }
                wrap = wrap.child(motion::accordion_body(body));
            }
            wrap
        }
        "Accordion" => {
            let mut list = col().key(key.clone()).w_full().gap(tokens::S1);
            if let Some(items) = node.props.get("items").and_then(Val::as_array) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(obj) = item.as_obj() {
                        let title = obj.get("title").map(to_string_js).unwrap_or_else(|| format!("项 {}", i + 1));
                        let body = obj.get("content").map(to_string_js).unwrap_or_default();
                        list = list.child(
                            col()
                                .key(format!("{key}-acc-{i}"))
                                .w_full()
                                .padding(tokens::S2)
                                .radius(tokens::RADIUS_SM)
                                .border(1.0, t.separator)
                                .fill(t.sidebar_bg)
                                .child(text(title).font(tokens::body()).color(t.text))
                                .child(text(body).font(tokens::caption()).color(t.text_secondary).wrap_anywhere()),
                        );
                    }
                }
            }
            list
        }
        "Callout" => {
            let msg = str_prop(node, "message").unwrap_or_default();
            let tone = str_prop(node, "tone").unwrap_or_else(|| "info".into());
            let (bg, fg) = match tone.as_str() {
                "error" => (t.diff_del_bg, t.diff_del_fg),
                "warning" => (t.sidebar_bg, t.warn),
                "success" => (t.diff_add_bg, t.diff_add_fg),
                _ => (t.accent_soft, t.text),
            };
            let mut box_el = col()
                .key(key.clone())
                .w_full()
                .padding(tokens::S3)
                .gap(4.0)
                .radius(tokens::RADIUS_SM)
                .fill(bg);
            if let Some(title) = str_prop(node, "title") {
                box_el = box_el.child(text(title).font(tokens::body()).color(fg));
            }
            box_el.child(text(msg).font(tokens::caption()).color(fg).wrap_anywhere())
        }
        "Divider" => widgets::divider(),
        "Heading" => {
            let label = str_prop(node, "text").unwrap_or_default();
            let level = num_prop(node, "level", 2.0).clamp(1.0, 4.0) as u8;
            let size = match level {
                1 => 20.0,
                2 => 16.0,
                3 => 14.0,
                _ => 13.0,
            };
            text(label)
                .key(key.clone())
                .font(TextStyle::new(size, 650.0).lh(size * 1.4))
                .color(t.text)
                .wrap_anywhere()
        }
        "Text" => {
            let label = str_prop(node, "text").unwrap_or_default();
            let color = match str_prop(node, "tone").as_deref() {
                Some("muted") => t.text_secondary,
                Some("accent") => t.accent_text,
                Some("error") => t.error,
                _ => t.text,
            };
            text(label).key(key.clone()).font(tokens::body()).color(color).wrap_anywhere()
        }
        "Badge" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let (bg, fg) = match str_prop(node, "tone").as_deref() {
                Some("accent") => (t.accent_soft, t.accent_text),
                Some("success") => (t.diff_add_bg, t.diff_add_fg),
                Some("warning") => (t.sidebar_bg, t.warn),
                Some("error") => (t.diff_del_bg, t.diff_del_fg),
                _ => (t.sidebar_bg, t.text_secondary),
            };
            row()
                .key(key.clone())
                .px(8.0)
                .py(2.0)
                .radius(tokens::RADIUS_PILL)
                .fill(bg)
                .child(text(label).font(tokens::caption()).color(fg))
        }
        "Markdown" => {
            let content = str_prop(node, "content").unwrap_or_default();
            kit::markdown_block(&key, &content, width.max(120.0), false, false)
        }
        "CodeView" => {
            let code = str_prop(node, "code").unwrap_or_default();
            let lang = str_prop(node, "language").unwrap_or_else(|| "text".into());
            col()
                .key(key.clone())
                .w_full()
                .padding(tokens::S2)
                .gap(4.0)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .border(1.0, t.separator)
                .child(widgets::caption(&lang))
                .child(text(code).font(tokens::mono()).color(t.text).wrap_anywhere())
        }
        "Metric" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let val = node.props.get("value").cloned().unwrap_or(Val::Null);
            let value_el = if let Val::Num(n) = val {
                kit::rolling_number(kit::neutral_kit(), &format!("{key}-num"), n, TextStyle::new(22.0, 650.0).lh(28.0), t.text)
            } else {
                text(to_string_js(&val)).font(TextStyle::new(22.0, 650.0).lh(28.0)).color(t.text)
            };
            let mut m = col()
                .key(key.clone())
                .padding(tokens::S3)
                .gap(4.0)
                .radius(tokens::RADIUS_MD)
                .fill(t.sidebar_bg)
                .border(1.0, t.separator)
                .child(widgets::caption(&label))
                .child(value_el);
            if let Some(delta) = str_prop(node, "delta") {
                m = m.child(text(delta).font(tokens::caption()).color(t.accent_text));
            }
            m
        }
        "DescriptionList" => {
            let mut list = col().key(key.clone()).w_full().gap(6.0);
            if let Some(items) = node.props.get("items").and_then(Val::as_array) {
                for item in items {
                    if let Some(obj) = item.as_obj() {
                        let k = obj.get("label").or_else(|| obj.get("key")).map(to_string_js).unwrap_or_default();
                        let v = obj.get("value").map(to_string_js).unwrap_or_default();
                        list = list.child(widgets::kv(&k, &v));
                    }
                }
            }
            list
        }
        "List" => {
            let mut list = col().key(key.clone()).w_full().gap(tokens::S1);
            if let Some(items) = node.props.get("items").and_then(Val::as_array) {
                for item in items {
                    list = list.child(render_val_child(root, doc_id, cached, item, width, allow_annotate, depth + 1));
                }
            }
            list
        }
        "ListRow" => {
            let title = str_prop(node, "title").unwrap_or_default();
            let mut r = row()
                .key(key.clone())
                .w_full()
                .px(tokens::S2)
                .py(6.0)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg);
            let mut left = col().grow(1.0).min_w(0.0).child(text(title).font(tokens::body()).color(t.text).truncate());
            if let Some(sub) = str_prop(node, "subtitle") {
                left = left.child(widgets::caption(&sub).truncate());
            }
            r = r.child(left);
            if let Some(meta) = str_prop(node, "meta") {
                r = r.child(widgets::caption(&meta));
            }
            r
        }
        "Steps" => {
            // Vertical progression timeline (distinct from video editor Timeline).
            let mut wrap = col().key(key.clone()).w_full().gap(tokens::S2);
            if let Some(items) = node.props.get("items").and_then(Val::as_array) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(obj) = item.as_obj() {
                        let title = obj.get("title").map(to_string_js).unwrap_or_else(|| format!("步骤 {}", i + 1));
                        let desc = obj.get("description").map(to_string_js).unwrap_or_default();
                        let done = obj.get("done").map(to_boolean).unwrap_or(false);
                        wrap = wrap.child(
                            row()
                                .key(format!("{key}-step-{i}"))
                                .w_full()
                                .gap(tokens::S2)
                                .items_center()
                                .child(
                                    el().w(18.0).h(18.0).center().radius(9.0)
                                        .fill(if done { t.accent } else { t.sidebar_bg })
                                        .border(1.0, if done { t.accent } else { t.separator })
                                        .child(text(format!("{}", i + 1)).font(tokens::caption()).color(if done { Color::WHITE } else { t.text_secondary })),
                                )
                                .child(
                                    col().grow(1.0).min_w(0.0)
                                        .child(text(title).font(tokens::body()).color(t.text))
                                        .child(widgets::caption(&desc).wrap_anywhere()),
                                ),
                        );
                    }
                }
            }
            wrap
        }
        "Table" => render_table(&key, node),
        "AssetImage" => render_asset_image(root, &key, node),
        "ImageGallery" => {
            let mut grid = row().key(key.clone()).w_full().gap(tokens::S2).flex_wrap();
            if let Some(imgs) = node.props.get("images").and_then(Val::as_array) {
                for (i, img) in imgs.iter().enumerate() {
                    if let Some(obj) = img.as_obj() {
                        let aid = obj.get("artifact_id").map(to_string_js).unwrap_or_default();
                        grid = grid.child(render_artifact_thumb(root, &format!("{key}-img-{i}"), &aid, obj.get("alt").map(to_string_js)));
                    }
                }
            }
            grid
        }
        "Progress" => {
            let pct = num_prop(node, "value", 0.0).clamp(0.0, 100.0) as f32;
            let label = str_prop(node, "label");
            let mut wrap = col().key(key.clone()).w_full().gap(4.0);
            if let Some(l) = label {
                wrap = wrap.child(row().w_full().child(widgets::caption(&l).grow(1.0)).child(widgets::caption(&format!("{pct:.0}%"))));
            }
            wrap.child(
                el().w_full().h(6.0).radius(3.0).fill(t.sidebar_bg)
                    .child(el().w(((width - 8.0).max(40.0)) * (pct / 100.0)).h(6.0).radius(3.0).fill(t.accent)),
            )
        }
        "ProgressCircle" => {
            let pct = num_prop(node, "value", 0.0).clamp(0.0, 100.0);
            row()
                .key(key.clone())
                .gap(tokens::S2)
                .items_center()
                .child(el().w(28.0).h(28.0).center().radius(14.0).border(2.0, t.accent).child(text(format!("{pct:.0}")).font(tokens::caption()).color(t.accent_text)))
                .child(widgets::caption(&str_prop(node, "label").unwrap_or_else(|| "进度".into())))
        }
        "Skeleton" => el()
            .key(key.clone())
            .w_full()
            .h(num_prop(node, "height", 20.0).clamp(8.0, 240.0) as f32)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg),
        "Spinner" => row()
            .key(key.clone())
            .gap(tokens::S2)
            .items_center()
            .child(icons::icon("refresh-cw", 14.0, t.accent_text))
            .child(widgets::caption(&str_prop(node, "label").unwrap_or_else(|| "加载中…".into()))),
        "Button" => {
            let label = str_prop(node, "label").unwrap_or_else(|| "操作".into());
            let tone = match str_prop(node, "tone").as_deref() {
                Some("primary") => widgets::Tone::Primary,
                Some("danger") => widgets::Tone::Danger,
                Some("ghost") => widgets::Tone::Ghost,
                _ => widgets::Tone::Secondary,
            };
            let disabled = bool_prop(node, "disabled", false);
            let action = node.props.get("onClick").and_then(|v| match v {
                Val::Action(a) => Some((**a).clone()),
                _ => None,
            });
            let doc_id_c = doc_id.to_owned();
            widgets::button_tx(&label, tone, move |root, tx| {
                if !disabled && let Some(act) = &action {
                    trigger_action(root, &doc_id_c, act.clone(), tx);
                }
            })
            .key(key.clone())
            .disabled(disabled)
        }
        "Link" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let url = str_prop(node, "url").unwrap_or_default();
            let safe = validate_open_url(&url, crate::ui::openui::daemon_port(root)).is_ok();
            let url_c = url.clone();
            el().key(key.clone())
                .role("button")
                .label(&label)
                .focusable(true)
                .child(text(if safe { label } else { format!("{label} (已拦截不安全协议)") }).font(tokens::body()).color(if safe { t.accent_text } else { t.error }))
                .on_press(move |root: &mut Root| {
                    if safe {
                        root.app.toast(crate::app::ToastKind::Info, format!("外链地址：{url_c}"));
                    } else {
                        root.app.toast(crate::app::ToastKind::Error, "已拦截非 http/https 链接");
                    }
                })
        }
        "CopyButton" => {
            let content = str_prop(node, "text").unwrap_or_default();
            let label = str_prop(node, "label").unwrap_or_else(|| "复制".into());
            widgets::button_tx(&label, widgets::Tone::Secondary, move |root, tx| {
                tx.copy(content.clone());
                root.app.toast(crate::app::ToastKind::Success, "已复制");
            })
            .key(key.clone())
        }
        "Form" => {
            let mut form = col()
                .key(key.clone())
                .w_full()
                .padding(tokens::S3)
                .gap(tokens::S2)
                .radius(tokens::RADIUS_MD)
                .fill(t.card)
                .border(1.0, t.separator);
            if let Some(title) = str_prop(node, "title") {
                form = form.child(text(title).font(tokens::section()).color(t.text));
            }
            for ch in children_prop(node) {
                form = form.child(render_val_child(root, doc_id, cached, ch, (width - 24.0).max(80.0), allow_annotate, depth + 1));
            }
            if let Some(Val::Action(act)) = node.props.get("onSubmit") {
                let act_c = (**act).clone();
                let doc_id_c = doc_id.to_owned();
                let submit_label = str_prop(node, "submitLabel").unwrap_or_else(|| "提交".into());
                form = form.child(widgets::button_tx(&submit_label, widgets::Tone::Primary, move |root, tx| {
                    trigger_action(root, &doc_id_c, act_c.clone(), tx);
                }));
            }
            form
        }
        "FormControl" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let mut wrap = col().key(key.clone()).w_full().gap(4.0);
            wrap = wrap.child(text(label).font(tokens::caption()).color(t.text_secondary));
            for ch in children_prop(node) {
                wrap = wrap.child(render_val_child(root, doc_id, cached, ch, width, allow_annotate, depth + 1));
            }
            let explicit_err = str_prop(node, "error");
            let rule_err = node.props.get("rules").and_then(|rv| {
                let json = rv.to_json();
                let obj = json.as_object()?;
                let rules = parse_rules_json(obj);
                let val = node.props.get("value").unwrap_or(&Val::Null);
                validate_value(val, &rules).into_iter().next().map(|i| i.message)
            });
            if let Some(err_msg) = explicit_err.or(rule_err) {
                wrap = wrap.child(text(err_msg).font(tokens::caption()).color(t.error));
            }
            wrap
        }
        "TextInput" | "TextArea" | "NumberField" => {
            let field_key = format!("input:{}", node.id);
            let label = str_prop(node, "label");
            let placeholder = str_prop(node, "placeholder").unwrap_or_else(|| "请输入…".into());
            let initial_val = node
                .props
                .get("value")
                .filter(|v| !v.is_null())
                .map(to_string_js)
                .unwrap_or_default();
            let mut wrap = col().key(key.clone()).w_full().gap(4.0);
            if let Some(l) = label {
                wrap = wrap.child(widgets::caption(&l));
            }
            let edit_ref = root.ui.openui.input_ref(doc_id, &field_key, cached);
            let doc_id_c = doc_id.to_owned();
            let fk_c = field_key.clone();
            let init_c = initial_val;
            let input_el = text_input(edit_ref, tokens::body())
                .placeholder(&placeholder, t.text_tertiary)
                .color(t.text)
                .w_full()
                .on_edit(move |root: &mut Root| {
                    root.ui.openui.input_mut(&doc_id_c, &fk_c, &init_c)
                });
            wrap.child(
                el().w_full()
                    .px(tokens::S2)
                    .py(6.0)
                    .radius(tokens::RADIUS_SM)
                    .border(1.0, t.separator)
                    .fill(t.bg)
                    .child(input_el),
            )
        }
        "Checkbox" | "Switch" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let checked = bool_prop(node, "checked", false);
            let action = node.props.get("onChange").and_then(|v| match v {
                Val::Action(a) => Some((**a).clone()),
                _ => None,
            });
            let doc_id_c = doc_id.to_owned();
            let state_key = node
                .state_bindings
                .get("checked")
                .cloned()
                .unwrap_or_else(|| format!("$toggle_{}", node.id));
            row()
                .key(key.clone())
                .role("checkbox")
                .checked(checked)
                .focusable(true)
                .gap(tokens::S2)
                .items_center()
                .press(t.press_overlay)
                .child(
                    el().w(18.0).h(18.0).radius(4.0)
                        .fill(if checked { t.accent } else { t.bg })
                        .border(1.0, if checked { t.accent } else { t.separator })
                        .center()
                        .child(text(if checked { "✓" } else { "" }).font(tokens::caption()).color(Color::WHITE)),
                )
                .child(text(label).font(tokens::body()).color(t.text))
                .on_press(move |root: &mut Root, tx: &mut rune::Tx| {
                    set_state_and_sync(root, &doc_id_c, &state_key, Val::Bool(!checked), tx);
                    if let Some(act) = &action {
                        trigger_action(root, &doc_id_c, act.clone(), tx);
                    }
                })
        }
        "Slider" => {
            let label = str_prop(node, "label").unwrap_or_default();
            let min = num_prop(node, "min", 0.0);
            let max = num_prop(node, "max", 100.0).max(min + 1.0);
            let step = num_prop(node, "step", 1.0).max(0.01);
            let value = num_prop(node, "value", min).clamp(min, max);
            let ratio = ((value - min) / (max - min)) as f32;
            let doc_id_c = doc_id.to_owned();
            let dec_val = (value - step).max(min);
            let inc_val = (value + step).min(max);
            let sk = node
                .state_bindings
                .get("value")
                .cloned()
                .unwrap_or_else(|| format!("$slider_{}", node.id));
            let sk2 = sk.clone();
            let doc_id_c2 = doc_id_c.clone();
            let action = node.props.get("onChange").and_then(|v| match v {
                Val::Action(a) => Some((**a).clone()),
                _ => None,
            });
            let action2 = action.clone();
            col()
                .key(key.clone())
                .w_full()
                .gap(4.0)
                .child(row().w_full().child(widgets::caption(&label).grow(1.0)).child(widgets::mono(&format!("{value:.1}"))))
                .child(
                    row().w_full().gap(tokens::S2).items_center()
                        .child(widgets::button_tx("-", widgets::Tone::Ghost, move |root, tx| {
                            set_state_and_sync(root, &doc_id_c, &sk, Val::Num(dec_val), tx);
                            if let Some(act) = &action {
                                trigger_action(root, &doc_id_c, act.clone(), tx);
                            }
                        }))
                        .child(
                            el().grow(1.0).h(6.0).radius(3.0).fill(t.sidebar_bg)
                                .child(el().w(((width - 96.0).max(40.0)) * ratio).h(6.0).radius(3.0).fill(t.accent)),
                        )
                        .child(widgets::button_tx("+", widgets::Tone::Ghost, move |root, tx| {
                            set_state_and_sync(root, &doc_id_c2, &sk2, Val::Num(inc_val), tx);
                            if let Some(act) = &action2 {
                                trigger_action(root, &doc_id_c2, act.clone(), tx);
                            }
                        })),
                )
        }
        "RadioGroup" | "SegmentedControl" | "Select" => {
            let current = str_prop(node, "value").unwrap_or_default();
            let doc_id_c = doc_id.to_owned();
            let sk = node
                .state_bindings
                .get("value")
                .cloned()
                .unwrap_or_else(|| format!("$choice_{}", node.id));
            let action = node.props.get("onChange").and_then(|v| match v {
                Val::Action(a) => Some((**a).clone()),
                _ => None,
            });
            let mut r = row().key(key.clone()).w_full().gap(4.0).flex_wrap();
            if let Some(opts) = node.props.get("options").and_then(Val::as_array) {
                for (i, opt) in opts.iter().enumerate() {
                    let lbl = to_string_js(opt);
                    let selected = lbl == current;
                    let sk_c = sk.clone();
                    let d_c = doc_id_c.clone();
                    let val_c = lbl.clone();
                    let act_c = action.clone();
                    r = r.child(
                        widgets::chip_tx(&lbl, selected, move |root: &mut Root, tx: &mut rune::Tx| {
                            set_state_and_sync(root, &d_c, &sk_c, Val::str(val_c.clone()), tx);
                            if let Some(act) = &act_c {
                                trigger_action(root, &d_c, act.clone(), tx);
                            }
                        })
                        .key(format!("{key}-opt-{i}")),
                    );
                }
            }
            r
        }
        "TabStrip" => {
            let current = cached
                .active_tabs
                .get(&node.id)
                .cloned()
                .or_else(|| str_prop(node, "value"))
                .unwrap_or_default();
            let sk = node.state_bindings.get("value").cloned();
            let action = node.props.get("onChange").and_then(|v| match v {
                Val::Action(a) => Some((**a).clone()),
                _ => None,
            });
            let mut bar = row().key(key.clone()).role("tablist").w_full().gap(4.0).flex_wrap();
            if let Some(tabs) = node.props.get("tabs").and_then(Val::as_array) {
                for (i, tab) in tabs.iter().enumerate() {
                    let lbl = tab
                        .as_obj()
                        .and_then(|m| m.get("label"))
                        .map(to_string_js)
                        .unwrap_or_else(|| to_string_js(tab));
                    let selected = lbl == current || (current.is_empty() && i == 0);
                    let d_c = doc_id.to_owned();
                    let nid = node.id.clone();
                    let lbl_c = lbl.clone();
                    let sk_c = sk.clone();
                    let act_c = action.clone();
                    bar = bar.child(
                        widgets::tab_chip_tx(&lbl, selected, move |root: &mut Root, tx: &mut rune::Tx| {
                            if let Some(doc) = root.ui.openui.docs.get_mut(&d_c) {
                                doc.active_tabs.insert(nid.clone(), lbl_c.clone());
                            } else if let Ok(mut cache) = root.ui.openui.inline_docs.lock()
                                && let Some(doc) = cache.get_mut(&d_c)
                            {
                                doc.active_tabs.insert(nid.clone(), lbl_c.clone());
                            }
                            if let Some(var) = &sk_c {
                                set_state_and_sync(root, &d_c, var, Val::str(lbl_c.clone()), tx);
                            }
                            if let Some(act) = &act_c {
                                trigger_action(root, &d_c, act.clone(), tx);
                            }
                        })
                        .key(format!("{key}-tab-{i}")),
                    );
                }
            }
            bar
        }
        // Charts (`rune-kit` BarChart/LineChart + `rune::canvas(Shape)` vector plots)
        "BarChart" => render_bar_chart(&key, node, width),
        "LineChart" => render_line_chart(&key, node),
        "AreaChart" => render_area_chart(&key, node),
        "PieChart" => render_pie_chart(&key, node),
        "ScatterChart" => render_scatter_chart(&key, node),
        "RadarChart" => render_radar_chart(&key, node),
        // `openo1-math` extension components
        "ProofSummary" => render_proof_summary(&key, node),
        "VerificationBadge" => render_verification_badge(&key, node),
        "CandidateList" => render_candidate_list(&key, node),
        "EvidenceCard" => render_evidence_card(&key, node),
        "GoalControl" => render_goal_control(doc_id, &key, node),
        other => col()
            .key(key.clone())
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .border(1.0, t.separator)
            .child(widgets::caption(&format!("未映射组件：{other}"))),
    };

    if allow_annotate && cached.annotate_mode {
        let is_selected = root
            .app
            .openui
            .annotation
            .as_ref()
            .is_some_and(|n| n.doc_id == doc_id && n.component_id == node.id);
        let doc_id_c = doc_id.to_owned();
        let comp_id_c = node.id.clone();
        let rev = root
            .app
            .openui
            .documents
            .get(doc_id)
            .map_or(cached.source_revision.max(cached.revision), |d| {
                d.effective_source_revision()
            });
        let span = node.span;
        let snippet = span
            .slice(cached.runtime.parser.raw_source())
            .unwrap_or("")
            .to_owned();
        let expected_hash = slice_hash(&snippet);
        return el()
            .key(format!("annotate-{key}"))
            .w_full()
            .padding(2.0)
            .radius(tokens::RADIUS_SM)
            .border(1.5, if is_selected { t.accent } else { t.separator })
            .child(inner)
            .on_press(move |root: &mut Root| {
                root.app.openui.annotation = Some(CanvasSourceNote {
                    doc_id: doc_id_c.clone(),
                    doc_revision: rev,
                    component_id: comp_id_c.clone(),
                    expected_slice_hash: expected_hash.clone(),
                    span_start: span.start,
                    span_end: span.end,
                    snippet: snippet.clone(),
                });
            });
    }

    inner
}

fn render_val_child(
    root: &Root,
    doc_id: &str,
    cached: &CachedDoc,
    val: &Val,
    width: f32,
    allow_annotate: bool,
    depth: usize,
) -> El {
    match val {
        Val::Component(c) => render_component(root, doc_id, cached, c, width, allow_annotate, depth),
        other => text(to_string_js(other))
            .font(tokens::body())
            .color(tokens::tokens().text)
            .wrap_anywhere(),
    }
}

fn render_table(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .radius(tokens::RADIUS_MD)
        .border(1.0, t.separator)
        .fill(t.card);
    if let Some(title) = str_prop(node, "title") {
        wrap = wrap.child(row().w_full().px(tokens::S3).py(tokens::S2).child(text(title).font(tokens::body()).color(t.text)));
    }
    let cols: Vec<(String, String)> = node
        .props
        .get("columns")
        .and_then(Val::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let obj = c.as_obj()?;
                    let k = obj.get("key").or_else(|| obj.get("field")).map(to_string_js)?;
                    let label = obj.get("label").or_else(|| obj.get("title")).map(to_string_js).unwrap_or_else(|| k.clone());
                    Some((k, label))
                })
                .collect()
        })
        .unwrap_or_default();
    if !cols.is_empty() {
        let mut hdr = row().w_full().px(tokens::S3).py(6.0).gap(tokens::S2).fill(t.sidebar_bg);
        for (_, label) in &cols {
            hdr = hdr.child(text(label.clone()).font(tokens::caption()).color(t.text_secondary).grow(1.0).truncate());
        }
        wrap = wrap.child(hdr);
    }
    if let Some(rows) = node.props.get("rows").and_then(Val::as_array) {
        for (i, r) in rows.iter().take(100).enumerate() {
            if let Some(obj) = r.as_obj() {
                let mut line = row().key(format!("{key}-r-{i}")).w_full().px(tokens::S3).py(6.0).gap(tokens::S2);
                for (ck, _) in &cols {
                    let cell = obj.get(ck).map(to_string_js).unwrap_or_default();
                    line = line.child(text(cell).font(tokens::caption()).color(t.text).grow(1.0).truncate());
                }
                wrap = wrap.child(widgets::divider()).child(line);
            }
        }
    }
    wrap
}

fn render_asset_image(root: &Root, key: &str, node: &ComponentNode) -> El {
    let aid = str_prop(node, "artifact_id").unwrap_or_default();
    render_artifact_thumb(root, key, &aid, str_prop(node, "alt").or_else(|| str_prop(node, "caption")))
}

fn render_artifact_thumb(root: &Root, key: &str, artifact_id: &str, alt: Option<String>) -> El {
    let t = tokens::tokens();
    let mut wrap = col().key(key.to_owned()).gap(4.0).padding(tokens::S2).radius(tokens::RADIUS_SM).border(1.0, t.separator).fill(t.sidebar_bg);
    if let Some(img) = root.ui.previews.get(artifact_id) {
        wrap = wrap.child(
            el().size(160.0, 120.0)
                .radius(tokens::RADIUS_SM)
                .pixels_fit(img.pixels(), rune::SurfaceFit::Fit),
        );
    } else {
        wrap = wrap.child(
            row().gap(tokens::S1).items_center()
                .child(icons::icon("file", 14.0, t.text_tertiary))
                .child(widgets::caption(&format!("资源图片 {artifact_id}"))),
        );
    }
    if let Some(caption) = alt {
        wrap = wrap.child(widgets::caption(&caption));
    }
    wrap
}

fn chart_palette(idx: usize) -> Color {
    let t = tokens::tokens();
    const COLORS: &[[u8; 3]] = &[
        [59, 130, 246],
        [16, 185, 129],
        [245, 158, 11],
        [239, 68, 68],
        [139, 92, 246],
        [6, 182, 212],
    ];
    if idx == 0 {
        return t.accent;
    }
    let [r, g, b] = COLORS[idx % COLORS.len()];
    Color::srgba_u8(r, g, b, 255)
}

fn extract_chart_series(node: &ComponentNode) -> (Vec<String>, Vec<(String, Vec<f32>)>) {
    let labels: Vec<String> = node
        .props
        .get("labels")
        .and_then(Val::as_array)
        .map(|arr| arr.iter().map(to_string_js).collect())
        .unwrap_or_default();

    if let Some(series_arr) = node.props.get("series").and_then(Val::as_array) {
        let mut series = Vec::new();
        for (i, s) in series_arr.iter().enumerate() {
            if let Some(obj) = s.as_obj() {
                let name = obj
                    .get("category")
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("label"))
                    .map(to_string_js)
                    .unwrap_or_else(|| format!("序列 {}", i + 1));
                let vals = obj
                    .get("values")
                    .or_else(|| obj.get("data"))
                    .and_then(Val::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| {
                                let n = to_number(v);
                                if n.is_finite() { n as f32 } else { f32::NAN }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                series.push((name, vals));
            }
        }
        return (labels, series);
    }

    if let Some(arr) = node.props.get("data").and_then(Val::as_array) {
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for v in arr {
            if let Some(obj) = v.as_obj() {
                let lbl = obj
                    .get("label")
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("x"))
                    .map(to_string_js)
                    .unwrap_or_default();
                let val = obj
                    .get("value")
                    .or_else(|| obj.get("y"))
                    .map(to_number)
                    .filter(|n| n.is_finite())
                    .unwrap_or(0.0) as f32;
                xs.push(lbl);
                ys.push(val);
            }
        }
        return (if labels.is_empty() { xs } else { labels }, vec![("数值".into(), ys)]);
    }

    (labels, Vec::new())
}

fn render_bar_chart(key: &str, node: &ComponentNode, width: f32) -> El {
    let t = tokens::tokens();
    let mode = str_prop(node, "mode").unwrap_or_else(|| "vertical".into());
    let title = str_prop(node, "title");
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    if let Some(ref tt) = title {
        wrap = wrap.child(text(tt.clone()).font(tokens::body()).color(t.text));
    }

    let (labels, series) = extract_chart_series(node);
    // Single-series vertical/horizontal bars use native `rune-kit` `BarChart`.
    if series.len() <= 1 && !matches!(mode.as_str(), "grouped" | "stacked") {
        let vals = series.first().map(|(_, v)| v.as_slice()).unwrap_or(&[]);
        let mut chart = BarChart::new(format!("{key}-rk-bar"))
            .color(t.accent)
            .height(150.0);
        if let Some(ref tt) = title {
            chart = chart.label(tt.clone());
        }
        if mode == "horizontal" {
            chart = chart.horizontal();
        }
        for (i, v) in vals.iter().enumerate() {
            let lbl = labels.get(i).cloned().unwrap_or_else(|| format!("{}", i + 1));
            chart = chart.bar(lbl, *v);
        }
        return wrap.child(chart.build(kit::neutral_kit()));
    }

    // Multi-series grouped/stacked fallback using Rune layout bars (native `BarChart` is single-series).
    let count = labels
        .len()
        .max(series.iter().map(|(_, vs)| vs.len()).max().unwrap_or(0));
    let max_val = if mode == "stacked" {
        (0..count)
            .map(|i| {
                series
                    .iter()
                    .map(|(_, vs)| vs.get(i).copied().unwrap_or(0.0).max(0.0))
                    .sum::<f32>()
            })
            .fold(1.0_f32, f32::max)
    } else {
        series
            .iter()
            .flat_map(|(_, vs)| vs.iter().copied())
            .filter(|v| v.is_finite())
            .fold(1.0_f32, |acc, v| acc.max(v.max(0.0)))
    };
    let track_w = (width - 130.0).max(80.0);
    let mut legend = row().w_full().gap(tokens::S2).flex_wrap();
    for (si, (name, _)) in series.iter().enumerate() {
        legend = legend.child(
            row()
                .gap(4.0)
                .items_center()
                .child(el().w(8.0).h(8.0).radius(2.0).fill(chart_palette(si)))
                .child(widgets::caption(name)),
        );
    }
    wrap = wrap.child(legend);
    for i in 0..count {
        let lbl = labels
            .get(i)
            .cloned()
            .unwrap_or_else(|| format!("{}", i + 1));
        let mut group = if mode == "stacked" {
            row().w(track_w).h(12.0).radius(4.0).fill(t.sidebar_bg)
        } else {
            col().w(track_w).gap(2.0)
        };
        for (si, (_, vs)) in series.iter().enumerate() {
            let v = vs.get(i).copied().unwrap_or(0.0).max(0.0);
            let w = (track_w * (v / max_val)).max(if v > 0.0 { 2.0 } else { 0.0 });
            let seg = el()
                .w(w)
                .h(if mode == "stacked" { 12.0 } else { 6.0 })
                .radius(2.0)
                .fill(chart_palette(si));
            group = group.child(seg);
        }
        wrap = wrap.child(
            row()
                .key(format!("{key}-mb-{i}"))
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(text(lbl).font(tokens::caption()).color(t.text_secondary).w(64.0).truncate())
                .child(group),
        );
    }
    wrap.child(widgets::caption(&format!("多序列柱状图 · {mode}")))
}

fn render_line_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let title = str_prop(node, "title");
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    if let Some(ref tt) = title {
        wrap = wrap.child(text(tt.clone()).font(tokens::body()).color(t.text));
    }
    let (labels, series) = extract_chart_series(node);
    let mut chart = LineChart::new(format!("{key}-rk-line"))
        .labels(labels)
        .height(150.0);
    if let Some(ref tt) = title {
        chart = chart.label(tt.clone());
    }
    for (si, (name, vals)) in series.into_iter().enumerate() {
        chart = chart.series_colored(name, vals, chart_palette(si));
    }
    wrap.child(chart.build(kit::neutral_kit()))
}

fn render_area_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    if let Some(title) = str_prop(node, "title") {
        wrap = wrap.child(text(title).font(tokens::body()).color(t.text));
    }
    let (labels, series) = extract_chart_series(node);
    let n = series.iter().map(|(_, v)| v.len()).max().unwrap_or(0).max(labels.len());
    let (min_v, max_v) = series
        .iter()
        .flat_map(|(_, vs)| vs.iter().copied())
        .filter(|v| v.is_finite())
        .fold((0.0_f32, 1.0_f32), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let span = (max_v - min_v).max(1e-3);
    let (vw, vh) = (320.0_f32, 120.0_f32);
    let mut shape = Shape::new().line([0.0, vh], [vw, vh], 1.0, LineCap::Butt, t.separator);
    for (si, (_, vs)) in series.iter().enumerate() {
        if vs.is_empty() {
            continue;
        }
        let color = chart_palette(si);
        // Split into contiguous finite runs so NaN/null values leave gaps instead of bridging.
        let mut start = 0usize;
        for run in vs.split(|v| !v.is_finite()) {
            let run_start = start;
            start += run.len() + 1;
            if run.is_empty() {
                continue;
            }
            let pts: Vec<[f32; 2]> = run
                .iter()
                .enumerate()
                .map(|(j, v)| {
                    let i = run_start + j;
                    let x = if n <= 1 { vw * 0.5 } else { i as f32 / (n - 1) as f32 * vw };
                    let y = vh - ((*v - min_v) / span) * (vh - 10.0) - 4.0;
                    [x, y]
                })
                .collect();
            if pts.len() >= 2 {
                let mut poly = Vec::with_capacity(pts.len() + 2);
                poly.push([pts[0][0], vh]);
                poly.extend_from_slice(&pts);
                poly.push([pts[pts.len() - 1][0], vh]);
                shape = shape.fill(poly, color.alpha(color.a * 0.22));
                shape = shape.stroke(pts, 2.0, color);
            } else if let Some(&p) = pts.first() {
                shape = shape.line(p, [p[0] + 0.01, p[1]], 6.0, LineCap::Round, color);
            }
        }
    }
    wrap = wrap.child(canvas(shape.view_box(vw, vh)).w_full().h(120.0));
    if !labels.is_empty() {
        wrap = wrap.child(
            row()
                .w_full()
                .child(widgets::caption(labels.first().map(String::as_str).unwrap_or("")).grow(1.0))
                .child(widgets::caption(labels.last().map(String::as_str).unwrap_or(""))),
        );
    }
    wrap
}

fn render_pie_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    if let Some(title) = str_prop(node, "title") {
        wrap = wrap.child(text(title).font(tokens::body()).color(t.text));
    }
    let items: Vec<(String, f64)> = node
        .props
        .get("data")
        .and_then(Val::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let obj = v.as_obj()?;
                    let lbl = obj.get("label").or_else(|| obj.get("name")).map(to_string_js)?;
                    let val = obj.get("value").map(to_number).filter(|n| n.is_finite()).unwrap_or(0.0).max(0.0);
                    Some((lbl, val))
                })
                .collect()
        })
        .unwrap_or_default();
    let total: f64 = items.iter().map(|(_, v)| *v).sum::<f64>();
    let mut shape = Shape::new();
    let (cx, cy, r) = (56.0_f32, 56.0_f32, 48.0_f32);
    if total > 0.0 {
        let mut angle = -PI / 2.0;
        for (idx, (_, val)) in items.iter().enumerate() {
            let sweep = (*val / total) as f32 * TAU;
            if sweep <= 0.0 {
                continue;
            }
            // Full-circle single slice: emit a strictly simple circle polygon without
            // center vertex or duplicate seam point for `Shape::fill` ear-clipping.
            let poly = if sweep >= TAU - 1e-4 {
                let steps = 48usize;
                (0..steps)
                    .map(|s| {
                        let a = angle + TAU * (s as f32 / steps as f32);
                        [cx + a.cos() * r, cy + a.sin() * r]
                    })
                    .collect::<Vec<_>>()
            } else {
                let steps = ((sweep / 0.15).ceil() as usize).clamp(4, 48);
                let mut p = Vec::with_capacity(steps + 2);
                p.push([cx, cy]);
                for s in 0..=steps {
                    let a = angle + sweep * (s as f32 / steps as f32);
                    p.push([cx + a.cos() * r, cy + a.sin() * r]);
                }
                p
            };
            shape = shape.fill(poly, chart_palette(idx));
            angle += sweep;
        }
    } else {
        let steps = 48usize;
        let ring: Vec<[f32; 2]> = (0..steps)
            .map(|s| {
                let a = s as f32 / steps as f32 * TAU;
                [cx + a.cos() * r, cy + a.sin() * r]
            })
            .collect();
        shape = shape.stroke_with(ring, true, 1.5, LineCap::Round, t.separator);
    }
    let mut legend = col().grow(1.0).min_w(0.0).gap(4.0);
    let denom = total.max(1.0);
    for (idx, (lbl, val)) in items.iter().enumerate() {
        legend = legend.child(
            row()
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(el().w(8.0).h(8.0).radius(4.0).fill(chart_palette(idx)))
                .child(text(lbl.clone()).font(tokens::caption()).color(t.text).grow(1.0).truncate())
                .child(widgets::mono(&format!("{:.1}%", val / denom * 100.0))),
        );
    }
    wrap.child(
        row()
            .w_full()
            .gap(tokens::S3)
            .items_center()
            .child(canvas(shape.view_box(112.0, 112.0)).size(112.0, 112.0))
            .child(legend),
    )
}

fn render_scatter_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    wrap = wrap.child(text(str_prop(node, "title").unwrap_or_else(|| "散点图".into())).font(tokens::body()).color(t.text));
    let pts: Vec<(f32, f32)> = node
        .props
        .get("data")
        .and_then(Val::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let obj = v.as_obj()?;
                    let x = obj.get("x").map(to_number).filter(|n| n.is_finite())? as f32;
                    let y = obj.get("y").map(to_number).filter(|n| n.is_finite())? as f32;
                    Some((x, y))
                })
                .collect()
        })
        .unwrap_or_default();
    let (vw, vh, pad) = (320.0_f32, 130.0_f32, 12.0_f32);
    let mut shape = Shape::new()
        .line([pad, pad], [pad, vh - pad], 1.0, LineCap::Butt, t.separator)
        .line([pad, vh - pad], [vw - pad, vh - pad], 1.0, LineCap::Butt, t.separator);
    if !pts.is_empty() {
        let (x_min, x_max) = pts.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), (x, _)| (a.min(*x), b.max(*x)));
        let (y_min, y_max) = pts.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), (_, y)| (a.min(*y), b.max(*y)));
        let x_flat = (x_max - x_min).abs() < 1e-6;
        let y_flat = (y_max - y_min).abs() < 1e-6;
        let x_span = (x_max - x_min).max(1e-3);
        let y_span = (y_max - y_min).max(1e-3);
        for (x, y) in &pts {
            let px = if x_flat {
                vw * 0.5
            } else {
                pad + ((x - x_min) / x_span) * (vw - 2.0 * pad)
            };
            let py = if y_flat {
                vh * 0.5
            } else {
                (vh - pad) - ((y - y_min) / y_span) * (vh - 2.0 * pad)
            };
            shape = shape.line([px, py], [px + 0.01, py], 6.0, LineCap::Round, t.accent);
        }
    }
    wrap.child(canvas(shape.view_box(vw, vh)).w_full().h(130.0))
        .child(widgets::caption(&format!("共 {} 个数据点", pts.len())))
}

fn render_radar_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);
    wrap = wrap.child(text(str_prop(node, "title").unwrap_or_else(|| "雷达图".into())).font(tokens::body()).color(t.text));
    let (labels, series) = extract_chart_series(node);
    let axes = labels
        .len()
        .max(series.first().map_or(0, |(_, vs)| vs.len()));
    let (cx, cy, r) = (80.0_f32, 72.0_f32, 54.0_f32);
    let mut shape = Shape::new();
    if axes >= 3 {
        let max_v = series
            .iter()
            .flat_map(|(_, vs)| vs.iter().copied())
            .filter(|v| v.is_finite())
            .fold(1.0_f32, f32::max);
        for ring in [0.33_f32, 0.66, 1.0] {
            let mut poly = Vec::with_capacity(axes + 1);
            for i in 0..=axes {
                let a = -PI / 2.0 + (i % axes) as f32 / axes as f32 * TAU;
                poly.push([cx + a.cos() * r * ring, cy + a.sin() * r * ring]);
            }
            shape = shape.stroke(poly, 1.0, t.separator);
        }
        for i in 0..axes {
            let a = -PI / 2.0 + i as f32 / axes as f32 * TAU;
            shape = shape.line([cx, cy], [cx + a.cos() * r, cy + a.sin() * r], 1.0, LineCap::Butt, t.separator);
        }
        for (si, (_, vs)) in series.iter().enumerate() {
            let mut poly = Vec::with_capacity(axes + 1);
            for i in 0..axes {
                let v = vs.get(i).copied().unwrap_or(0.0).max(0.0);
                let frac = (v / max_v).clamp(0.0, 1.0);
                let a = -PI / 2.0 + i as f32 / axes as f32 * TAU;
                poly.push([cx + a.cos() * r * frac, cy + a.sin() * r * frac]);
            }
            let color = chart_palette(si);
            shape = shape.fill(poly.clone(), color.alpha(color.a * 0.22));
            if let Some(&first) = poly.first() {
                poly.push(first);
            }
            shape = shape.stroke(poly, 2.0, color);
        }
    }
    let mut legend = col().grow(1.0).min_w(0.0).gap(4.0);
    for (si, (name, _)) in series.iter().enumerate() {
        legend = legend.child(
            row()
                .w_full()
                .gap(tokens::S1)
                .items_center()
                .child(el().w(8.0).h(8.0).radius(2.0).fill(chart_palette(si)))
                .child(text(name.clone()).font(tokens::caption()).color(t.text).grow(1.0).truncate()),
        );
    }
    legend = legend.child(widgets::caption(&format!("{axes} 个维度")));
    if !labels.is_empty() {
        legend = legend.child(widgets::caption(&labels.join(" · ")).wrap_anywhere());
    }
    wrap.child(
        row()
            .w_full()
            .gap(tokens::S3)
            .items_center()
            .child(canvas(shape.view_box(160.0, 144.0)).size(160.0, 144.0))
            .child(legend),
    )
}

// ---------------------------------------------------------------------------
// `openo1-math` extension components
// ---------------------------------------------------------------------------

fn render_proof_summary(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let title = str_prop(node, "title").unwrap_or_else(|| "证明摘要".into());
    let stmt = str_prop(node, "statement").unwrap_or_default();
    let status = str_prop(node, "status").unwrap_or_else(|| "draft".into());
    let (bg, fg) = match status.as_str() {
        "verified" => (t.diff_add_bg, t.diff_add_fg),
        "failed" => (t.diff_del_bg, t.diff_del_fg),
        _ => (t.accent_soft, t.accent_text),
    };
    let mut card = col()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row().w_full().items_center().gap(tokens::S2)
                .child(text(title).font(tokens::section()).color(t.text).grow(1.0))
                .child(row().px(8.0).py(2.0).radius(tokens::RADIUS_PILL).fill(bg).child(text(status).font(tokens::caption()).color(fg))),
        )
        .child(text(stmt).font(tokens::body()).color(t.text_secondary).wrap_anywhere());
    if let Some(steps) = node.props.get("steps").and_then(Val::as_array) {
        for (i, step) in steps.iter().enumerate() {
            card = card.child(text(format!("{}. {}", i + 1, to_string_js(step))).font(tokens::caption()).color(t.text).wrap_anywhere());
        }
    }
    card
}

fn render_verification_badge(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let label = str_prop(node, "label").unwrap_or_else(|| "验证".into());
    let passed = bool_prop(node, "passed", false);
    let score = node.props.get("score_bps").map(to_number);
    let (bg, fg) = if passed { (t.diff_add_bg, t.diff_add_fg) } else { (t.diff_del_bg, t.diff_del_fg) };
    let text_val = match score {
        Some(bps) if bps.is_finite() => format!("{label} · {:.0} bps", bps),
        _ => label,
    };
    row()
        .key(key.to_owned())
        .px(10.0)
        .py(4.0)
        .gap(4.0)
        .items_center()
        .radius(tokens::RADIUS_PILL)
        .fill(bg)
        .child(icons::icon(if passed { "verify" } else { "x" }, 14.0, fg))
        .child(text(text_val).font(tokens::caption()).color(fg))
}

fn render_candidate_list(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = col().key(key.to_owned()).w_full().padding(tokens::S3).gap(tokens::S1).radius(tokens::RADIUS_MD).fill(t.card).border(1.0, t.separator);
    if let Some(title) = str_prop(node, "title") {
        wrap = wrap.child(text(title).font(tokens::body()).color(t.text));
    }
    if let Some(items) = node.props.get("candidates").and_then(Val::as_array) {
        for (i, item) in items.iter().enumerate() {
            wrap = wrap.child(
                row().key(format!("{key}-cand-{i}")).w_full().px(tokens::S2).py(4.0).radius(tokens::RADIUS_SM).fill(t.sidebar_bg)
                    .child(text(format!("#{} {}", i + 1, to_string_js(item))).font(tokens::caption()).color(t.text).wrap_anywhere()),
            );
        }
    }
    wrap
}

fn render_evidence_card(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let title = str_prop(node, "title").unwrap_or_else(|| "证据".into());
    let body = str_prop(node, "body").unwrap_or_default();
    let mut card = col().key(key.to_owned()).w_full().padding(tokens::S3).gap(4.0).radius(tokens::RADIUS_MD).fill(t.sidebar_bg).border(1.0, t.separator)
        .child(text(title).font(tokens::body()).color(t.text))
        .child(text(body).font(tokens::caption()).color(t.text_secondary).wrap_anywhere());
    if let Some(src) = str_prop(node, "source") {
        card = card.child(widgets::caption(&format!("来源：{src}")));
    }
    card
}

fn render_goal_control(doc_id: &str, key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let goal = str_prop(node, "goal").unwrap_or_default();
    let status = str_prop(node, "status").unwrap_or_else(|| "active".into());
    let action = node.props.get("onAction").and_then(|v| match v {
        Val::Action(a) => Some((**a).clone()),
        _ => None,
    });
    let doc_id_c = doc_id.to_owned();
    row()
        .key(key.to_owned())
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .items_center()
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(col().grow(1.0).min_w(0.0).child(text(goal).font(tokens::body()).color(t.text)).child(widgets::caption(&status)))
        .child(widgets::button_tx("推进", widgets::Tone::Secondary, move |root, tx| {
            if let Some(act) = &action {
                trigger_action(root, &doc_id_c, act.clone(), tx);
            }
        }))
}
