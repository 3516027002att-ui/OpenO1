//! Small shared view pieces. Everything here is plain Rune elements built from
//! the pearl tokens; no state of its own.

use rune::{Color, El, col, el, hairline, row, text};

use crate::app::ToastKind;
use crate::ui::Root;
use crate::ui::motion;
use crate::ui::tokens::{self, Tokens};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

fn tone_colors(t: &Tokens, tone: Tone) -> (Color, Color) {
    match tone {
        Tone::Primary => (t.accent, Color::WHITE),
        Tone::Secondary => (t.accent_soft, t.text),
        Tone::Danger => (t.error, Color::WHITE),
        Tone::Ghost => (Color::TRANSPARENT, t.text_secondary),
    }
}

/// Pressable button. `on_press` runs on the UI thread with `&mut Root`.
pub fn button<H>(label: &str, tone: Tone, on_press: H) -> El
where
    H: Fn(&mut Root) + 'static,
{
    button_tx(label, tone, move |root, _| on_press(root))
}

pub fn button_tx(label: &str, tone: Tone, on_press: impl Fn(&mut Root, &mut rune::Tx) + 'static) -> El {
    let t = tokens::tokens();
    let (bg, fg) = tone_colors(t, tone);
    el().role("button")
        .label(label)
        .focusable(true)
        .h(30.0)
        .px(tokens::S3)
        .center()
        .radius(tokens::RADIUS_MD)
        .fill(bg)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(text(label).font(tokens::body()).color(fg))
        .on_press(on_press)
}

/// Selectable capsule button (filters, toggles, mode choices).
pub fn chip<H>(label: &str, selected: bool, on_press: H) -> El
where
    H: Fn(&mut Root) + 'static,
{
    chip_tx(label, selected, move |root, _| on_press(root))
}

/// Selectable capsule button with transaction handle (`&mut rune::Tx`).
pub fn chip_tx(
    label: &str,
    selected: bool,
    on_press: impl Fn(&mut Root, &mut rune::Tx) + 'static,
) -> El {
    chip_with_role("button", label, selected, tokens::body(), on_press)
}

/// Tab item for use strictly inside a `role="tablist"` container.
pub fn tab_chip<H>(label: &str, selected: bool, on_press: H) -> El
where
    H: Fn(&mut Root) + 'static,
{
    tab_chip_tx(label, selected, move |root, _| on_press(root))
}

/// Tab item with transaction handle (`&mut rune::Tx`).
pub fn tab_chip_tx(
    label: &str,
    selected: bool,
    on_press: impl Fn(&mut Root, &mut rune::Tx) + 'static,
) -> El {
    chip_with_role("tab", label, selected, tokens::body(), on_press)
}

pub(super) fn chip_with_role(
    role: &'static str,
    label: &str,
    selected: bool,
    font: rune::TextStyle,
    on_press: impl Fn(&mut Root, &mut rune::Tx) + 'static,
) -> El {
    let t = tokens::tokens();
    el().role(role)
        .label(label)
        .checked(selected)
        .focusable(true)
        .h(26.0)
        .px(tokens::S3)
        .center()
        .radius(tokens::RADIUS_PILL)
        .fill(if selected {
            t.accent_soft
        } else {
            Color::TRANSPARENT
        })
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(
            text(label)
                .font(font)
                .truncate()
                .color(if selected { t.text } else { t.text_secondary }),
        )
        .on_press(on_press)
}

pub fn section_title(label: &str) -> El {
    let t = tokens::tokens();
    text(label)
        .font(tokens::section())
        .color(t.text)
        .padding(tokens::S2)
}

pub fn caption(label: &str) -> El {
    let t = tokens::tokens();
    text(label).font(tokens::caption()).color(t.text_tertiary)
}

pub fn mono(label: &str) -> El {
    let t = tokens::tokens();
    text(label)
        .font(tokens::tabular(tokens::mono()))
        .color(t.text_secondary)
}

pub fn divider() -> El {
    hairline(tokens::tokens().separator)
}

/// Explicit empty state for a whole panel (per-item lists simply omit rows).
pub fn empty_state(title: &str, hint: &str) -> El {
    let t = tokens::tokens();
    col()
        .w_full()
        .padding(tokens::S6)
        .gap(tokens::S1)
        .center()
        .child(text(title).font(tokens::body()).color(t.text_secondary))
        .child(caption(hint))
}

pub fn banner(message: &str, tone: Tone) -> El {
    let t = tokens::tokens();
    let (bg, fg) = match tone {
        Tone::Danger => (t.diff_del_bg, t.diff_del_fg),
        Tone::Primary => (t.accent_soft, t.text),
        _ => (t.sidebar_bg, t.text_secondary),
    };
    row()
        .w_full()
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(bg)
        .child(text(message).font(tokens::caption()).color(fg).w_full().wrap_anywhere())
}

/// Local acknowledgement only. The original action is a separate control.
pub fn retry_review(
    label: &str,
    shown: crate::app::replay::Review,
    acknowledge: impl Fn(&mut Root, &crate::app::replay::Review) + 'static,
) -> El {
    row()
        .w_full()
        .items_center()
        .gap(tokens::S1)
        .child(caption(shown.warning()).min_w(0.0).grow(1.0).wrap())
        .child(button(label, Tone::Secondary, move |root| acknowledge(root, &shown)))
}

pub fn kv(label: &str, value: &str) -> El {
    let t = tokens::tokens();
    row()
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .child(text(label).font(tokens::caption()).color(t.text_tertiary))
        .child(
            text(value)
                .font(tokens::mono())
                .color(t.text)
                .grow(1.0)
                .truncate(),
        )
}

/// Toast stack. Toasts are informational; the dismiss handler lives in the
/// shell because it needs `&mut Root`.
pub fn toasts(root: &Root) -> El {
    let t = tokens::tokens();
    let mut stack = col().key("toasts").gap(tokens::S2).items_end();
    let total = root.app.toasts.len();
    if total > 4 {
        stack = stack.child(
            row()
                .key("toasts-overflow")
                .hit()
                .px(tokens::S2)
                .h(22.0)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.sidebar_bg)
                .border(1.0, t.separator)
                .child(
                    text(format!("另有 {} 条提示", total - 4))
                        .font(tokens::caption())
                        .color(t.text_tertiary),
                )
                .child(
                    el().role("button")
                        .label("清空全部提示")
                        .focusable(true)
                        .press(t.press_overlay)
                        .child(text("清空").font(tokens::caption()).color(t.accent_text))
                        .on_press(|root: &mut Root| root.app.toasts.clear()),
                ),
        );
    }
    for toast in root.app.toasts.iter().rev().take(4) {
        let (bg, fg) = match toast.kind {
            ToastKind::Info => (t.card, t.text),
            ToastKind::Success => (t.diff_add_bg, t.diff_add_fg),
            ToastKind::Warning => (t.sidebar_bg, t.warn),
            ToastKind::Error => (t.diff_del_bg, t.diff_del_fg),
        };
        let id = toast.id;
        let notice = row()
            .key(format!("toast-{id}"))
            .role(if toast.kind == ToastKind::Error {
                "alert"
            } else {
                "status"
            })
            .hit()
            .max_w(420.0)
            .padding(tokens::S2)
            .gap(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(bg)
            .border(1.0, t.separator)
            .motion(if toast.kind == ToastKind::Success {
                motion::impact()
            } else {
                motion::container()
            })
            .child(
                text(toast.message.clone())
                    .font(tokens::caption())
                    .color(fg)
                    .shrink()
                    .wrap_anywhere(),
            )
            .child(
                el().role("button")
                    .label("关闭")
                    .focusable(true)
                    .w(20.0)
                    .h(20.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .press(t.press_overlay)
                    .press_scale(motion::PRESS_SCALE)
                    .child(text("×").font(tokens::caption()).color(t.text_tertiary))
                    .on_press(move |root: &mut Root| root.app.dismiss_toast(id)),
            );
        stack = stack.child(if toast.kind == ToastKind::Error {
            motion::failure_feedback(notice)
        } else {
            notice
        });
    }
    stack
}
