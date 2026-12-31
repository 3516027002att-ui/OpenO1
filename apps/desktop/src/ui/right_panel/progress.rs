//! The inspector shows the last independent check alongside the current
//! specialist round. An earlier verdict never becomes the next round's verdict.
use crate::api::dto::{OrchestrationProfileKind, WorkRecord, WorkStatus};
use crate::app::work::progress::{Boost, Steering, Verification};
use crate::ui::{Root, kit, motion, tokens, widgets};
use openo1_protocol::reasoning::SamplingSnapshot;
use rune::{Color, El, col, row, text};

pub(super) fn append(mut pane: El, root: &Root, work: &WorkRecord) -> El {
    let Some(progress) = root.app.works.progress.get(work) else {
        return pane;
    };
    if work.execution_tier == OrchestrationProfileKind::Boost
        && let Some(boost) = &progress.boost
    {
        pane = pane.child(boost_detail(
            root,
            work,
            boost,
            progress.verification.as_ref(),
        ));
    }
    if let Some(delivery) = steering(work, progress.steering) {
        pane = pane.child(delivery);
    }
    pane
}

pub(in crate::ui) fn role_label(route: &str) -> &str {
    match route {
        "solo" => "直接处理 · Solo",
        "investigator" => "调查专员",
        "implementer" => "实施专员",
        "math_prover" => "数学证明专员",
        "planner" => "规划者",
        "verifier" => "核验者",
        "synthesizer" => "综合者",
        "adversarial_critic" => "对抗评审",
        "coordinator" => "协调者",
        other if other.is_ascii() => "执行者",
        other => other,
    }
}

// Keep controls within reach when a diagnostic contains a long path or log.
// Truncate only the collapsed preview, at a character boundary.
fn detail(label: &str, value: &str, open: bool, clipped: &mut bool) -> El {
    let t = tokens::tokens();
    let value = value.trim();
    let mut lines = 1;
    let cut = (!open)
        .then(|| {
            value
                .char_indices()
                .enumerate()
                .find_map(|(n, (offset, c))| {
                    lines += usize::from(c == '\n');
                    (n == 84 || lines > 3).then_some(offset)
                })
        })
        .flatten();
    *clipped |= cut.is_some();
    let copy = match cut {
        Some(end) => format!("{label}　{}…", &value[..end]),
        None => format!("{label}　{value}"),
    };
    text(copy)
        .font(tokens::caption())
        .color(t.text_secondary)
        .w_full()
        .wrap_anywhere()
}

fn sampling_summary(sampling: SamplingSnapshot) -> String {
    let decimal = |bps: u16| f64::from(bps) / 10_000.0;
    match sampling {
        SamplingSnapshot::Automatic {
            temperature_bps,
            top_k,
        } => {
            let temp = decimal(temperature_bps);
            match top_k {
                Some(k) => format!("自动 · 温度 {temp} · Top-K {k}"),
                None => format!("自动 · 温度 {temp}"),
            }
        }
        SamplingSnapshot::TopP { top_p_bps } => format!("自动 · Top-P {}", decimal(top_p_bps)),
        SamplingSnapshot::Manual { temperature_bps } => {
            format!("手动 · 温度 {}", decimal(temperature_bps))
        }
        SamplingSnapshot::ManualUnsupported => "当前配置不支持手动温度，沿用模型默认值".into(),
        SamplingSnapshot::ProviderDefault => "沿用模型默认值".into(),
    }
}

/// Filter legacy Boost stop reasons duplicated into `gaps` (including records
/// where `repair_reason` was clipped at 1200 B while `gap` was clipped at 800 B).
pub(super) fn is_duplicate_stop_gap(repair_reason: Option<&str>, gap: &str) -> bool {
    let Some(reason) = repair_reason else {
        return false;
    };
    reason == gap
        || (reason.len() > gap.len() && gap.len() >= 796 && reason.starts_with(gap))
}

fn boost_detail(root: &Root, work: &WorkRecord, boost: &Boost, check: Option<&Verification>) -> El {
    let selection = root.app.works.selection_generation();
    let open = root.ui.workspace.progress_for == Some(selection);
    let t = tokens::tokens();
    let mut header = row().w_full().flex_wrap().gap(8.0).items_center().child(
        text(role_label(&boost.route))
            .font(tokens::section())
            .color(t.text)
            .wrap_anywhere(),
    );
    if boost.round > 0 {
        header = header.child(
            row()
                .gap(3.0)
                .items_center()
                .child(widgets::caption("第"))
                .child(kit::rolling_number(
                    kit::neutral_kit(),
                    &format!("boost-round-{}", work.id),
                    boost.round as f64,
                    tokens::tabular(tokens::caption()),
                    t.text_secondary,
                ))
                .child(widgets::caption("轮")),
        );
    }
    if boost.stagnant_rounds > 0 {
        header = header.child(
            text(format!("连续 {} 轮无进展", boost.stagnant_rounds))
                .font(tokens::tabular(tokens::caption()))
                .color(t.warn)
                .wrap_anywhere(),
        );
    }
    let mut pane = col()
        .key("work-boost-progress")
        .w_full()
        .min_w(0.0)
        .gap(7.0)
        .child(widgets::divider())
        .child(header);
    let mut clipped = false;
    if !boost.reason.trim().is_empty() {
        pane = pane.child(detail("分流依据", &boost.reason, open, &mut clipped));
    }
    if let Some(settings) = boost.sampling {
        pane = pane.child(detail(
            "专员采样",
            &sampling_summary(settings),
            open,
            &mut clipped,
        ));
    }
    if let Some(reason) = boost
        .repair_reason
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let label = match work.status {
            WorkStatus::Failed | WorkStatus::Cancelled | WorkStatus::InterruptedResumable => {
                "停止原因"
            }
            _ => "返修原因",
        };
        pane = pane.child(detail(label, reason, open, &mut clipped));
    }
    if let Some(check) = check {
        let passed = check.passed && check.workspace_remained_clean;
        let previous = check.round.is_some_and(|r| r < boost.round);
        let result = if !check.workspace_remained_clean {
            "核验时工作区有改动"
        } else if passed {
            "核验通过"
        } else {
            "核验未通过"
        };
        let label = match check.round.filter(|r| *r > 0) {
            Some(round) if previous => format!("上次记录 · 第 {round} 轮{result}"),
            Some(round) => format!("第 {round} 轮{result}"),
            None => format!("最近一次{result}"),
        };
        pane = pane.child(motion::status_text(
            text(&label)
                .key(format!("boost-verdict-{label}"))
                .role("status")
                .font(tokens::tabular(tokens::caption()))
                .color(if previous {
                    t.text_secondary
                } else if passed {
                    t.success
                } else {
                    t.warn
                })
                .wrap_anywhere(),
        ));
        if !check.summary.trim().is_empty()
            && boost.repair_reason.as_deref() != Some(&check.summary)
        {
            pane = pane.child(detail("核验说明", &check.summary, open, &mut clipped));
        }
    }
    let gaps: Vec<&String> = boost
        .gaps
        .iter()
        .filter(|gap| !is_duplicate_stop_gap(boost.repair_reason.as_deref(), gap))
        .collect();
    if !gaps.is_empty() {
        let count = gaps.len();
        pane = pane.child(
            text(format!("待解决 · {count} 项"))
                .font(tokens::tabular(tokens::caption()))
                .color(t.warn),
        );
        let visible = if open { count } else { count.min(2) };
        clipped |= visible < count;
        for (i, gap) in gaps.iter().take(visible).enumerate() {
            pane = pane.child(detail(&format!("{}.", i + 1), gap, open, &mut clipped));
        }
    }
    if clipped || open {
        pane = pane.child(
            widgets::button(
                if open {
                    "收起说明"
                } else {
                    "展开完整说明"
                },
                widgets::Tone::Ghost,
                move |root| {
                    if root.app.works.selection_generation() == selection {
                        root.ui.workspace.progress_for = (!open).then_some(selection);
                    }
                },
            )
            .key("work-boost-expand")
            .expanded(open),
        );
    }
    pane
}

fn steering(work: &WorkRecord, s: Steering) -> Option<El> {
    if s.pending == 0 && s.delivered == 0 && s.undelivered == 0 {
        return None;
    }
    let t = tokens::tokens();
    let mut pane = col()
        .key("work-steering")
        .w_full()
        .gap(4.0)
        .role("status")
        .child(widgets::divider())
        .child(text("补充指令").font(tokens::section()).color(t.text));
    let line = |count: u64, label: &str, color: Color| {
        text(format!("{count} 条{label}"))
            .font(tokens::tabular(tokens::caption()))
            .color(color)
            .wrap_anywhere()
    };
    if s.pending > 0 {
        let label = match work.status {
            WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval => {
                "已入队，等待送达"
            }
            _ => "送达情况尚未确认",
        };
        pane = pane.child(line(s.pending, label, t.text_secondary));
    }
    if s.delivered > 0 {
        pane = pane.child(line(s.delivered, "已送达模型", t.text_secondary));
    }
    if s.undelivered > 0 {
        pane = pane.child(line(s.undelivered, "在任务结束前未送达", t.warn));
    }
    Some(pane)
}
