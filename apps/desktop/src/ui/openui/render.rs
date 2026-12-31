//! Pure Rune component mapper for `openo1-openui` AST/evaluated values.

use std::f32::consts::{PI, TAU};

use openo1_openui::{
    ComponentNode, Val, eval::validators::parse_rules_json, slice_hash, to_boolean, to_number,
    to_string_js, validate_open_url, validate_value,
};
use rune::{Color, El, LineCap, Shape, TextStyle, canvas, col, el, row, text, text_input};
use rune_kit::LineChart;

use crate::app::openui::CanvasSourceNote;
use crate::ui::openui::{
    CachedDoc, acknowledge_event, event_review, set_state_and_sync, trigger_action,
};
use crate::ui::{Root, icons, kit, motion, tokens, widgets};

mod bars;
mod data;
pub(super) mod table;
#[cfg(test)]
mod tests;

use data::{chart_number, chart_palette, data_section, extract_chart_series};

#[derive(Clone, Copy, Default)]
struct Nesting {
    depth: u8,
    framed: bool,
}

impl Nesting {
    fn child(self, framed: bool) -> Self {
        Self { depth: self.depth + 1, framed: self.framed || framed }
    }
}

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
            Nesting::default(),
        ));
    } else if let Some(val) = cached.runtime.root_value() {
        wrap = wrap.child(
            text(to_string_js(val))
                .font(tokens::body())
                .color(t.text)
                .wrap_anywhere(),
        );
    } else if cached.runtime.diagnostics.is_empty() {
        wrap = wrap.child(widgets::caption("正在加载交互内容…"));
    }

    if !cached.runtime.diagnostics.is_empty() {
        let key = format!("openui-diags-{doc_id}");
        let expanded = root.app.chat.expanded_tool_calls.contains(&key);
        let notice = if cached.runtime.root_value().is_some() {
            "部分交互内容可能显示不完整"
        } else {
            "暂时无法显示交互内容"
        };
        let mut details = col().key(key.clone()).w_full().gap(tokens::S1).child(
            row().w_full().items_center().gap(tokens::S2)
                .child(widgets::caption(notice).color(t.warn).min_w(0.0).wrap())
                .child(widgets::button(
                    if expanded { "收起详情" } else { "查看技术详情" },
                    widgets::Tone::Ghost,
                    move |root| {
                        let shown = &mut root.app.chat.expanded_tool_calls;
                        if !shown.remove(&key) {
                            shown.insert(key.clone());
                        }
                    },
                ).expanded(expanded)),
        );
        if expanded {
            for (i, d) in cached.runtime.diagnostics.iter().take(4).enumerate() {
                details = details.child(
                    text(format!("[{}] {}", d.code.as_str(), d.message))
                        .key(format!("diag-{doc_id}-{i}"))
                        .font(tokens::caption())
                        .color(if matches!(d.severity, openo1_openui::Severity::Error) {
                            t.error
                        } else {
                            t.warn
                        })
                        .selectable(true)
                        .wrap_anywhere(),
                );
            }
        }
        wrap = wrap.child(details);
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
    node.props.get(key).filter(|v| !v.is_null()).map(to_string_js).filter(|s| !s.is_empty())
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
    nesting: Nesting,
) -> El {
    if nesting.depth > 48 {
        return widgets::caption("嵌套层级超过渲染上限");
    }
    let t = tokens::tokens();
    let key = format!("oui-{doc_id}-{}", node.id);

    let inner = match node.name.as_str() {
        "Stack" => {
            let dir = str_prop(node, "direction").unwrap_or_else(|| "vertical".into());
            let gap = num_prop(node, "gap", 12.0).clamp(0.0, 48.0) as f32;
            let mut container = if dir == "horizontal" {
                row().key(key.clone()).w_full().min_w(0.0).gap(gap).flex_wrap().items_center()
            } else {
                col().key(key.clone()).w_full().min_w(0.0).gap(gap)
            };
            for ch in children_prop(node) {
                container = container.child(render_val_child(root, doc_id, cached, ch, width, allow_annotate, nesting.child(false)));
            }
            container
        }
        "Card" => {
            let mut c = col().key(key.clone()).w_full().min_w(0.0).gap(tokens::S3);
            let content_width = if nesting.framed {
                width
            } else {
                c = c.padding(tokens::S4)
                    .radius(tokens::RADIUS_LG)
                    .fill(t.card)
                    .border(1.0, t.separator)
                    .motion(motion::container());
                (width - 2.0 * tokens::S4).max(80.0)
            };
            if let Some(title) = str_prop(node, "title") {
                c = c.child(text(title).font(tokens::section()).color(t.text).wrap_anywhere());
            }
            if let Some(sub) = str_prop(node, "subtitle") {
                c = c.child(widgets::caption(&sub).wrap_anywhere());
            }
            for ch in children_prop(node) {
                c = c.child(render_val_child(root, doc_id, cached, ch, content_width, allow_annotate, nesting.child(true)));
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
                    body = body.child(render_val_child(root, doc_id, cached, ch, (width - 24.0).max(80.0), allow_annotate, nesting.child(true)));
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
                _ => (t.sidebar_bg, t.text),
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
                .min_w(0.0)
                .gap(tokens::S1)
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
                    list = list.child(render_val_child(root, doc_id, cached, item, width, allow_annotate, nesting.child(false)));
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
        "Table" => table::render(doc_id, cached, &key, node, width),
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
                form = form.child(render_val_child(root, doc_id, cached, ch, (width - 24.0).max(80.0), allow_annotate, nesting.child(true)));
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
                wrap = wrap.child(render_val_child(root, doc_id, cached, ch, width, allow_annotate, nesting.child(false)));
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
        "BarChart" => bars::render(doc_id, cached, &key, node, width),
        "LineChart" => render_line_chart(doc_id, cached, &key, node),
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
        _ => widgets::caption("暂不支持显示此内容").key(key.clone()),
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
    nesting: Nesting,
) -> El {
    match val {
        Val::Component(c) => render_component(root, doc_id, cached, c, width, allow_annotate, nesting),
        other => text(to_string_js(other))
            .font(tokens::body())
            .color(tokens::tokens().text)
            .wrap_anywhere(),
    }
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
                .child(widgets::caption(if root.ui.preview_loading.contains(artifact_id) {
                    "图片加载中…"
                } else {
                    "暂无图片预览"
                })),
        );
    }
    if let Some(caption) = alt {
        wrap = wrap.child(widgets::caption(&caption));
    }
    wrap
}

fn render_line_chart(doc_id: &str, cached: &CachedDoc, key: &str, node: &ComponentNode) -> El {
    let wrap = data_section(key, node);
    let (labels, series) = match extract_chart_series(node) {
        Ok(data) => data,
        Err(reason) => return wrap.child(widgets::caption(reason)),
    };
    let (hovered, on_hover) = data::hover(doc_id, cached, key);
    let mut chart = LineChart::new(format!("{key}-rk-line"))
        .label(str_prop(node, "title").unwrap_or_else(|| "折线图".into()))
        .labels(labels)
        .hovered(hovered)
        .on_hover(on_hover)
        .height(160.0);
    for (si, (name, vals)) in series.into_iter().enumerate() {
        chart = chart.series_colored(name, vals, chart_palette(si));
    }
    wrap.child(chart.build(kit::neutral_kit()))
}

fn render_area_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let mut wrap = data_section(key, node);
    let (labels, series) = match extract_chart_series(node) {
        Ok(data) => data,
        Err(reason) => return wrap.child(widgets::caption(reason)),
    };
    let n = labels.len();
    if series.len() > 1 {
        wrap = wrap.child(data::legend(&series));
    }
    let (min_v, max_v) = series
        .iter()
        .flat_map(|(_, vs)| vs.iter().copied())
        .filter(|v| v.is_finite())
        .map(f64::from)
        .fold((0.0_f64, 0.0_f64), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let (vw, vh) = (320.0_f32, 120.0_f32);
    let y_of = |value: f32| {
        if min_v == max_v {
            return vh * 0.5;
        }
        4.0 + ((max_v - f64::from(value)) / (max_v - min_v)) as f32 * (vh - 8.0)
    };
    let zero = y_of(0.0);
    let mut shape = Shape::new().line(
        [0.0, zero],
        [vw, zero],
        1.0,
        LineCap::Butt,
        t.text_secondary,
    );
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
                    let x = if n <= 1 {
                        vw * 0.5
                    } else {
                        i as f32 / (n - 1) as f32 * vw
                    };
                    let y = y_of(*v);
                    [x, y]
                })
                .collect();
            if pts.len() >= 2 {
                // Split at the zero crossing so each fill is a simple polygon.
                let tint = color.alpha(color.a * 0.18);
                for pair in pts.windows(2) {
                    let (a, b) = (pair[0], pair[1]);
                    let (left, right) = ([a[0], zero], [b[0], zero]);
                    if (a[1] - zero) * (b[1] - zero) < 0.0 {
                        let cross = [a[0] + (b[0] - a[0]) * (zero - a[1]) / (b[1] - a[1]), zero];
                        shape = shape
                            .fill(vec![left, a, cross], tint)
                            .fill(vec![cross, b, right], tint);
                    } else if a[1] != zero && b[1] != zero {
                        shape = shape.fill(vec![left, a, b, right], tint);
                    } else if a[1] != b[1] {
                        shape =
                            shape.fill(vec![left, if a[1] == zero { b } else { a }, right], tint);
                    }
                }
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
                .child(widgets::caption(
                    labels.last().map(String::as_str).unwrap_or(""),
                )),
        );
    }
    wrap
}

fn render_pie_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let wrap = data_section(key, node);
    let rows = node
        .props
        .get("data")
        .and_then(Val::as_array)
        .unwrap_or_default();
    let mut items = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_obj() else {
            return wrap.child(widgets::caption("饼图需要完整的分类数据"));
        };
        let Some(value) = obj
            .get("value")
            .and_then(chart_number)
            .filter(|v| *v >= 0.0)
        else {
            return wrap.child(widgets::caption("饼图需要非负数值，正负变化请使用柱状图"));
        };
        let label = obj
            .get("label")
            .or_else(|| obj.get("name"))
            .filter(|v| !v.is_null())
            .map(to_string_js)
            .unwrap_or_else(|| (i + 1).to_string());
        items.push((label, value));
    }
    let total: f64 = items.iter().map(|(_, v)| *v).sum();
    if !total.is_finite() || total == 0.0 {
        return wrap.child(widgets::caption("没有可计算占比的数据"));
    }
    let mut shape = Shape::new();
    let (cx, cy, r) = (56.0_f32, 56.0_f32, 48.0_f32);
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
    let mut legend = col().grow(1.0).min_w(0.0).gap(4.0);
    for (idx, (lbl, val)) in items.iter().enumerate() {
        legend = legend.child(
            row()
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(el().w(8.0).h(8.0).radius(4.0).fill(chart_palette(idx)))
                .child(
                    text(lbl.clone())
                        .font(tokens::caption())
                        .color(t.text)
                        .grow(1.0)
                        .truncate(),
                )
                .child(widgets::mono(&format!("{:.1}%", val / total * 100.0))),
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
    let wrap = data_section(key, node);
    let pts: Vec<(f64, f64)> = node
        .props
        .get("data")
        .and_then(Val::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let obj = v.as_obj()?;
                    let x = obj.get("x").and_then(chart_number)?;
                    let y = obj.get("y").and_then(chart_number)?;
                    Some((x, y))
                })
                .collect()
        })
        .unwrap_or_default();
    if pts.is_empty() {
        return wrap.child(widgets::caption("暂无有效的坐标数据"));
    }
    let (vw, vh, pad) = (320.0_f32, 130.0_f32, 12.0_f32);
    let mut shape = Shape::new()
        .line([pad, pad], [pad, vh - pad], 1.0, LineCap::Butt, t.separator)
        .line(
            [pad, vh - pad],
            [vw - pad, vh - pad],
            1.0,
            LineCap::Butt,
            t.separator,
        );
    let (x_min, x_max) = pts
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), (x, _)| {
            (a.min(*x), b.max(*x))
        });
    let (y_min, y_max) = pts
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), (_, y)| {
            (a.min(*y), b.max(*y))
        });
    let x_flat = x_max == x_min;
    let y_flat = y_min == y_max;
    let x_span = x_max - x_min;
    let y_span = y_max - y_min;
    for (x, y) in &pts {
        let px = if x_flat {
            vw * 0.5
        } else {
            pad + ((x - x_min) / x_span) as f32 * (vw - 2.0 * pad)
        };
        let py = if y_flat {
            vh * 0.5
        } else {
            (vh - pad) - ((y - y_min) / y_span) as f32 * (vh - 2.0 * pad)
        };
        shape = shape.line([px, py], [px + 0.01, py], 6.0, LineCap::Round, t.accent);
    }
    wrap.child(canvas(shape.view_box(vw, vh)).w_full().h(130.0))
        .child(widgets::caption(&format!("共 {} 个数据点", pts.len())))
}

fn render_radar_chart(key: &str, node: &ComponentNode) -> El {
    let t = tokens::tokens();
    let wrap = data_section(key, node);
    let (labels, series) = match extract_chart_series(node) {
        Ok(data) => data,
        Err(reason) => return wrap.child(widgets::caption(reason)),
    };
    let axes = labels.len();
    let (cx, cy, r) = (80.0_f32, 72.0_f32, 54.0_f32);
    if axes < 3
        || series
            .iter()
            .flat_map(|(_, values)| values)
            .any(|v| !v.is_finite() || *v < 0.0)
    {
        return wrap.child(widgets::caption(
            "雷达图需要至少三个维度，每个维度都应提供非负数值",
        ));
    }
    let mut shape = Shape::new();
    let max_v = series
        .iter()
        .flat_map(|(_, vs)| vs.iter().copied())
        .fold(0.0_f32, f32::max);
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
        shape = shape.line(
            [cx, cy],
            [cx + a.cos() * r, cy + a.sin() * r],
            1.0,
            LineCap::Butt,
            t.separator,
        );
    }
    for (si, (_, vs)) in series.iter().enumerate() {
        let mut poly = Vec::with_capacity(axes + 1);
        for (i, &value) in vs.iter().enumerate() {
            let frac = if max_v == 0.0 { 0.0 } else { value / max_v };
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
    let mut legend = col().grow(1.0).min_w(0.0).gap(4.0);
    for (si, (name, _)) in series.iter().enumerate() {
        legend = legend.child(
            row()
                .w_full()
                .gap(tokens::S1)
                .items_center()
                .child(el().w(8.0).h(8.0).radius(2.0).fill(chart_palette(si)))
                .child(
                    text(name.clone())
                        .font(tokens::caption())
                        .color(t.text)
                        .grow(1.0)
                        .truncate(),
                ),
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
