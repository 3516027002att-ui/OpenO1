use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use openo1_core::ApprovalBroker;
use openo1_core::ModelClient;
use openo1_core::ModelRequest;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::Event;
use openo1_protocol::EventMsg;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TokenUsage;
use openo1_tools::SessionApprovals;
use openo1_tools::WorkspaceLockManager;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::boost::engine::HeraclitusEngine;
use crate::boost::engine::HeraclitusEngineConfig;
use crate::boost::model_router::ModelRouter;
use crate::budget::EffectiveBudget;
use crate::types::now_epoch_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkMode {
    /// Single direct model call baseline (no agentic loop, no gates, no tools).
    Direct,
    /// OpenO1 Heraclitus Standard profile.
    Standard,
    /// OpenO1 Heraclitus Boost profile.
    Boost,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkCase {
    pub case_id: String,
    pub domain: String,
    pub prompt: String,
    pub workspace_root: PathBuf,
    /// Expected substring in final answer (used alongside runtime verification).
    pub expected_answer_contains: Option<String>,
    #[serde(default)]
    pub code_verification_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkRunConfig {
    pub model_name: String,
    pub modes: Vec<BenchmarkMode>,
    pub budget: EffectiveBudget,
    pub output_dir: PathBuf,
    pub use_llm_synthesizer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkCaseResult {
    pub case_id: String,
    pub domain: String,
    pub mode: BenchmarkMode,
    pub model_name: String,
    pub passed: bool,
    pub verified_by_runtime_gate: bool,
    pub usage: TokenUsage,
    pub latency_ms: u64,
    pub tool_calls_count: usize,
    pub gate_events_count: usize,
    pub trace_path: PathBuf,
    pub answer_preview: String,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkModeSummary {
    pub mode: BenchmarkMode,
    pub total_cases: usize,
    pub passed_cases: usize,
    pub pass_rate_bps: u16,
    pub total_tokens: u64,
    pub mean_latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub run_timestamp_ms: u64,
    pub model_name: String,
    pub budget: EffectiveBudget,
    pub results: Vec<BenchmarkCaseResult>,
    pub summaries: Vec<BenchmarkModeSummary>,
    /// Explicit methodological disclaimer aligned with OpenO1 `AGENTS.md`.
    pub scope_disclaimer: String,
}

/// Reproducible Direct vs Standard vs Boost benchmark harness.
/// Records model, configuration, budget, token usage, latency, pass rate, and full event traces.
pub struct BenchmarkHarness;

impl BenchmarkHarness {
    pub async fn run_suite(
        config: &BenchmarkRunConfig,
        cases: &[BenchmarkCase],
        client_factory: impl Fn(BenchmarkMode, &BenchmarkCase) -> Arc<dyn ModelClient>,
    ) -> Result<BenchmarkReport, std::io::Error> {
        fs::create_dir_all(&config.output_dir)?;
        let mut results = Vec::new();

        for &mode in &config.modes {
            for case in cases {
                let client = client_factory(mode, case);
                let res = Self::run_single(config, mode, case, client).await?;
                results.push(res);
            }
        }

        let mut summaries = Vec::new();
        for &mode in &config.modes {
            let subset: Vec<&BenchmarkCaseResult> =
                results.iter().filter(|r| r.mode == mode).collect();
            let total_cases = subset.len();
            let passed_cases = subset.iter().filter(|r| r.passed).count();
            let pass_rate_bps = passed_cases
                .saturating_mul(10_000)
                .checked_div(total_cases)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0);
            let total_tokens: u64 = subset.iter().map(|r| r.usage.total_tokens).sum();
            let mean_latency_ms = subset
                .iter()
                .map(|r| r.latency_ms)
                .sum::<u64>()
                .checked_div(total_cases as u64)
                .unwrap_or(0);
            summaries.push(BenchmarkModeSummary {
                mode,
                total_cases,
                passed_cases,
                pass_rate_bps,
                total_tokens,
                mean_latency_ms,
            });
        }

        let report = BenchmarkReport {
            run_timestamp_ms: now_epoch_ms(),
            model_name: config.model_name.clone(),
            budget: config.budget.clone(),
            results,
            summaries,
            scope_disclaimer: "Benchmark metrics apply strictly to the evaluated cases, model, configuration, and budget recorded in this report; do not extrapolate to untested domains.".to_string(),
        };

        let report_path = config.output_dir.join("benchmark_report.json");
        let json = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
        fs::write(&report_path, json)?;

        Ok(report)
    }

    async fn run_single(
        config: &BenchmarkRunConfig,
        mode: BenchmarkMode,
        case: &BenchmarkCase,
        client: Arc<dyn ModelClient>,
    ) -> Result<BenchmarkCaseResult, std::io::Error> {
        let started = Instant::now();
        let mode_label = match mode {
            BenchmarkMode::Direct => "direct",
            BenchmarkMode::Standard => "standard",
            BenchmarkMode::Boost => "boost",
        };
        let trace_dir = config
            .output_dir
            .join("traces")
            .join(format!("{}_{}", case.case_id, mode_label));
        fs::create_dir_all(&trace_dir)?;
        let trace_path = trace_dir.join("trace.json");

        match mode {
            BenchmarkMode::Direct => {
                let req = ModelRequest::new(
                    config.model_name.clone(),
                    "Answer the user request directly and concisely.",
                    vec![ResponseItem::message(Role::User, case.prompt.clone())],
                    Vec::new(),
                );
                let resp = client.generate(req, None, CancellationToken::new()).await;
                let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                match resp {
                    Ok(model_resp) => {
                        let answer = model_resp
                            .items
                            .iter()
                            .filter_map(ResponseItem::message_text)
                            .collect::<Vec<_>>()
                            .join("\n");
                        let expected_ok = case
                            .expected_answer_contains
                            .as_deref()
                            .is_none_or(|needle| answer.contains(needle));
                        let trace = serde_json::json!({
                            "mode": "direct",
                            "model": config.model_name,
                            "case_id": case.case_id,
                            "usage": model_resp.usage,
                            "answer": answer,
                        });
                        fs::write(
                            &trace_path,
                            serde_json::to_string_pretty(&trace).unwrap_or_default(),
                        )?;
                        Ok(BenchmarkCaseResult {
                            case_id: case.case_id.clone(),
                            domain: case.domain.clone(),
                            mode,
                            model_name: config.model_name.clone(),
                            passed: expected_ok,
                            verified_by_runtime_gate: false,
                            usage: model_resp.usage,
                            latency_ms,
                            tool_calls_count: 0,
                            gate_events_count: 0,
                            trace_path,
                            answer_preview: answer.chars().take(200).collect(),
                            failure_reason: if expected_ok {
                                None
                            } else {
                                Some("direct answer did not match expected criteria".to_string())
                            },
                        })
                    }
                    Err(err) => {
                        let trace = serde_json::json!({
                            "mode": "direct",
                            "error": err.to_string(),
                        });
                        fs::write(
                            &trace_path,
                            serde_json::to_string_pretty(&trace).unwrap_or_default(),
                        )?;
                        Ok(BenchmarkCaseResult {
                            case_id: case.case_id.clone(),
                            domain: case.domain.clone(),
                            mode,
                            model_name: config.model_name.clone(),
                            passed: false,
                            verified_by_runtime_gate: false,
                            usage: TokenUsage::default(),
                            latency_ms,
                            tool_calls_count: 0,
                            gate_events_count: 0,
                            trace_path,
                            answer_preview: String::new(),
                            failure_reason: Some(err.to_string()),
                        })
                    }
                }
            }
            BenchmarkMode::Standard | BenchmarkMode::Boost => {
                let profile_kind = match mode {
                    BenchmarkMode::Standard => OrchestrationProfileKind::Standard,
                    BenchmarkMode::Boost => OrchestrationProfileKind::Boost,
                    BenchmarkMode::Direct => unreachable!(),
                };
                let mut eng_cfg = HeraclitusEngineConfig::new(
                    case.workspace_root.clone(),
                    case.workspace_root.clone(),
                );
                eng_cfg.runtime_dir = Some(trace_dir.join("runtime"));
                eng_cfg.approval_policy = ApprovalPolicy::Never;
                eng_cfg.sandbox_policy = SandboxPolicy::WorkspaceWrite {
                    writable_roots: Vec::new(),
                    network_access: false,
                };
                eng_cfg.budget = config.budget.clone();
                eng_cfg.code_verification_commands = case.code_verification_commands.clone();
                eng_cfg.use_llm_synthesizer = config.use_llm_synthesizer;

                let router = Arc::new(ModelRouter::single_default(
                    client,
                    config.model_name.clone(),
                ));
                let engine = HeraclitusEngine::new(
                    eng_cfg,
                    router,
                    Arc::new(WorkspaceLockManager::new()),
                    Arc::new(SessionApprovals::new()),
                    Arc::new(ApprovalBroker::new()),
                );

                let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
                let (_ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
                let outcome = engine
                    .run(
                        format!("bench_{}_{}", case.case_id, mode_label),
                        case.prompt.clone(),
                        profile_kind,
                        event_tx,
                        ctrl_rx,
                        CancellationToken::new(),
                    )
                    .await;
                let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

                let mut events = Vec::new();
                while let Ok(evt) = event_rx.try_recv() {
                    events.push(evt);
                }
                let gate_events_count = events
                    .iter()
                    .filter(|e| matches!(e.msg, EventMsg::GateEvaluated { .. }))
                    .count();

                let answer = outcome.final_message.clone().unwrap_or_default();
                let expected_ok = case
                    .expected_answer_contains
                    .as_deref()
                    .is_none_or(|needle| answer.contains(needle));
                let passed = outcome.completed && expected_ok;
                let failure_reason = if passed {
                    None
                } else if !outcome.completed {
                    Some(format!("aborted: {:?}", outcome.abort_reason))
                } else {
                    Some("final message missing expected substring".to_string())
                };

                let trace = serde_json::json!({
                    "mode": mode_label,
                    "model": config.model_name,
                    "case_id": case.case_id,
                    "completed": outcome.completed,
                    "fast_path": outcome.fast_path,
                    "usage": outcome.usage,
                    "events": events,
                });
                fs::write(
                    &trace_path,
                    serde_json::to_string_pretty(&trace).unwrap_or_default(),
                )?;

                Ok(BenchmarkCaseResult {
                    case_id: case.case_id.clone(),
                    domain: case.domain.clone(),
                    mode,
                    model_name: config.model_name.clone(),
                    passed,
                    verified_by_runtime_gate: !outcome.fast_path && outcome.completed,
                    usage: outcome.usage,
                    latency_ms,
                    tool_calls_count: outcome.tool_calls_count,
                    gate_events_count,
                    trace_path,
                    answer_preview: answer.chars().take(200).collect(),
                    failure_reason,
                })
            }
        }
    }
}
