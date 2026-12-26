//! Render ANSI output against a light, readable surface. Only the active
//! grid carries styles, the virtual scrollback stores selectable plain text.
use super::process::Run;
use crate::ui::tokens;
use rune::{Color, Span};

fn color(ink: vt100::Color, default: Color) -> Color {
    use vt100::Color::{Default, Idx, Rgb};
    match ink {
        Default => default,
        Rgb(r, g, b) => Color::srgb_u8(r, g, b),
        Idx(index @ 0..=15) => Color::srgb(
            [
                0x232725, 0xa83436, 0x22754b, 0x8d620c, 0x345992, 0x824086, 0x1a6974, 0x565c59,
                0x646e69, 0xc34040, 0x228659, 0x996714, 0x386ab5, 0x9d5499, 0x16828b, 0x39443e,
            ][usize::from(index)],
        ),
        Idx(index @ 16..=231) => {
            let i = index - 16;
            let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            Color::srgb_u8(level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        Idx(index) => {
            let v = 8 + (index - 232) * 10;
            Color::srgb_u8(v, v, v)
        }
    }
}

pub(super) fn spans(styles: &[Run], direct: bool) -> Vec<Span> {
    let t = tokens::tokens();
    styles
        .iter()
        .map(|run| {
            let ink = run.ink;
            let mut fg = color(ink.foreground, t.text);
            let mut bg = color(ink.background, t.sidebar_bg);
            if ink.inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if ink.cursor && direct {
                fg = t.card;
                bg = t.accent;
            }
            let mut span = Span::new(run.start, run.end).color(fg);
            if ink.bold {
                span = span.bold();
            }
            if ink.underline {
                span = span.underline(fg);
            }
            if bg != t.sidebar_bg {
                span = span.bg(bg, 0.0);
            }
            span
        })
        .collect()
}
