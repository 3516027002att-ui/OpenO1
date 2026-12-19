use openo1_protocol::OrchestrationProfileKind;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

use crate::types::CriterionOrigin;
use crate::types::GoalCriterion;
use crate::types::ImmutableGoal;
use crate::types::OrchestrationProfile;
use crate::types::TaskKind;
use crate::types::VerificationMode;
use crate::types::WorkExecutionTier;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComplexityEstimate {
    TrivialAtomic,
    StructuredSingleRoute,
    MultiBranchComplex,
}

/// CJK-aware lexical metrics computed in a single O(N) pass over prompt chars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PromptMetrics {
    pub total_chars: usize,
    pub cjk_chars: usize,
    pub latin_words: usize,
    pub clause_breaks: usize,
    /// Word-equivalent semantic units (`latin_words + ceil(cjk_chars / 2)`).
    pub estimated_units: usize,
    /// CJK-aware approximate token count.
    pub estimated_tokens: usize,
}

impl PromptMetrics {
    pub fn analyze(prompt: &str) -> Self {
        let mut total_chars = 0usize;
        let mut cjk_chars = 0usize;
        let mut latin_words = 0usize;
        let mut clause_breaks = 0usize;
        let mut in_latin_word = false;

        for ch in prompt.chars() {
            total_chars += 1;
            if is_cjk_char(ch) {
                if in_latin_word {
                    latin_words += 1;
                    in_latin_word = false;
                }
                cjk_chars += 1;
            } else if is_latin_word_char(ch) {
                in_latin_word = true;
            } else {
                if in_latin_word {
                    latin_words += 1;
                    in_latin_word = false;
                }
                if is_clause_break(ch) {
                    clause_breaks += 1;
                }
            }
        }
        if in_latin_word {
            latin_words += 1;
        }

        let estimated_units = latin_words.saturating_add(cjk_chars.div_ceil(2));
        let estimated_tokens = latin_words
            .saturating_mul(4)
            .div_ceil(3)
            .saturating_add(cjk_chars.saturating_mul(3).div_ceil(2));

        Self {
            total_chars,
            cjk_chars,
            latin_words,
            clause_breaks,
            estimated_units,
            estimated_tokens,
        }
    }
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF   // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x323AF // CJK Extensions B-G
        | 0x3040..=0x30FF // Hiragana & Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x1100..=0x11FF // Hangul Jamo
        | 0xAC00..=0xD7AF // Hangul Syllables
    )
}

#[inline]
fn is_latin_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/' | '.')
}

#[inline]
fn is_clause_break(ch: char) -> bool {
    matches!(
        ch,
        ',' | ';' | '!' | '?' | '\n' | '，' | '。' | '；' | '！' | '？' | '、' | '：'
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionRouteDecision {
    FastPathSingleAgent { reason: String },
    HeraclitusOrchestrated { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageResult {
    pub goal: ImmutableGoal,
    pub complexity: ComplexityEstimate,
    pub prompt_metrics: PromptMetrics,
    pub execution_tier: WorkExecutionTier,
    pub route_decision: ExecutionRouteDecision,
}

pub struct IntakeTriage;

impl IntakeTriage {
    /// Triage using profile heuristics (`WorkExecutionTier::Auto`).
    pub fn triage(prompt: &str, profile: &OrchestrationProfile) -> TriageResult {
        Self::triage_with_tier(prompt, profile, WorkExecutionTier::Auto)
    }

    /// Triage separating explicit `WorkExecutionTier` (`Standard` vs `Boost` vs `Auto`)
    /// from internal CJK-aware `ComplexityEstimate` scoring.
    pub fn triage_with_tier(
        prompt: &str,
        profile: &OrchestrationProfile,
        execution_tier: WorkExecutionTier,
    ) -> TriageResult {
        let lower = prompt.to_ascii_lowercase();
        let prompt_metrics = PromptMetrics::analyze(prompt);

        let is_math_proof = contains_any(
            &lower,
            &[
                "prove ",
                "proof ",
                "theorem",
                "lemma",
                "identity",
                "symbolic",
                "lean4",
                "sympy",
                "证明",
                "求证",
                "定理",
                "引理",
                "恒等式",
                "推导",
                "猜想",
                "反例",
            ],
        );
        let is_coding = contains_any(
            &lower,
            &[
                "implement",
                "refactor",
                "fix ",
                "bug",
                "patch",
                "crate",
                "cargo",
                "compile",
                "test",
                "function",
                "module",
                "rewrite",
                "实现",
                "重构",
                "修复",
                "改造",
                "编写",
                "重写",
                "代码",
                "测试",
                "编译",
                "函数",
                "模块",
                "报错",
            ],
        );
        let is_investigation = contains_any(
            &lower,
            &[
                "audit",
                "investigate",
                "analyze",
                "compare",
                "review",
                "research",
                "explain architecture",
                "find all",
                "调查",
                "调研",
                "审计",
                "分析",
                "对比",
                "研究",
                "排查",
                "梳理",
                "架构",
            ],
        );

        let task_kind = match (is_math_proof, is_coding, is_investigation) {
            (true, false, false) => TaskKind::MathProof,
            (false, true, false) => TaskKind::Coding,
            (false, false, true) => {
                if profile.kind == OrchestrationProfileKind::Pro {
                    TaskKind::DeepResearch
                } else {
                    TaskKind::Investigation
                }
            }
            (false, false, false) => TaskKind::Investigation,
            _ => TaskKind::Mixed,
        };

        let verification_mode = match task_kind {
            TaskKind::MathProof => VerificationMode::FormalOrSymbolic,
            TaskKind::Coding => VerificationMode::CodeAndTests,
            TaskKind::Investigation | TaskKind::DeepResearch => {
                VerificationMode::CitationAndEvidence
            }
            TaskKind::Mixed => {
                if is_math_proof {
                    VerificationMode::Hybrid
                } else if is_coding {
                    VerificationMode::CodeAndTests
                } else {
                    VerificationMode::CitationAndEvidence
                }
            }
        };

        let has_multi_part_markers = contains_any(
            &lower,
            &[
                " and ", "1.", "2.", "phase", "parallel", "multiple", "both ", "同时", "并且",
                "阶段", "并行", "多个", "以及", "分别", "首先", "其次", "然后", "第一", "第二",
                "、",
            ],
        );

        let has_complex_keywords = contains_any(
            &lower,
            &[
                "refactor",
                "architecture",
                "rewrite",
                "implement",
                "audit",
                "benchmark",
                "重构",
                "架构",
                "重写",
                "审计",
                "调研",
                "排查",
                "梳理",
                "方案",
            ],
        );

        let is_simple_read_or_qa = prompt_metrics.estimated_units <= 14
            && prompt_metrics.cjk_chars <= 24
            && prompt_metrics.clause_breaks <= 2
            && !is_math_proof
            && !has_multi_part_markers
            && !has_complex_keywords;

        let complexity = if is_simple_read_or_qa {
            ComplexityEstimate::TrivialAtomic
        } else if has_multi_part_markers
            || prompt_metrics.estimated_units >= 25
            || prompt_metrics.cjk_chars >= 40
            || prompt_metrics.clause_breaks >= 4
            || is_math_proof
            || task_kind == TaskKind::Mixed
        {
            ComplexityEstimate::MultiBranchComplex
        } else {
            ComplexityEstimate::StructuredSingleRoute
        };

        let criteria = build_initial_criteria(prompt, task_kind, verification_mode);
        let goal = ImmutableGoal::new(
            format!("goal_{}", Uuid::new_v4().simple()),
            prompt.trim().to_string(),
            task_kind,
            verification_mode,
            criteria,
        );

        let route_decision = match execution_tier {
            WorkExecutionTier::Standard => ExecutionRouteDecision::FastPathSingleAgent {
                reason: format!(
                    "Explicit Standard execution tier selected (internal Complexity={complexity:?}, units={})",
                    prompt_metrics.estimated_units
                ),
            },
            WorkExecutionTier::Boost => ExecutionRouteDecision::HeraclitusOrchestrated {
                reason: format!(
                    "Explicit Boost coordinator/specialist execution tier selected (Complexity={complexity:?}, TaskKind={task_kind:?}, Profile={:?})",
                    profile.kind
                ),
            },
            WorkExecutionTier::Pro => ExecutionRouteDecision::HeraclitusOrchestrated {
                reason: format!(
                    "Explicit Pro multi-agent execution tier selected (Complexity={complexity:?}, TaskKind={task_kind:?}, Profile={:?})",
                    profile.kind
                ),
            },
            WorkExecutionTier::Auto => {
                if profile.allow_fast_path_for_trivial
                    && complexity == ComplexityEstimate::TrivialAtomic
                {
                    ExecutionRouteDecision::FastPathSingleAgent {
                        reason: "Trivial atomic request eligible for single-agent fast path"
                            .to_string(),
                    }
                } else {
                    ExecutionRouteDecision::HeraclitusOrchestrated {
                        reason: format!(
                            "Complexity={complexity:?}, TaskKind={task_kind:?}, Profile={:?} requires Heraclitus Runtime Gates",
                            profile.kind
                        ),
                    }
                }
            }
        };

        TriageResult {
            goal,
            complexity,
            prompt_metrics,
            execution_tier,
            route_decision,
        }
    }
}

fn build_initial_criteria(
    prompt: &str,
    task_kind: TaskKind,
    verification_mode: VerificationMode,
) -> Vec<GoalCriterion> {
    let mut criteria = vec![GoalCriterion {
        id: "explicit_primary_goal".to_string(),
        description: format!("Satisfy user request: {}", prompt.trim()),
        origin: CriterionOrigin::UserExplicit,
        required_for_completion: true,
    }];

    match verification_mode {
        VerificationMode::CodeAndTests => criteria.push(GoalCriterion {
            id: "derived_code_verification".to_string(),
            description: "Independent verification confirms tests/checks pass with clean workspace"
                .to_string(),
            origin: CriterionOrigin::Derived,
            required_for_completion: true,
        }),
        VerificationMode::FormalOrSymbolic => criteria.push(GoalCriterion {
            id: "explicit_formal_or_symbolic_proof".to_string(),
            description: "FormalProof or SymbolicIdentity verification passes (NumericSample alone is insufficient)".to_string(),
            origin: CriterionOrigin::UserExplicit,
            required_for_completion: true,
        }),
        VerificationMode::CitationAndEvidence => criteria.push(GoalCriterion {
            id: "derived_citation_verification".to_string(),
            description: "Claims are grounded in verified file citations or runtime receipts"
                .to_string(),
            origin: CriterionOrigin::Derived,
            required_for_completion: true,
        }),
        VerificationMode::Hybrid => criteria.push(GoalCriterion {
            id: "derived_hybrid_verification".to_string(),
            description: format!("Independent verification for mixed {task_kind:?} goal"),
            origin: CriterionOrigin::Derived,
            required_for_completion: true,
        }),
        VerificationMode::NoneRequired => {}
    }

    criteria
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triage_fast_paths_trivial_tasks_and_orchestrates_complex_tasks() {
        let boost = OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost);
        let trivial = IntakeTriage::triage("read Cargo.toml", &boost);
        assert!(matches!(
            trivial.route_decision,
            ExecutionRouteDecision::FastPathSingleAgent { .. }
        ));

        let deep = OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro);
        let deep_same = IntakeTriage::triage("read Cargo.toml", &deep);
        assert!(matches!(
            deep_same.route_decision,
            ExecutionRouteDecision::HeraclitusOrchestrated { .. }
        ));

        let math =
            IntakeTriage::triage("Prove that (a+b)^2 = a^2 + 2ab + b^2 symbolically", &boost);
        assert_eq!(math.goal.task_kind, TaskKind::MathProof);
        assert_eq!(
            math.goal.verification_mode,
            VerificationMode::FormalOrSymbolic
        );
        assert!(matches!(
            math.route_decision,
            ExecutionRouteDecision::HeraclitusOrchestrated { .. }
        ));

        let code = IntakeTriage::triage(
            "Refactor lock manager across crates/tools and crates/core and add parallel tests",
            &boost,
        );
        assert_eq!(code.goal.task_kind, TaskKind::Coding);
        assert_eq!(code.goal.verification_mode, VerificationMode::CodeAndTests);
        assert!(matches!(
            code.route_decision,
            ExecutionRouteDecision::HeraclitusOrchestrated { .. }
        ));
    }
}
