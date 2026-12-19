//! Thin Rune-only view adapters for assistant Markdown, unified diffs and
//! rolling counters. No app state, I/O or HTTP lives here.

use std::sync::OnceLock;

use rune::{Color, El, TextStyle, col, row, text};
use rune_kit::{Kit, Markdown, RollingText, TextRole};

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
/// `rune_kit::diff::DiffView` needs an app-owned `DiffState`, so this adapter
/// draws static rows from the unified text directly. Input without a hunk
/// header (empty, binary notice, malformed) degrades to one plain text element.
pub fn unified_diff(kit: &Kit, unified: &str) -> El {
    let mono = kit.ty.mono;
    let added = kit.roles.resolve(TextRole::Added, &kit.c);
    let removed = kit.roles.resolve(TextRole::Removed, &kit.c);
    let Some(first_hunk) = unified.lines().position(|line| line.starts_with("@@ ")) else {
        return text(unified.to_owned())
            .w_full()
            .font(mono)
            .color(kit.c.text_base)
            .wrap_anywhere();
    };

    let mut body = col().key("diff-body").w_full();
    for line in unified.lines().skip(first_hunk) {
        let (color, fill) = if line.starts_with("@@ ") || line.starts_with('\\') {
            (kit.c.text_faint, None)
        } else if line.starts_with('+') {
            (added, Some(kit.c.success.bg))
        } else if line.starts_with('-') {
            (removed, Some(kit.c.danger.bg))
        } else {
            (kit.c.text_base, None)
        };
        let mut line_el = row().w_full().px(10.0);
        if let Some(bg) = fill {
            line_el = line_el.fill(bg);
        }
        body = body.child(line_el.child(
            text(line.to_owned()).w_full().font(mono).color(color).wrap_anywhere(),
        ));
    }
    body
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
