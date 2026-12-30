//! The composer shows cumulative usage across the active dialog (never a
//! single-call label) plus a context-window ring next to the send button with
//! a hover detail card. Cache hits are already part of input tokens.

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::api::dto::{
    ChatContextStats, ChatRole, NodeVisibility, TokenUsage, WorkContextStats, WorkRecord,
    WorkStatus,
};
use crate::app::state::TokenDisplay;
use crate::ui::{Root, icons, tokens};
use rune::{Align, El, LineCap, Path, Shape, Side, StrokeStyle, col, el, row, text};

pub(super) fn chat_usage(root: &Root) -> Option<El> {
    let usage = dialog_chat_usage(root)?;
    bar(root, "对话累计", usage)
}

pub(in crate::ui) fn work_usage(root: &Root, work: &WorkRecord) -> Option<El> {
    // A REST snapshot and local SSE counters can overlap. No common
    // watermark is available, so never add one to the other.
    if reported(work.usage) {
        return bar(root, "任务累计", work.usage);
    }
    let view = &root.app.works;
    if work.status != WorkStatus::Running || view.selected.as_deref() != Some(&work.id) {
        return None;
    }
    bar(root, "任务累计", view.live_usage?)
}

fn dialog_chat_usage(root: &Root) -> Option<TokenUsage> {
    let app = &root.app;
    if !app.has_chat_surface() {
        return None;
    }
    let mut total = TokenUsage::default();
    let mut any = false;

    if let Some(branch_total) = app.chat.tree.as_ref().and_then(|t| t.branch_usage)
        && reported(branch_total)
    {
        total = branch_total;
        any = true;
    } else {
        for node in app.visible_nodes() {
            if node.role != ChatRole::Assistant || node.visibility != NodeVisibility::Visible {
                continue;
            }
            let mut u = node.usage.unwrap_or_default();
            if u.cached_input_tokens.is_none()
                && let Some(hit) = node
                    .metadata
                    .get("prompt_cache_hit_tokens")
                    .and_then(serde_json::Value::as_u64)
            {
                u.cached_input_tokens = Some(hit);
                u.cache_reported_input_tokens = u.input_tokens;
            }
            if reported(u) {
                total = add_usage(total, u);
                any = true;
            }
        }
    }

    // Include an in-flight or just-finished turn not yet persisted into the
    // visible lineage snapshot, avoiding double counting after tree refresh.
    if !app.chat.has_more_after
        && let Some(live) = app.visible_live()
        && (live.active || live.final_reply)
        && reported(live.usage)
    {
        let already_persisted = live
            .turn_id
            .as_deref()
            .is_some_and(|tid| app.chat.contains_reply(tid));
        if !already_persisted {
            total = add_usage(total, live.usage);
            any = true;
        }
    }

    any.then_some(total)
}

fn add_usage(mut lhs: TokenUsage, rhs: TokenUsage) -> TokenUsage {
    let lhs_total = lhs.display_total();
    let rhs_total = rhs.display_total();
    lhs += rhs;
    lhs.total_tokens = lhs_total.saturating_add(rhs_total);
    lhs
}

fn reported(usage: TokenUsage) -> bool {
    usage.display_total() > 0 || usage.cached_input_tokens.is_some()
}

fn format_percent(ratio: f64) -> String {
    let pct = (ratio * 1000.0).round().clamp(0.0, 1000.0) / 10.0;
    if pct.fract().abs() < f64::EPSILON {
        format!("{:.0}%", pct)
    } else {
        format!("{pct:.1}%")
    }
}

fn cache_metrics_text(usage: TokenUsage) -> (Option<String>, Option<String>) {
    let hit = usage.cache_hit_rate().map(format_percent);
    let cov = usage.cache_coverage().map(format_percent);
    (hit, cov)
}

fn compact_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 100_000 {
        format_trimmed_tenths(n as f64 / 1_000.0, "K")
    } else if n < 1_000_000 {
        format!("{:.0}K", n as f64 / 1_000.0)
    } else if n < 10_000_000 {
        format_trimmed_tenths(n as f64 / 1_000_000.0, "M")
    } else {
        format!("{:.0}M", n as f64 / 1_000_000.0)
    }
}

fn format_trimmed_tenths(val: f64, suffix: &str) -> String {
    let rounded = (val * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{:.0}{suffix}", rounded)
    } else {
        format!("{rounded:.1}{suffix}")
    }
}

fn format_grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn bar(root: &Root, scope: &'static str, usage: TokenUsage) -> Option<El> {
    let token_mode = root.app.prefs.display.token_display;
    let count = match token_mode {
        TokenDisplay::Total => usage.display_total(),
        TokenDisplay::Output => usage.output_tokens,
    };
    let cache = usage.cached_input_tokens;
    // Missing per-provider counters are represented as `None`. Never claim
    // zero cache hits when the provider omitted cache metrics.
    if count == 0 && cache.is_none() {
        return None;
    }
    let t = tokens::tokens();
    let mut summary = String::new();
    if count > 0 {
        summary.push_str(&format!("{} tok", compact_tokens(count)));
    }
    let (hit_pct, cov_pct) = cache_metrics_text(usage);
    if let Some(hit) = &hit_pct {
        if !summary.is_empty() {
            summary.push_str(" · ");
        }
        summary.push_str(&format!("缓存命中率 {hit}"));
        if let Some(cov) = &cov_pct
            && usage.cache_reported_input_tokens < usage.input_tokens
        {
            summary.push_str(&format!(" · 数据覆盖率 {cov}"));
        }
    } else if let Some(hits) = cache
        && hits > 0
    {
        if !summary.is_empty() {
            summary.push_str(" · ");
        }
        summary.push_str(&format!("缓存 {}", compact_tokens(hits)));
    }

    let mode_label = match token_mode {
        TokenDisplay::Total => "总 Token",
        TokenDisplay::Output => "输出 Token",
    };
    let mut help = format!(
        "{scope}（{mode_label}）：{} tok（输入 {} / 输出 {}）",
        format_grouped(usage.display_total()),
        format_grouped(usage.input_tokens),
        format_grouped(usage.output_tokens),
    );
    match (cache, hit_pct, cov_pct) {
        (Some(hits), Some(hit), Some(cov)) => help.push_str(&format!(
            " · 缓存命中 {} / 已上报输入 {}（命中率 {hit}，覆盖率 {cov}，已计入输入总量）",
            format_grouped(hits),
            format_grouped(usage.cache_reported_input_tokens),
        )),
        (Some(hits), Some(hit), None) => help.push_str(&format!(
            " · 缓存命中 {}（命中率 {hit}，已计入输入总量）",
            format_grouped(hits)
        )),
        (Some(hits), None, _) => help.push_str(&format!(
            " · 缓存 {}（已计入输入总量）",
            format_grouped(hits)
        )),
        (None, _, _) if usage.input_tokens > 0 => {
            help.push_str(" · 缓存命中：未上报（或旧记录缺少依据）");
        }
        (None, _, _) => {}
    }

    let line = row()
        .key("composer-usage")
        .role("group")
        .label(scope)
        .help(help)
        .w_full()
        .min_w(0.0)
        .px(8.0)
        .gap(5.0)
        .flex_wrap()
        .justify_end()
        .items_center()
        .child(icons::icon("database", 13.0, t.text_secondary))
        .child(
            text(summary)
                .key("usage-tokens")
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary),
        );
    Some(line)
}

fn active_context_stats(root: &Root) -> Option<&ChatContextStats> {
    let app = &root.app;
    if !app.has_chat_surface() {
        return None;
    }
    let stats = app
        .chat
        .context_stats
        .as_ref()
        .or_else(|| app.chat.tree.as_ref().and_then(|t| t.context_stats.as_ref()))?;
    (stats.max_tokens > 0
        && (stats.total_items > 0 || stats.used_tokens > 0 || stats.compacted_items > 0))
        .then_some(stats)
}

fn ring_widget(
    key: &'static str,
    pct_key: &'static str,
    used_tokens: u64,
    max_tokens: u64,
    percent: u8,
    compacting: bool,
    on_hover: impl Fn(&mut Root, bool) + 'static,
) -> El {
    let t = tokens::tokens();
    let ratio = (used_tokens as f32 / max_tokens.max(1) as f32).clamp(0.0, 1.0);
    let ring_color = if percent >= 85 {
        t.error
    } else if percent >= 65 {
        t.warn
    } else {
        t.text_secondary
    };
    let track_color = t.text.alpha(0.14);
    let size = 15.0_f32;
    let center = [size * 0.5, size * 0.5];
    let radius = 5.6_f32;
    let stroke_w = 1.9_f32;
    let track_style = StrokeStyle::new();
    let arc_style = StrokeStyle::new().with_cap(LineCap::Round);
    let mut shape = Shape::new().stroke_path_styled(
        &Path::arc(center, radius, -FRAC_PI_2, -FRAC_PI_2 + TAU),
        stroke_w,
        &track_style,
        track_color,
    );
    if ratio > 0.0 {
        let sweep = (ratio * TAU).max(0.08).min(TAU - 0.001);
        shape = shape.stroke_path_styled(
            &Path::arc(center, radius, -FRAC_PI_2, -FRAC_PI_2 + sweep),
            stroke_w,
            &arc_style,
            ring_color,
        );
    }
    let pct_text = if compacting {
        "压缩中".to_owned()
    } else {
        format!("{percent}%")
    };
    row()
        .key(key)
        .role("status")
        .label(format!("上下文占用 {percent}%"))
        .h(28.0)
        .px(6.0)
        .gap(5.0)
        .radius(tokens::RADIUS_SM)
        .items_center()
        .hover(t.text.alpha(0.05))
        .on_hover_change(move |root: &mut Root, inside: bool, _| {
            on_hover(root, inside);
        })
        .child(el().size(size, size).min_w(size).min_h(size).shape(shape))
        .child(
            text(pct_text)
                .key(pct_key)
                .font(tokens::tabular(tokens::caption()))
                .color(if percent >= 85 {
                    t.error
                } else {
                    t.text_secondary
                }),
        )
}

#[allow(clippy::too_many_arguments)]
fn tooltip_card(
    key: &'static str,
    anchor: &'static str,
    used_tokens: u64,
    max_tokens: u64,
    auto_compact_at_tokens: u64,
    active_items: usize,
    compacted_items: usize,
    compacted_tokens: u64,
    percent: u8,
    usage: Option<TokenUsage>,
    footer_hint: Option<&'static str>,
) -> El {
    let t = tokens::tokens();
    let ratio = (used_tokens as f32 / max_tokens.max(1) as f32).clamp(0.0, 1.0);
    let fill_color = if percent >= 85 {
        t.error
    } else if percent >= 65 {
        t.warn
    } else {
        t.accent_text
    };
    let bar_w = 228.0_f32;
    let filled_w = (bar_w * ratio).clamp(if ratio > 0.0 { 3.0 } else { 0.0 }, bar_w);
    let auto_ratio =
        (auto_compact_at_tokens as f32 / max_tokens.max(1) as f32).clamp(0.0, 1.0);
    let threshold_x = (bar_w * auto_ratio).clamp(0.0, bar_w - 1.5);

    let progress_bar = el()
        .w(bar_w)
        .h(5.0)
        .radius(3.0)
        .fill(t.text.alpha(0.10))
        .child(el().w(filled_w).h(5.0).radius(3.0).fill(fill_color))
        .child(
            el().w(1.5)
                .h(7.0)
                .pin(Some(threshold_x), Some(-1.0), None, None)
                .fill(t.text.alpha(0.32)),
        );

    let stat_row = |label: &'static str, value: String| {
        row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(12.0)
            .child(
                text(label)
                    .font(tokens::caption())
                    .color(t.text_secondary),
            )
            .child(
                text(value)
                    .font(tokens::tabular(tokens::caption()))
                    .color(t.text),
            )
    };

    let mut card = col()
        .key(key)
        .role("tooltip")
        .anchored_fit(anchor, Side::Top, Align::End, 8.0)
        .anchored_in("root")
        .w(252.0)
        .padding(12.0)
        .gap(8.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .raise()
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text("上下文占用")
                        .font(rune::TextStyle::new(13.0, 600.0).lh(18.0))
                        .color(t.text),
                )
                .child(
                    text(format!("{percent}%"))
                        .font(tokens::tabular(rune::TextStyle::new(13.0, 600.0).lh(18.0)))
                        .color(fill_color),
                ),
        )
        .child(progress_bar)
        .child(stat_row(
            "当前 / 上限",
            format!(
                "{} / {}",
                format_grouped(used_tokens),
                format_grouped(max_tokens)
            ),
        ))
        .child(stat_row("活跃消息", format!("{active_items} 条")));

    if compacted_items > 0 {
        card = card.child(stat_row(
            "已压缩历史",
            format!(
                "{compacted_items} 条（约 {} tok）",
                compact_tokens(compacted_tokens)
            ),
        ));
    }
    if let Some(usage) = usage {
        let (hit, cov) = cache_metrics_text(usage);
        match (hit, cov) {
            (Some(hit), Some(cov)) => {
                card = card.child(stat_row("缓存命中率", hit));
                card = card.child(stat_row("数据覆盖率", cov));
            }
            (Some(hit), None) => {
                card = card.child(stat_row("缓存命中率", hit));
            }
            (None, Some(cov)) if usage.input_tokens > 0 => {
                card = card.child(stat_row("缓存命中率", "未上报".to_string()));
                card = card.child(stat_row("数据覆盖率", cov));
            }
            (None, None) if usage.input_tokens > 0 => {
                card = card.child(stat_row("缓存命中率", "未上报".to_string()));
            }
            _ => {}
        }
    }
    card = card.child(stat_row(
        "自动压缩阈值",
        format!("80%（{} tok）", compact_tokens(auto_compact_at_tokens)),
    ));
    if let Some(hint) = footer_hint {
        card = card.child(text(hint).font(tokens::caption()).color(t.text_tertiary));
    }
    if !tokens::display_preferences().reduced_transparency() {
        card = card.shadow(5.0, 20.0, t.text.alpha(0.10));
    }
    card
}

pub(super) fn context_ring(root: &Root) -> Option<El> {
    let stats = active_context_stats(root)?;
    Some(ring_widget(
        "composer-context",
        "composer-context-pct",
        stats.used_tokens,
        stats.max_tokens,
        stats.percent,
        root.app.chat.compacting,
        |root, inside| root.ui.compose.context_hover = inside,
    ))
}

pub(in crate::ui) fn context_tooltip(root: &Root) -> Option<El> {
    if !root.ui.compose.context_hover || root.ui.compose.menu.is_some() {
        return None;
    }
    let stats = active_context_stats(root)?;
    Some(tooltip_card(
        "composer-context-tooltip",
        "composer-context",
        stats.used_tokens,
        stats.max_tokens,
        stats.auto_compact_at_tokens,
        stats.active_items,
        stats.compacted_items,
        stats.compacted_tokens,
        stats.percent,
        dialog_chat_usage(root),
        Some("输入 /compact 可手动压缩上下文"),
    ))
}

fn active_work_context_stats<'a>(root: &'a Root, work: &WorkRecord) -> Option<&'a WorkContextStats> {
    let view = &root.app.works;
    if view.selected.as_deref() != Some(&work.id) {
        return None;
    }
    let stats = view.context_stats.as_ref()?;
    (stats.max_tokens > 0 && (stats.total_items > 0 || stats.used_tokens > 0 || stats.compacted_items > 0))
        .then_some(stats)
}

pub(in crate::ui) fn work_context_ring(root: &Root, work: &WorkRecord) -> Option<El> {
    let stats = active_work_context_stats(root, work)?;
    Some(ring_widget(
        "work-composer-context",
        "work-composer-context-pct",
        stats.used_tokens,
        stats.max_tokens,
        stats.percent,
        false,
        |root, inside| root.ui.compose.work_context_hover = inside,
    ))
}

pub(in crate::ui) fn work_context_tooltip(root: &Root) -> Option<El> {
    if !root.ui.compose.work_context_hover
        || root.ui.workspace.permission_menu_open()
        || !crate::ui::workdesk::work_conversation_visible(root)
    {
        return None;
    }
    let work = root.app.selected_work()?;
    if !crate::ui::workdesk::conversation::injection_visible(root, work) {
        return None;
    }
    let stats = active_work_context_stats(root, work)?;
    let usage = if reported(work.usage) {
        Some(work.usage)
    } else {
        root.app.works.live_usage
    };
    Some(tooltip_card(
        "work-context-tooltip",
        "work-composer-context",
        stats.used_tokens,
        stats.max_tokens,
        stats.auto_compact_at_tokens,
        stats.active_items,
        stats.compacted_items,
        stats.compacted_tokens,
        stats.percent,
        usage,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_metrics_text_matches_three_turn_baseline_and_distinguishes_zero_from_unknown() {
        let mut total = TokenUsage::default();
        total = add_usage(total, TokenUsage::with_cache_metrics(10_000, 0, None, 10_000));
        total = add_usage(
            total,
            TokenUsage::with_cache_metrics(10_000, 0, Some(8_000), 10_000),
        );
        total = add_usage(
            total,
            TokenUsage::with_cache_metrics(10_000, 0, Some(0), 10_000),
        );
        assert_eq!(
            cache_metrics_text(total),
            (Some("40%".into()), Some("66.7%".into()))
        );
        assert_eq!(
            cache_metrics_text(TokenUsage::with_cache_metrics(10_000, 0, Some(0), 10_000)),
            (Some("0%".into()), Some("100%".into()))
        );
        assert_eq!(
            cache_metrics_text(TokenUsage::with_cache_metrics(10_000, 0, None, 10_000)),
            (None, Some("0%".into()))
        );
    }
}
