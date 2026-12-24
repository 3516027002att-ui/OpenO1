//! Thin Rune-only view adapters for assistant Markdown, unified diffs and
//! rolling counters. No app state, I/O or HTTP lives here.

use std::sync::OnceLock;

use rune::{Color, El, TextStyle, col, row, text};
use rune_kit::{Kit, Markdown, RollingText};

use crate::ui::tokens;

pub const DIFF_COLLAPSE_LINES: usize = 200;

/// Neutral, brand-free kit (light, matching the pearl-white product ground).
pub fn neutral_kit() -> &'static Kit {
    static KIT: OnceLock<Kit> = OnceLock::new();
    KIT.get_or_init(|| Kit::neutral(false))
}

/// Render assistant Markdown (headings, paragraphs, lists, highlighted code
/// fences, inline code and links).
///
/// Empty or whitespace-only input degrades to a plain body-text element.
pub fn markdown_block(kit: &Kit, src: &str) -> El {
    if src.trim().is_empty() {
        return text(src.to_owned())
            .font(kit.ty.body)
            .color(kit.c.text_base)
            .wrap();
    }
    Markdown::borrowed().build_str(kit, src)
}

/// The caller owns the file header, counts and rollback action. Draw the
/// body once, preserving the +/- signs as well as line colouring.
///
/// Honours `tokens::Display` preferences (appearance & reduced transparency),
/// assigns stable per-line keys, and caps very large diffs to `DIFF_COLLAPSE_LINES`
/// unless `expanded` is true.
pub fn unified_diff(kit: &Kit, scope: &str, unified: &str, expanded: bool) -> (El, usize) {
    let t = tokens::tokens();
    let mono = tokens::tabular(tokens::mono());
    let Some(first_hunk) = unified.lines().position(|line| line.starts_with("@@ ")) else {
        let _ = kit;
        let line_count = unified.lines().count();
        let display_text = if !expanded && line_count > DIFF_COLLAPSE_LINES {
            unified
                .lines()
                .take(DIFF_COLLAPSE_LINES)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            unified.to_owned()
        };
        return (
            text(display_text)
                .key("diff-body")
                .w_full()
                .font(mono)
                .color(t.text)
                .wrap_anywhere(),
            line_count.saturating_sub(DIFF_COLLAPSE_LINES),
        );
    };

    let all_lines: Vec<&str> = unified.lines().skip(first_hunk).collect();
    let total = all_lines.len();
    let shown = if expanded {
        total
    } else {
        total.min(DIFF_COLLAPSE_LINES)
    };
    let mut body = col().key("diff-body").w_full();
    for (idx, line) in all_lines.iter().take(shown).enumerate() {
        let (color, fill) = if line.starts_with("@@ ") || line.starts_with('\\') {
            (t.text_tertiary, None)
        } else if line.starts_with('+') {
            (t.diff_add_fg, Some(t.diff_add_bg))
        } else if line.starts_with('-') {
            (t.diff_del_fg, Some(t.diff_del_bg))
        } else {
            (t.text, None)
        };
        let mut line_el = row()
            .key(format!("{scope}-diff-line-{idx}"))
            .w_full()
            .px(10.0);
        if let Some(bg) = fill {
            line_el = line_el.fill(bg);
        }
        body = body.child(line_el.child(
            text((*line).to_owned())
                .w_full()
                .font(mono)
                .color(color)
                .wrap_anywhere(),
        ));
    }
    (body, total.saturating_sub(shown))
}

/// Per-digit rolling counter with tabular numerals.
///
/// Non-finite or extreme values (`|value| >= 1e15` or `0 < |value| < 1e-9`)
/// degrade to a plain `text` element instead of a rolling reel.
pub fn rolling_number(kit: &Kit, key: &str, value: f64, font: TextStyle, color: Color) -> El {
    let font = if font.features.contains("tnum") {
        font
    } else {
        font.features("'tnum' 1")
    };
    let label = if value == 0.0 {
        "0".to_owned()
    } else {
        format!("{value}")
    };
    if !value.is_finite() || value.abs() >= 1e15 || (value != 0.0 && value.abs() < 1e-9) {
        return text(label).font(font).color(color);
    }
    RollingText::new(key, label)
        .value(value)
        .font(font)
        .color(color)
        .reduced_motion(crate::ui::tokens::display_preferences().reduced_motion())
        .build(kit)
        // Kit gives digit slots 0.15 em of negative margin for italic glyphs.
        // Reserve it on the reel itself so both end slots stay in bounds.
        .px(font.size * 0.15)
}
