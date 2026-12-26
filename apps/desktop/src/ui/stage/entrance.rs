//! The entrance only depends on local time and real drafts. No data fetch,
//! example conversation or optimistic Work is needed to show this page.
use crate::app::Screen;
use crate::ui::{Root, adapter, icons, kit, motion, shell, tokens};
use rune::{El, Pixels, SurfaceFit, TextEdit, Tx, col, el, row, text};
use std::sync::OnceLock;

pub(super) fn show_intro(root: &Root, height: f32) -> bool {
    height >= 540.0
        && root.ui.composer.text.lines().take(4).count() < 4
        && root.app.composer.attachments.is_empty()
        && root.app.composer.annotations.is_empty()
        && root.app.composer.error.is_none()
        && adapter::send_review(root).is_none()
        && !adapter::has_alternate_draft(root)
}

pub(super) fn intro(width: f32) -> El {
    let t = tokens::tokens();
    let (month, day, weekday, hour) = crate::platform::time::today();
    let greeting = match hour {
        5..=10 => "早上好",
        11..=13 => "中午好",
        14..=17 => "下午好",
        _ => "晚上好",
    };
    let narrow = width < 465.0;
    let mut header = row()
        .key("stage-empty")
        .w(width)
        .items_end()
        .pb(22.0)
        .child(
            col()
                .pl(3.0)
                .pb(4.0)
                .gap(9.0)
                .grow(1.0)
                .child(
                    text(format!("{month} 月 {day} 日    {weekday}"))
                        .font(tokens::tabular(tokens::body()))
                        .color(t.text_tertiary),
                )
                .child(
                    text(greeting)
                        .font(kit::serif(if narrow { 31.0 } else { 38.0 }, 48.0, 550.0))
                        .color(t.text),
                ),
        );
    // Rasterize each sky only on first use, sharing the texture across window sizes.
    static SKY: [OnceLock<Option<Pixels>>; 2] = [const { OnceLock::new() }; 2];
    let night = !(5..18).contains(&hour);
    if let Some(pixels) = SKY[usize::from(night)].get_or_init(|| {
        let landscape = include_str!("landscape.svg");
        let night_scene;
        let svg = if night {
            night_scene = landscape.replacen("#day", "#night", 1);
            &night_scene[..]
        } else {
            landscape
        };
        let (w, h, rgba) = rune::image::svg_rgba(svg.as_bytes(), 900).ok()?;
        Some(Pixels::from_rgba(w, h, rgba))
    }) {
        let span = (width - 158.0).clamp(120.0, 360.0);
        header = header.child(
            el().key("chat-landscape")
                .size(span, span / 3.0)
                .pixels_fit(pixels, SurfaceFit::Fit),
        );
    }
    header
}

fn may_copy(root: &Root) -> bool {
    let ui = &root.ui;
    root.app.nav.screen == Screen::Chat
        && !root.app.nav.temporary
        && !root.app.has_chat_surface()
        && !shell::restoring_chat(root)
        && !adapter::first_turn_pending(root)
        && root.app.composer.sending.is_none()
        && root.app.composer.attachments.is_empty()
        && root.app.composer.annotations.is_empty()
        && root.app.composer.branch_from.is_none()
        && root.app.composer.error.is_none()
        && ui.pending_quote.is_none()
        && ui.workspace.starting.is_none()
        && !ui.composer.is_composing()
        && !ui.composer.text.trim().is_empty()
        && crate::ui::workdesk::drafts::can_copy(root)
        && adapter::send_review(root).is_none()
}

pub(super) fn after_editor(root: &Root, width: f32) -> El {
    // Keep the editor still as the action becomes available during typing.
    let t = tokens::tokens();
    let mut line = row()
        .key("chat-continuation")
        .w(width)
        .h(48.0)
        .items_center();
    if may_copy(root) {
        line = line.child(
            row()
                .key("copy-to-work")
                .role("button")
                .focusable(true)
                .label("转为任务草稿")
                .help("把文字复制到 Work，保留当前草稿")
                .items_center()
                .gap(7.0)
                .h(32.0)
                .px(8.0)
                .radius(8.0)
                .hover(t.accent_soft)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(icons::icon("layers", 16.0, t.accent_text))
                .child(
                    text("转为任务草稿")
                        .font(tokens::body())
                        .color(t.accent_text),
                )
                .child(icons::icon("up-right", 13.0, t.accent_text))
                .on_press(|root: &mut Root, tx: &mut Tx| {
                    if may_copy(root) {
                        let prompt = root.ui.composer.text.clone();
                        shell::new_work(root, tx);
                        root.ui.new_work_prompt = TextEdit::new(prompt);
                    }
                }),
        );
    }
    line
}
