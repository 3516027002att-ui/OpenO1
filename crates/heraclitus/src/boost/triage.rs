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
use crate::types::WorkerArchetype;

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

/// Only these routes may be requested. A role name supplied by a model can
/// never grant itself verifier, planner or synthesizer privileges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostRoute {
    Solo,
    Implementer,
    Investigator,
    MathProver,
}

impl BoostRoute {
    pub fn specialist(self) -> Option<WorkerArchetype> {
        match self {
            Self::Solo => None,
            Self::Implementer => Some(WorkerArchetype::Implementer),
            Self::Investigator => Some(WorkerArchetype::Investigator),
            Self::MathProver => Some(WorkerArchetype::MathProver),
        }
    }

    pub fn from_goal(goal: &ImmutableGoal) -> Self {
        match goal.verification_mode {
            VerificationMode::CodeAndTests => Self::Implementer,
            VerificationMode::FormalOrSymbolic => Self::MathProver,
            VerificationMode::Hybrid if goal.task_kind == TaskKind::MathProof => Self::MathProver,
            VerificationMode::Hybrid => Self::Implementer,
            VerificationMode::CitationAndEvidence => Self::Investigator,
            VerificationMode::NoneRequired => Self::Solo,
        }
    }
}

/// Separate trusted routing inputs from the additional material that must
/// travel to the worker without changing the meaning of the original task.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoostInput {
    pub route: Option<BoostRoute>,
    pub dispatch: String,
    pub project_memory: String,
    pub acceptance_criteria: Vec<String>,
}

impl BoostInput {
    pub(crate) fn background(&self) -> String {
        [self.dispatch.as_str(), self.project_memory.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub(crate) fn solo_prompt(&self, prompt: &str) -> String {
        let mut body = prompt.to_owned();
        let background = self.background();
        if !background.is_empty() {
            body.push_str("\n\n");
            body.push_str(&background);
        }
        for (i, item) in self.acceptance_criteria.iter().enumerate() {
            body.push_str(&format!("\n[acceptance_{}] {item}", i + 1));
        }
        body
    }
}

/// Boost preflight and dispatch use the same static patterns. Match
/// directives rather than arbitrary mentions of code, research or a proof.
/// Separate clauses allow an actual request to follow a question.
fn boost_route(
    prompt: &str,
    metrics: PromptMetrics,
    criteria: usize,
) -> (BoostRoute, &'static str, bool, bool) {
    use BoostRoute::*;
    use regex::{Regex, RegexSet};
    use std::sync::LazyLock;

    // Prompts can include long pasted documents. Compile once, scan in linear
    // time and use ASCII word boundaries even for English next to CJK text.
    static SIGNALS: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
            // Global prohibitions. "Don't change the API" constrains scope,
            // whereas "don't change any files" prohibits implementation.
            concat!(
                r"(?:^|请|保持|使用)只读模式|只读(?:审|检|分|调|排|查|看|操作|[，、。,\s]|$)|(?:仅|只)(?:做|需要|需)?(?:审查|审阅|分析|调查|排查|检查|查看|评估|给建议|给出建议|给方案|给出方案)|",
                r"(?:不允许|禁止|别|不要|暂不|请勿|无需|不需|不)(?:做任何|进行|直接)?(?:修改|改动|改|编辑|写入|写|动|修复)(?:任何|源码|源代码|代码|文件|仓库|项目|工作区|磁盘|[，。；,;]|$)|",
                r"(?i-u:\b(?:read[ -]only(?: (?:review|audit|analysis|inspection)|[,.;]|$)|no (?:code |file )?(?:changes|edits|writes)|",
                r"(?:do not|don't|without|never) (?:edit|change|modify|write|fix|touch|editing|modifying|changing|writing|make changes)(?: (?:the )?(?:any|code|files?|anything|source|repo|workspace)\b|[,.;]|$)))",
            ),
            concat!(
                r"代码|源码|函数|模块|编译|构建|测试|程序|脚本|崩溃|报错|依赖|接口|组件|配置|路由|插件|仓库|前端|后端|缓存|性能|并发|导出|登录|按钮|页面|功能|补丁|服务|布局|模型|配置文件|设置|导航|侧栏|窗口|菜单|界面|样式|右栏|左栏|逻辑|异常|内存|算法|应用|数据库|",
                r"(?i-u:\b(?:cargo|crates?|source|code|functions?|modules?|bugs?|crash|compile|build|tests?|npm|api|ui|cli|rust|python|javascript|typescript|golang|cache|endpoints?|features?|scripts?|parser|components?|button|layout|settings|model|process|package|swift|backend|frontend|login|export|regression|dependencies|performance|repo|repository|database|files?|config)\b|\.(?:rs|py|tsx?|jsx?|go|java|cpp|css|html|toml|json|yaml)\b)",
            ),
            r"引用来源|附(?:上)?(?:来源|证据|引用|出处)|列出(?:来源|证据|出处)|查阅|检索|查找所有|跨文件|多方取证|给出(?:来源|证据|出处)|(?i-u:\b(?:cite|citations?|with (?:sources|evidence)|find all|across (?:files|modules)|look up|cross-check)\b)",
            r"然后|并且|同时|以及|多个|分别|首先|其次|、|并验证|并修|再验证|(?i-u:\b(?:and|then|both|multiple|across)\b|^[0-9]+\. )",
            r"定理|引理|命题|恒等式|反例|猜想|不等式|公式|等式|数学|素数|质数|无理数|归纳法|收敛|[=≠≥≤∑∀∃]|(?i-u:\b(?:theorem|lemma|identity|symbolic|lean4|sympy|conjecture|counterexample|inequality|prime|irrational|induction)\b)",
        ]).expect("valid Boost routing signals")
    });
    let signals = SIGNALS.matches(prompt);
    let read_only = signals.matched(0);
    let code = signals.matched(1);
    let evidence = signals.matched(2);
    let multipart = signals.matched(3) || criteria > 1 || metrics.clause_breaks >= 3;
    let math = signals.matched(4);
    let substantial =
        multipart || evidence || metrics.estimated_units > 14 || metrics.cjk_chars > 24;

    // Questions and writing tasks describe their subject. They should not
    // trigger a build or a proof merely because they mention one.
    static ACTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:[-*#\s0-9.]+)?(?:请你?|帮我|麻烦你?|能否|可以|能不能|帮忙|先|直接|再|并且?|然后|顺便|只读|仅需|只需|仅|只|全面|详细|深入|认真|严格|严谨|给我|去|想让你|我希望你|我需要你|需要你|我想让你|我想请你|我想|你来|你能|我需要|现在|(?:please|can you|could you|would you|then|and|also|just|only|read[ -]only)\s+)*\s*",
            r"(?:(?<ask>简单解释|请问|我想知道|什么|为什么|怎么|如何|解释|说说|介绍|告诉我|说明|讲讲|讲解|简述|翻译|润色|总结|改写|(?:what|why|how|when|where|which|explain|describe|tell me|show me how|translate|summarize|proofread)(?-u:\b))",
            r"|(?<audit>查资料|头脑风暴|核实|核对|核查|查证|审计|排查|调研|审查|审阅|调查|探索|复现|取证|研究|(?:audit|review|investigate|research|explore|diagnose|inspect|verify|fact[ -]?check|reproduce|brainstorm)(?-u:\b))",
            r"|(?<proof>证明|求证|推导|(?:用|使用|通过|基于|利用).{1,25}(?:证明|推导|求证)|(?:给出|提供|写出|构造|寻找|找出).{0,10}(?:证明|反例)|(?:prove|disprove|derive|(?:give|provide|write|construct|find) (?:a |the )?(?:formal |symbolic |rigorous )?(?:proof|counterexample))(?-u:\b))",
            r"|(?<implement>修复|修好|修正|修补|修\s*(?:bug|一下|掉)|改造|重构|接入|实现|新增功能|添加功能|写(?:一个|个)?(?:脚本|代码|程序|函数|插件|组件)|(?:fix|refactor|implement|patch|add support)(?-u:\b))",
            r"|(?<change>写一个|写个|改一下|修改|更改|改动|更新|完善|调整|加一个|添加|新增|增加|开发|编写|优化|补上|补充|重写|运行|执行|改为|改成|解决|删除|移除|替换|构建|编译|(?:update|change|modify|edit|create|write|add|run|rewrite|remove|replace|build|compile|optimize)(?-u:\b))",
            r"|(?<inspect>分析|对比|比较|梳理|定位|验证|检查|评估|搜集|收集|寻找|查找|查清|查明|查出|找出|(?:analy[sz]e|compare|evaluate|assess|locate|check|trace|find)(?-u:\b)))"
        )).expect("valid Boost request verbs")
    });
    static FOLLOW_UP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:并且?|随后|然后|再|直接|帮我|顺便)(?:修复|修好|修正|修补|修改|改成|实现|重构|更新|接入|补上|运行测试|解决|修一下)|",
            r"(?i-u:\b(?:and|then|also) (?:fix|patch|refactor|implement|update|modify|run tests)\b)"
        )).expect("valid Boost compound requests")
    });
    static OBJECT_FIRST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:请(?:你)?|帮我|先|麻烦|然后|再|直接|顺便|我希望你|我需要你|能不能|能否)*(?<modify>(?:把|将|为|给|在|使用|用).{1,48}(?:改成|改为|换成|替换为|修好|添加|增加|新增|加上|实现|修复|补上|接入|优化|重构|移除|加一个))|",
            r"(?:做|进行|详细|综合|比较|深入)(?:对比|调查|调研|评估|审计|分析|研究)|给出(?:多种|多个|备选)方案"
        )).expect("valid Boost object-first requests")
    });

    // Keep a single capture buffer across clauses, including long bullet lists.
    let mut captures = ACTION.capture_locations();
    let group = |name| {
        ACTION
            .capture_names()
            .position(|n| n == Some(name))
            .unwrap()
    };
    let [ask, audit, prove, implement, change, inspect] =
        ["ask", "audit", "proof", "implement", "change", "inspect"].map(group);
    let mut changes = false;
    let mut proof = false;
    let mut investigation = false;
    let mut question = false;
    for clause in prompt.split(['，', ',', '。', '；', ';', '\n', '!', '！', '?', '？', '、'])
    {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let action = ACTION.captures_read(&mut captures, clause);
        let has = |index| action.is_some() && captures.get(index).is_some();
        let target = action.map_or(clause, |m| clause[m.end()..].trim());
        // "Explain how to fix" asks for information. "Explain why it
        // broke and fix it" also includes a separate implementation.
        if has(ask)
            || [
                "是什么",
                "是什么意思",
                "什么意思",
                "的意思",
                "的含义",
                "有什么用",
                "是啥",
            ]
            .iter()
            .any(|s| target.starts_with(s))
            || (!has(audit)
                && !has(inspect)
                && contains_any(
                    clause,
                    &[
                        "是什么",
                        "是啥",
                        "有什么用",
                        "的含义",
                        "什么意思",
                        "有什么区别",
                        "应该怎么",
                        "该如何",
                    ],
                ))
        {
            changes |= FOLLOW_UP.is_match(clause)
                && contains_any(
                    clause,
                    &[
                        "原因",
                        "为什么",
                        "为何",
                        "why ",
                        "Why ",
                        "并且",
                        "然后",
                        "then ",
                    ],
                );
            question = true;
            continue;
        }
        if has(prove) {
            proof |= math
                || (!target.is_empty()
                    && !target.starts_with(['书', '信', '人', '材', '文'])
                    && !contains_any(
                        target,
                        &["完成了", "修复了", "你已经", "身份", "居住", "在职"],
                    ));
        } else if has(implement) {
            if target.starts_with("方案")
                || target.starts_with("建议")
                || contains_any(
                    target,
                    &[
                        "可行吗",
                        "该怎么",
                        "怎么办",
                        "如何",
                        "怎么做",
                        "是否",
                        "有用吗",
                        "了吗",
                    ],
                )
            {
                investigation |= code || substantial;
            } else {
                changes |= !target.is_empty() || code || multipart;
            }
        } else if has(change) {
            let prose = contains_any(
                &clause[..clause.len() - target.len()],
                &["写", "write", "Write"],
            ) && contains_any(
                target,
                &[
                    "小说",
                    "文案",
                    "邮件",
                    "歌词",
                    "诗歌",
                    "故事",
                    "文章",
                    "段话",
                    "段介绍",
                    "介绍文字",
                    "作文",
                    "诗",
                    "教程",
                    "说明文",
                    "篇报告",
                    "poem",
                    "essay",
                    "email",
                    "story",
                    "lyrics",
                    "article",
                    "introduction",
                ],
            );
            changes |= code && !prose;
        } else if has(audit) {
            let noun = contains_any(
                clause,
                &[
                    "研究生",
                    "研究所",
                    "研究院",
                    "研究员",
                    "研究室",
                    "调查问卷",
                    "调查表",
                ],
            );
            investigation |= !noun && (!target.is_empty() || code || read_only || multipart);
        } else if has(inspect) {
            investigation |= code
                || substantial
                || read_only
                || math
                || contains_any(
                    target,
                    &[
                        "和",
                        "与",
                        "区别",
                        "差异",
                        "原因",
                        "根因",
                        "失败",
                        "问题",
                        "报告",
                        "方案",
                        "架构",
                        "数据",
                        "性能",
                        "风险",
                        "工具",
                        "来源",
                        "价格",
                        "文献",
                        "论文",
                        "多种",
                        "可行性",
                        " vs ",
                        " versus ",
                        " with ",
                    ],
                );
        } else if let Some(intent) = OBJECT_FIRST.captures(clause) {
            if intent.name("modify").is_some() {
                changes |= code;
            } else {
                investigation = true;
            }
        }
        if !contains_any(clause, &["如何", "怎么", "方案", "建议", "how to "]) {
            changes |= FOLLOW_UP.is_match(clause);
        }
    }

    let (route, reason) = if changes && !read_only {
        (
            Implementer,
            "任务要求实际修改、构建或执行测试，由同一专员负责实施与检查",
        )
    } else if proof {
        (MathProver, "任务要求给出证明、反例或符号推导")
    } else if read_only && (investigation || changes || (code && substantial && !question)) {
        (Investigator, "任务限定只读审查，保留证据并禁止写入")
    } else if evidence || investigation {
        (Investigator, "任务要求调查、比对或提供可复核的来源")
    } else if question {
        (Solo, "请求解释或回答问题，无需实施或独立取证")
    } else if !substantial {
        (Solo, "请求简短且无需独立取证，直接处理")
    } else {
        (Solo, "请求不涉及实施、调查或数学证明，直接处理")
    };
    (route, reason, multipart, substantial)
}

pub struct IntakeTriage;

impl IntakeTriage {
    /// Preflight and dispatch share this decision. Only user text and the
    /// number of explicit acceptance items contribute to the heuristic.
    pub fn boost(prompt: &str, input: &BoostInput) -> TriageResult {
        let metrics = PromptMetrics::analyze(prompt);
        let criteria = input
            .acceptance_criteria
            .iter()
            .filter(|s| !s.trim().is_empty())
            .count();
        let (inferred, why, multipart, substantial) = boost_route(prompt, metrics, criteria);
        let route = input.route.unwrap_or(inferred);
        let reason = if input.route.is_some() {
            format!(
                "按指定路线执行。自动判断为 {}，依据是{why}",
                inferred
                    .specialist()
                    .map_or("solo", WorkerArchetype::as_str)
            )
        } else {
            why.to_owned()
        };
        let (task_kind, mode) = match route {
            BoostRoute::Implementer => (TaskKind::Coding, VerificationMode::CodeAndTests),
            BoostRoute::Investigator => (
                TaskKind::Investigation,
                VerificationMode::CitationAndEvidence,
            ),
            BoostRoute::MathProver => (TaskKind::MathProof, VerificationMode::FormalOrSymbolic),
            BoostRoute::Solo => (TaskKind::Mixed, VerificationMode::NoneRequired),
        };
        // The immutable goal already carries the original task. Criteria are
        // also shown in user-visible gaps and must not echo the full prompt.
        let mut criteria =
            build_initial_criteria("完整满足用户原始请求中的各项要求。".into(), task_kind, mode);
        for (idx, item) in input.acceptance_criteria.iter().enumerate() {
            if !item.trim().is_empty() {
                criteria.push(GoalCriterion {
                    id: format!("acceptance_{}", idx + 1),
                    description: item.clone(),
                    origin: CriterionOrigin::UserExplicit,
                    required_for_completion: true,
                });
            }
        }
        TriageResult {
            goal: ImmutableGoal::new(
                format!("goal_{}", Uuid::new_v4().simple()),
                prompt,
                task_kind,
                mode,
                criteria,
            ),
            complexity: if multipart {
                ComplexityEstimate::MultiBranchComplex
            } else if route == BoostRoute::Solo && !substantial {
                ComplexityEstimate::TrivialAtomic
            } else {
                ComplexityEstimate::StructuredSingleRoute
            },
            prompt_metrics: metrics,
            execution_tier: WorkExecutionTier::Boost,
            route_decision: if route == BoostRoute::Solo {
                ExecutionRouteDecision::FastPathSingleAgent { reason }
            } else {
                ExecutionRouteDecision::HeraclitusOrchestrated { reason }
            },
        }
    }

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
        if execution_tier == WorkExecutionTier::Boost
            || (execution_tier == WorkExecutionTier::Auto
                && profile.kind == OrchestrationProfileKind::Boost)
        {
            return Self::boost(prompt, &BoostInput::default());
        }
        Self::triage_profile(prompt, profile, execution_tier)
    }

    pub(crate) fn triage_profile(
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

        let criteria = build_initial_criteria(
            format!("Satisfy user request: {}", prompt.trim()),
            task_kind,
            verification_mode,
        );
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
            WorkExecutionTier::Swarm => ExecutionRouteDecision::HeraclitusOrchestrated {
                reason: "Named team with a shared board and independent verification".into(),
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
    primary_goal: String,
    task_kind: TaskKind,
    verification_mode: VerificationMode,
) -> Vec<GoalCriterion> {
    let mut criteria = vec![GoalCriterion {
        id: "explicit_primary_goal".to_string(),
        description: primary_goal,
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
