//! The two composers share visual and keyboard behavior, never draft state.
use crate::api::dto::ReasoningEffort as Effort;
use crate::ui::{Root, icons, motion, tokens, widgets};
use rune::{El, HasPopup, Tx, col, el, row, text};

pub(super) const MODEL_MIN_W: f32 = 96.0;

pub(super) fn effort_label(active: Option<Effort>) -> &'static str {
    match active {
        None => "思考强度",
        Some(Effort::Off) => "关闭思考",
        Some(Effort::Minimal) => "思考 · 最低",
        Some(Effort::Low) => "思考 · 低",
        Some(Effort::Medium) => "思考 · 中",
        Some(Effort::High) => "思考 · 高",
        Some(Effort::XHigh) => "思考 · 超高",
        Some(Effort::Max) => "思考 · 最高",
    }
}

pub(super) fn trigger(
    key: &'static str,
    label: Option<&str>,
    icon: &'static str,
    help: String,
    max: f32,
    controls: Option<&'static str>,
    toggle: impl Fn(&mut Root) + 'static,
) -> El {
    let t = tokens::tokens();
    let base = if let Some(label) = label {
        row()
            .h(28.0)
            .max_w(max)
            .min_w(0.0)
            .shrink()
            .items_center()
            .px(6.0)
            .gap(3.0)
            .child(
                text(label)
                    .font(rune::TextStyle::new(13.0, 450.0).lh(18.0))
                    .color(t.text_secondary)
                    .min_w(0.0)
                    .shrink()
                    .truncate_middle_with(rune::MiddleTruncate::tail(4)),
            )
            .child(icons::icon("chevron-down", 11.0, t.text_tertiary))
    } else {
        el().size(28.0, 28.0).center().child(
            icons::icon(icon, if icon == "plus" || icon == "paperclip" { 18.0 } else { 16.0 }, t.text_secondary)
        )
    };
    let mut base = base
        .key(key)
        .role("button")
        .label(&help)
        .help(help)
        .has_popup(HasPopup::Menu)
        .expanded(controls.is_some())
        .focusable(true)
        .radius(tokens::RADIUS_PILL)
        .hover(t.text.alpha(0.06))
        .press(t.press_overlay)
        .motion(motion::indicator())
        .press_scale(motion::PRESS_SCALE)
        .on_press(move |root: &mut Root| toggle(root));
    if let Some(id) = controls {
        base = base.controls(id).fill(t.sidebar_bg);
    }
    base
}

pub(super) fn heading(title: &str) -> El {
    widgets::caption(title)
        .px(9.0)
        .py(5.0)
        .w_full()
        .wrap_anywhere()
}

/// Keep the description in the option itself so hover and keyboard navigation
/// reveal the same information without shifting the next pointer target.
pub(super) fn detail_option(label: &str, detail: &str, active: bool) -> El {
    let t = tokens::tokens();
    let mut item = col()
        .role("option")
        .label(label)
        .focus_selected(active)
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(8.0)
        .gap(2.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.text.alpha(0.045))
        .press(t.press_overlay)
        .motion(motion::indicator())
        .child(
            text(label)
                .font(tokens::body())
                .color(if active { t.accent_text } else { t.text })
                .w_full()
                .wrap_anywhere(),
        );
    if active {
        item = item.fill(t.iris_a.alpha(0.09));
    }
    if !detail.is_empty() {
        item = item
            .label(format!("{label}，{detail}"))
            .help(format!("{label}\n{detail}"))
            .child(widgets::caption(detail).w_full().wrap_anywhere());
    } else {
        item = item.help(label);
    }
    item
}

pub(super) fn entry(
    key: String,
    label: &str,
    index: usize,
    selected: Option<bool>,
    action: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    let t = tokens::tokens();
    let mut item = row()
        .key(key)
        .role("menuitem")
        .label(label)
        .min_h(32.0)
        .w_full()
        .px(9.0)
        .gap(6.0)
        .items_center()
        .focusable(true)
        .focus_highlight(t.text.alpha(0.07))
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(
            text(label)
                .font(tokens::body())
                .color(t.text)
                .min_w(0.0)
                .grow(1.0)
                .truncate()
                .help_when_truncated(label),
        )
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            action(root, tx);
        });
    if let Some(checked) = selected {
        item = item
            .role("menuitemradio")
            .checked(checked)
            .focus_selected(checked);
        if checked {
            item = item.child(icons::icon("check", 16.0, t.accent_text));
        }
    }
    motion::popover_item(item, index)
}
