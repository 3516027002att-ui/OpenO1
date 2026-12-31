//! Thin Rune-only view adapters for assistant Markdown, unified diffs and
//! rolling counters. No app state, I/O or HTTP lives here.

use std::sync::OnceLock;

use rune::{Color, El, Family, TextStyle, col, row, text};
use rune_kit::{Kit, Markdown, MarkdownStyle, RollingText};

use crate::app::state::ReplySize;
use crate::ui::tokens;

pub const DIFF_COLLAPSE_LINES: usize = 200;

/// Neutral, brand-free kit (light, matching the pearl-white product ground).
pub fn neutral_kit() -> &'static Kit {
    static KIT: OnceLock<Kit> = OnceLock::new();
    KIT.get_or_init(|| Kit::neutral(false))
}

pub(super) fn serif(size: f32, line: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
        .family(Family::Named(
            "Georgia, Noto Serif SC, Source Han Serif SC, Songti SC, SimSun",
        ))
        .lh(line)
}

/// The preview and transcript use the same metrics. Keep interface text
/// and the standalone diff viewer independent of the reading preference.
pub(super) fn reply_font(size: ReplySize) -> TextStyle {
    let (size, line) = match size {
        ReplySize::Small => (14.0, 22.0),
        ReplySize::Normal => (15.0, 24.0),
        ReplySize::Large => (18.0, 28.0),
    };
    serif(size, line, 400.0)
}

pub fn markdown_block(scope: &str, src: &str, width: f32, streaming: bool, animate: bool) -> El {
    let t = tokens::tokens();
    let body = reply_font(tokens::display_preferences().local.reply_size);
    let scale = body.size / 15.0;
    let heading = |size: f32, line: f32| serif(size * scale, line * scale, 650.0);
    let style = MarkdownStyle::from_kit(neutral_kit())
        .text(t.text)
        .muted(t.text_secondary)
        .text_width(width)
        .body_font(body)
        .strong_weight(650.0)
        .heading_font(1, heading(22.0, 30.0))
        .heading_font(2, heading(19.0, 27.0))
        .heading_font(3, heading(17.0, 24.0))
        .heading_font(4, heading(15.0, 22.0))
        .heading_margin(1, 22.0, 12.0)
        .heading_margin(2, 20.0, 10.0)
        .heading_margin(3, 16.0, 8.0)
        .paragraph_margin(0.0, 12.0)
        .list(24.0, 6.0)
        .list_nested_indent(18.0, 26.0)
        .quote(t.bg.mix(t.text, 0.21), 2.0, 12.0, t.text_secondary)
        .link(t.accent_text)
        .rule(t.separator)
        .inline_code_font(13.0 / 15.0, 450.0)
        .inline_code_bg(t.bg.mix(t.text, 0.06))
        .code_block_font(TextStyle::new(13.0 * scale, 400.0).mono().lh(19.0 * scale))
        .code_block(t.sidebar_bg, t.separator)
        .code_block_radius(12.0)
        .code_block_padding(14.0, 12.0)
        .code_margin(12.0, 16.0)
        .table(t.separator, t.sidebar_bg)
        .table_font(TextStyle::new(14.0 * scale, 400.0).lh(20.0 * scale))
        .table_tabular_figures(true)
        .table_header_weight(600.0)
        .table_cell_padding(12.0, 8.0)
        .table_margin(12.0, 16.0)
        .table_fade(12.0);
    let animate = streaming && animate && !tokens::display_preferences().reduced_motion();
    // AgentMessage can replace the whole prefix between deltas, even with a
    // same-length body. Use Rune's checked incremental cache, which reuses
    // settled blocks without assuming that the stream is append-only.
    Markdown::borrowed()
        .key(format!("{scope}/answer"))
        .streaming(streaming)
        .streaming_motion(animate)
        .reveal_graphemes(if animate { 0.105 } else { 0.0 })
        .selectable(true)
        .scroll_wide(true)
        .wrap_anywhere(true)
        .render_str(&style, src)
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
        body = body.child(
            line_el.child(
                text((*line).to_owned())
                    .w_full()
                    .font(mono)
                    .color(color)
                    .wrap_anywhere(),
            ),
        );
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
