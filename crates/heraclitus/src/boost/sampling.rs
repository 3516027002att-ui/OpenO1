use std::sync::LazyLock;

use openo1_protocol::reasoning::SamplingDefaults;
use regex::RegexSet;

use crate::types::WorkerArchetype;

/// Classify the user's original request once per dispatch. Keep project
/// memory, prior reports and tool output out of the sampling decision.
pub(super) fn specialist_defaults(
    round: Option<usize>,
    role: WorkerArchetype,
    raw_prompt: &str,
    explicit_temperature: Option<f32>,
) -> Option<SamplingDefaults> {
    use WorkerArchetype::{Implementer, Investigator, MathProver};

    if explicit_temperature.is_some() {
        return None;
    }
    let (temperature, top_k, top_p) = match (role, round?) {
        (Implementer | Investigator | MathProver, 2..) => (0.10, 10, 0.95),
        (Implementer, 1) => (0.20, 20, 0.97),
        (MathProver, 1) => (0.15, 16, 0.96),
        (Investigator, 1) if open_inquiry(raw_prompt) => (0.60, 40, 1.00),
        (Investigator, 1) => (0.10, 12, 0.95),
        _ => return None,
    };
    Some(SamplingDefaults {
        temperature,
        top_k,
        top_p,
    })
}

fn open_inquiry(prompt: &str) -> bool {
    // Explicit requests to audit or reproduce take priority over broad
    // research language. Unknown intents stay on the factual setting.
    static INTENT: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
            r"核实|核对|核查|查证|验证|审计|审查|审阅|复现|排查|证伪|根因|取证|事实检查|(?i-u:\b(?:audit|review|verify|validate|fact[ -]?check|reproduce|debug|diagnose|root cause)\b)",
            r"探索|调研|研究(?:[^生所院员室]|$)|发散|头脑风暴|备选|可行方案|替代方案|多(?:个|种|套)方案|改进方案|(?i-u:\b(?:explore|research|brainstorm|alternatives?|options|approaches|ideas)\b)",
        ])
        .expect("valid sampling intent patterns")
    });
    let signals = INTENT.matches(prompt);
    signals.matched(1) && !signals.matched(0)
}
