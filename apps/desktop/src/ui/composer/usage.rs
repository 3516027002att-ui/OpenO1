//! Cumulative usage counts cache hits once. Context occupancy is a separate snapshot.

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::api::dto::{ChatRole, NodeVisibility, TokenUsage, WorkRecord, WorkStatus};
use crate::app::state::TokenDisplay;
use crate::ui::{Root, icons, tokens};
use rune::{Align, El, LineCap, Path, Shape, Side, StrokeStyle, col, el, row, text};

pub(super) fn chat_usage(root: &Root) -> Option<El> {
    let usage = dialog_chat_usage(root)?;
    bar(root, ContextTarget::Chat, usage)
}

pub(in crate::ui) fn work_usage(root: &Root, work: &WorkRecord) -> Option<El> {
    // A REST snapshot and local SSE counters can overlap. No common
    // watermark is available, so never add one to the other.
    if reported(work.usage) {
        return bar(root, ContextTarget::Work, work.usage);
    }
    let view = &root.app.works;
    if work.status != WorkStatus::Running || view.selected.as_deref() != Some(&work.id) {
        return None;
    }
    bar(root, ContextTarget::Work, view.live_usage?)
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

fn bar(root: &Root, target: ContextTarget, usage: TokenUsage) -> Option<El> {
    let (scope, key) = match target {
        ContextTarget::Chat => ("对话累计", "composer-usage"),
        ContextTarget::Work => ("任务累计", "work-usage"),
    };
    let token_mode = root.app.prefs.display.token_display;
    let count = match token_mode {
        TokenDisplay::Total => usage.display_total(),
        TokenDisplay::Output => usage.output_tokens,
    };
    let cache = usage.cached_input_tokens;
    if !reported(usage) {
        return None;
    }
    let t = tokens::tokens();
    let mut summary = format!("{} tok", compact_tokens(count));
    let (hit_pct, cov_pct) = cache_metrics_text(usage);
    if let Some(hit) = &hit_pct {
        summary.push_str(&format!(" · 缓存命中率 {hit}"));
        if let Some(cov) = &cov_pct
            && usage.cache_reported_input_tokens < usage.input_tokens
        {
            summary.push_str(&format!(" · 数据覆盖率 {cov}"));
        }
    } else if let Some(hits) = cache {
        summary.push_str(&format!(" · 缓存 {}", compact_tokens(hits)));
    }

    let mode_label = match token_mode {
        TokenDisplay::Total => "总 Token",
        TokenDisplay::Output => "输出 Token",
    };
    let mut help = format!(
        "{scope}（{mode_label}）{} tok\n总计 {} · 输入 {} · 输出 {}",
        format_grouped(count),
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
        .key(key)
        .role("group")
        .label(help.clone())
        .help(help)
        .focusable(true)
        .focus_ring(1.5, 1.0, t.iris_a)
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContextTarget {
    Chat,
    Work,
}

impl ContextTarget {
    fn visible(self, root: &Root) -> bool {
        let ui = &root.ui.compose;
        ui.context_hover.or(ui.context_focus) == Some(self)
    }

    fn update(self, slot: &mut Option<Self>, active: bool) {
        if active {
            *slot = Some(self);
        } else if *slot == Some(self) {
            *slot = None;
        }
    }
}

struct ContextDetails {
    used: u64,
    capacity: u64,
    compact_at: u64,
    active_items: usize,
    compacted_items: usize,
    compacted_tokens: u64,
    percent: u8,
    compacting: bool,
    estimated: bool,
}

impl ContextDetails {
    fn fraction(&self) -> f32 {
        (self.used as f32 / self.capacity as f32).min(1.0)
    }

    fn threshold(&self) -> Option<u64> {
        (1..=self.capacity).contains(&self.compact_at).then_some(self.compact_at)
    }

    fn threshold_label(&self) -> String {
        let Some(target) = self.threshold() else { return "未上报".into() };
        let pct = format_percent(target as f64 / self.capacity as f64);
        format!("{pct}（{} tok）", compact_tokens(target))
    }

    fn notice(&self) -> Option<&'static str> {
        if self.compacting {
            return Some("正在压缩");
        }
        let target = self.threshold()?;
        if self.used >= target {
            Some("已到自动压缩阈值")
        } else if self.used >= target - target / 10 {
            Some("接近自动压缩阈值")
        } else {
            None
        }
    }

    fn color(&self) -> rune::Color {
        let t = tokens::tokens();
        if self.compacting {
            t.accent_text
        } else if self.notice().is_some() {
            t.warn
        } else {
            t.text_secondary
        }
    }
}

fn active_context_stats(root: &Root) -> Option<ContextDetails> {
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
        .then_some(ContextDetails {
            used: stats.used_tokens,
            capacity: stats.max_tokens,
            compact_at: stats.auto_compact_at_tokens,
            active_items: stats.active_items,
            compacted_items: stats.compacted_items,
            compacted_tokens: stats.compacted_tokens,
            percent: stats.percent,
            compacting: app.chat.compacting,
            estimated: stats.is_estimated,
        })
}

fn ring_widget(
    key: &'static str,
    pct_key: &'static str,
    target: ContextTarget,
    stats: ContextDetails,
) -> El {
    let t = tokens::tokens();
    let ratio = stats.fraction();
    let ring_color = stats.color();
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
    let pct_text = if stats.compacting {
        "压缩中".to_owned()
    } else {
        format!("{}%", stats.percent)
    };
    let mut description = format!("上下文占用 {}%，{} / {} tok，自动压缩阈值 {}",
        stats.percent, stats.used, stats.capacity, stats.threshold_label());
    if let Some(info) = stats.notice() {
        description.push('，');
        description.push_str(info);
    }
    row()
        .key(key)
        .role("status")
        .label(description)
        .focusable(true)
        .focus_ring(1.5, 1.0, t.iris_a)
        .h(28.0)
        .px(6.0)
        .gap(5.0)
        .radius(tokens::RADIUS_SM)
        .items_center()
        .hover(t.text.alpha(0.05))
        .on_hover_change(move |root: &mut Root, inside: bool, _| {
            target.update(&mut root.ui.compose.context_hover, inside);
        })
        .on_focus_change(move |root: &mut Root, focused, tx| {
            target.update(&mut root.ui.compose.context_focus, focused && tx.focus_visible());
        })
        .child(el().size(size, size).min_w(size).min_h(size).shape(shape))
        .child(
            text(pct_text)
                .key(pct_key)
                .font(tokens::tabular(tokens::caption()))
                .color(ring_color),
        )
}

fn tooltip_card(
    key: &'static str,
    anchor: &'static str,
    stats: ContextDetails,
    usage: Option<TokenUsage>,
    footer_hint: Option<&'static str>,
) -> El {
    let t = tokens::tokens();
    let ratio = stats.fraction();
    let fill_color = stats.color();
    let bar_w = 228.0_f32;
    let filled_w = (bar_w * ratio).clamp(if ratio > 0.0 { 3.0 } else { 0.0 }, bar_w);
    let mut progress_bar = el()
        .w(bar_w)
        .h(5.0)
        .radius(3.0)
        .fill(t.text.alpha(0.10))
        .child(el().w(filled_w).h(5.0).radius(3.0).fill(fill_color));
    if let Some(target) = stats.threshold() {
        let threshold_x = (bar_w * target as f32 / stats.capacity as f32).min(bar_w - 1.5);
        progress_bar = progress_bar.child(
            el().w(1.5)
                .h(7.0)
                .pin(Some(threshold_x), Some(-1.0), None, None)
                .fill(t.text.alpha(0.32)),
        );
    }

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
        .padding(tokens::S3)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_LG)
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
                    text(format!("{}%", stats.percent))
                        .font(tokens::tabular(rune::TextStyle::new(13.0, 600.0).lh(18.0)))
                        .color(fill_color),
                ),
        )
        .child(progress_bar)
        .child(stat_row(
            if stats.estimated { "估算 / 上限" } else { "当前 / 上限" },
            format!(
                "{} / {}",
                format_grouped(stats.used),
                format_grouped(stats.capacity)
            ),
        ))
        .child(stat_row("活跃消息", format!("{} 条", stats.active_items)));

    if stats.compacted_items > 0 {
        card = card.child(stat_row(
            "已压缩历史",
            format!(
                "{} 条（约 {} tok）",
                stats.compacted_items,
                compact_tokens(stats.compacted_tokens)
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
    card = card.child(stat_row("自动压缩阈值", stats.threshold_label()));
    if let Some(info) = stats.notice() {
        card = card.child(text(info).font(tokens::caption()).color(fill_color));
    }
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
        ContextTarget::Chat,
        stats,
    ))
}

pub(in crate::ui) fn context_tooltip(root: &Root) -> Option<El> {
    if !ContextTarget::Chat.visible(root) || root.ui.compose.menu.is_some() {
        return None;
    }
    let stats = active_context_stats(root)?;
    Some(tooltip_card(
        "composer-context-tooltip",
        "composer-context",
        stats,
        dialog_chat_usage(root),
        Some("输入 /compact 可手动压缩上下文"),
    ))
}

fn active_work_context_stats(root: &Root, work: &WorkRecord) -> Option<ContextDetails> {
    let view = &root.app.works;
    if view.selected.as_deref() != Some(&work.id) {
        return None;
    }
    let stats = view.context_stats.as_ref()?;
    (stats.max_tokens > 0 && (stats.total_items > 0 || stats.used_tokens > 0 || stats.compacted_items > 0))
        .then_some(ContextDetails {
            used: stats.used_tokens,
            capacity: stats.max_tokens,
            compact_at: stats.auto_compact_at_tokens,
            active_items: stats.active_items,
            compacted_items: stats.compacted_items,
            compacted_tokens: stats.compacted_tokens,
            percent: stats.percent,
            compacting: false,
            estimated: stats.is_estimated,
        })
}

pub(in crate::ui) fn work_context_ring(root: &Root, work: &WorkRecord) -> Option<El> {
    let stats = active_work_context_stats(root, work)?;
    Some(ring_widget(
        "work-composer-context",
        "work-composer-context-pct",
        ContextTarget::Work,
        stats,
    ))
}

pub(in crate::ui) fn work_context_tooltip(root: &Root) -> Option<El> {
    if !ContextTarget::Work.visible(root)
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
        stats,
        usage,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::ChatContextStats;

    #[test]
    fn context_focus_shows_reported_threshold_and_dismisses_without_changing_focus() {
        let mut root = Root::new();
        root.app.chat.chat_id = Some("active".into());
        root.app.chat.context_stats = Some(ChatContextStats {
            used_tokens: 610,
            max_tokens: 1_000,
            auto_compact_at_tokens: 675,
            percent: 61,
            ..Default::default()
        });
        let mut rt = rune::Runtime::new(root, |root, _| {
            col().key("root").size(500.0, 420.0).items_end().justify_end()
                .children(context_ring(root))
                .children(context_tooltip(root))
        }, (500.0, 420.0), rune::Env::new(false, 1.0));
        rt.frame(1.0 / 60.0);
        rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("composer-context-tooltip").is_some());
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some("67.5%（675 tok）")));
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some("接近自动压缩阈值")));
        rt.update(|root, _| root.app.chat.context_stats.as_mut().unwrap().auto_compact_at_tokens = 0);
        rt.frame(1.0 / 60.0);
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some("未上报")));
        assert!(!rt.elements().iter().any(|e| e.text.as_deref() == Some("接近自动压缩阈值")));
        rt.update(|root, _| assert!(root.ui.compose.dismiss()));
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("composer-context-tooltip").is_none());
        assert_eq!(rt.presented_focus_key(), Some("composer-context"));
    }

    #[test]
    fn selected_token_mode_has_the_same_count_in_the_label_and_summary() {
        let mut root = Root::new();
        root.app.prefs.display.token_display = TokenDisplay::Output;
        let mut rt = rune::Runtime::new(root, |root, _| {
            bar(root, ContextTarget::Chat, TokenUsage::with_cache_metrics(900, 100, None, 1000)).unwrap()
        }, (600.0, 80.0), rune::Env::new(false, 1.0));
        for (mode, summary, stats) in [
            (TokenDisplay::Output, "100 tok", "输出 Token）100 tok"),
            (TokenDisplay::Total, "1K tok", "总 Token）1,000 tok"),
        ] {
            rt.update(|root, _| root.app.prefs.display.token_display = mode);
            rt.frame(1.0 / 60.0);
            let nodes = rt.elements();
            let find = |key: &str| nodes.iter().find(|e| e.key.as_deref() == Some(key)).unwrap();
            assert_eq!(find("usage-tokens").text.as_deref(), Some(summary));
            let label = find("composer-usage").accessible_name.as_deref().unwrap();
            assert!(label.contains(stats), "{label}");
            assert!(label.contains("输入 900") && label.contains("输出 100"));
            assert!(label.contains("未上报"));
        }
    }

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
