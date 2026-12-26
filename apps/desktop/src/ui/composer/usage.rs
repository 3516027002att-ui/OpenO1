//! The composer shows a single reported usage record. Cache hits are already
//! part of input tokens. They never increase the amount shown as the total.

use crate::api::dto::{ChatRole, NodeVisibility, TokenUsage, WorkRecord, WorkStatus};
use crate::app::state::TokenDisplay;
use crate::ui::{Root, tokens};
use rune::{El, row, text};

pub(super) fn chat_usage(root: &Root) -> Option<El> {
    let app = &root.app;
    if !app.has_chat_surface() {
        return None;
    }
    if let Some(live) = app.visible_live()
        && (live.active || live.final_reply)
        && reported(live.usage)
    {
        // A TokenCount is a single model call. Only TurnComplete carries
        // the entire turn, including any preceding tool rounds.
        let scope = if live.active {
            "本次调用"
        } else {
            "最近回复"
        };
        return bar(root, scope, live.usage);
    }
    // An older, paginated window cannot establish the latest reply.
    if app.chat.has_more_after {
        return None;
    }
    let node = app.visible_nodes().iter().rev().find(|node| {
        node.role == ChatRole::Assistant && node.visibility == NodeVisibility::Visible
    })?;
    let mut usage = node.usage.unwrap_or_default();
    if usage.cached_input_tokens == 0 {
        usage.cached_input_tokens = node
            .metadata
            .get("prompt_cache_hit_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
    }
    bar(root, "最近回复", usage)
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
    bar(root, "查看期间", view.live_usage?)
}

fn reported(usage: TokenUsage) -> bool {
    usage.display_total() > 0 || usage.cached_input_tokens > 0
}

fn bar(root: &Root, scope: &'static str, usage: TokenUsage) -> Option<El> {
    let (label, count) = match root.app.prefs.display.token_display {
        TokenDisplay::Total => ("总 Token", usage.display_total()),
        TokenDisplay::Output => ("输出 Token", usage.output_tokens),
    };
    let cache = usage.cached_input_tokens;
    // Missing per-provider counters are deserialized as zero. Never infer
    // output by subtraction or claim zero cache hits when it was omitted.
    if count == 0 && cache == 0 {
        return None;
    }
    let t = tokens::tokens();
    let mut line = row()
        .key("composer-usage")
        .role("group")
        .label(scope)
        .w_full()
        .min_w(0.0)
        .px(8.0)
        .gap(12.0)
        .flex_wrap()
        .justify_end()
        .items_center();
    let metric = |key: &'static str, value: String| {
        text(value)
            .key(key)
            .font(tokens::tabular(tokens::caption()))
            .color(t.text_secondary)
    };
    if scope == "查看期间" || scope == "本次调用" {
        line = line.child(metric("usage-scope", scope.to_owned()));
    }
    if count > 0 {
        line = line.child(metric("usage-tokens", format!("{label}  {count}")).help(scope));
    }
    if cache > 0 {
        line = line.child(
            metric("usage-cache", format!("缓存  {cache}"))
                .help("缓存命中的输入 Token，已计入总量"),
        );
    }
    Some(line)
}
