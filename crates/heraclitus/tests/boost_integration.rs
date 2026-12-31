use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use openo1_core::ModelClient;
use openo1_core::ModelResponse;
use openo1_core::ScriptedMockModelClient;
use openo1_core::SessionConfig;
use openo1_heraclitus::BenchmarkCase;
use openo1_heraclitus::BenchmarkHarness;
use openo1_heraclitus::BenchmarkMode;
use openo1_heraclitus::BenchmarkRunConfig;
use openo1_heraclitus::CheckpointStore;
use openo1_heraclitus::EffectiveBudget;
use openo1_heraclitus::HeraclitusEngineConfig;
use openo1_heraclitus::HeraclitusSession;
use openo1_heraclitus::ModelRouter;
use openo1_heraclitus::OrchestrationPhase;
use openo1_heraclitus::SharedState;
use openo1_heraclitus::WorkerArchetype;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::EventMsg;
use openo1_protocol::Op;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TokenUsage;
use openo1_protocol::TurnAbortReason;
use openo1_protocol::UserInputItem;
use serde_json::json;
use tempfile::tempdir;

#[tokio::test]
async fn boost_orchestration_end_to_end_fanout_verify_synthesize_and_checkpoint() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("app.txt"), "status = broken\n").unwrap();
    fs::write(root.join("notes.txt"), "context info\n").unwrap();

    // Dedicated mock clients per archetype via ModelRouter
    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "plan_1".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Audit notes.txt", "Fix app.txt status"],
                    "unknowns": ["Exact broken value"],
                    "hypotheses": ["Update status=broken to status=ok", "Alternative config rewrite"],
                    "evidence_needs": ["Read notes.txt", "Patch app.txt", "Run echo verification"],
                    "dependencies": [],
                    "independent_branches": [
                        {
                            "branch_id": "b_audit",
                            "title": "Audit notes",
                            "objective": "Read notes.txt and report findings",
                            "archetype": "investigator",
                            "target_paths": [],
                            "depends_on": []
                        },
                        {
                            "branch_id": "b_fix",
                            "title": "Patch app.txt",
                            "objective": "Patch app.txt status to ok",
                            "archetype": "implementer",
                            "target_paths": ["app.txt"],
                            "depends_on": []
                        }
                    ],
                    "verification_needs": ["Verify workspace test command passes cleanly"],
                    "risks": ["Regression in app.txt"]
                })
                .to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 50,
                output_tokens: 40,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 90,
            },
        })
        .await;

    let inv_mock = Arc::new(ScriptedMockModelClient::new());
    inv_mock
        .push_response(ModelResponse {
            items: vec![
                ResponseItem::reasoning("worker-only marker"),
                ResponseItem::FunctionCall {
                    call_id: "inv_read".into(),
                    name: "read_file".into(),
                    arguments: json!({"file_path": "notes.txt"}).to_string(),
                },
            ],
            usage: TokenUsage {
                input_tokens: 30,
                output_tokens: 15,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 45,
            },
        })
        .await;
    inv_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "inv_rpt".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Audited notes.txt successfully",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 35,
                output_tokens: 20,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 55,
            },
        })
        .await;

    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::CustomToolCall {
                call_id: "impl_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: app.txt\n@@\n-status = broken\n+status = ok\n*** End Patch".into(),
            }],
            usage: TokenUsage {
                input_tokens: 40,
                output_tokens: 25,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 65,
            },
        })
        .await;
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "impl_rpt".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Patched app.txt status to ok",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 45,
                output_tokens: 20,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 65,
            },
        })
        .await;

    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![
                ResponseItem::reasoning("final display marker"),
                ResponseItem::message(
                    Role::Assistant,
                    "Refactored app.txt to status = ok after parallel audit and independent clean verification.",
                ),
            ],
            usage: TokenUsage {
                input_tokens: 60,
                output_tokens: 25,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 85,
            },
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock.clone(), "mock-default")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                Some("mock-planner".into()),
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Investigator,
                None,
                inv_mock,
                Some("mock-investigator".into()),
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                Some("mock-synth".into()),
                None,
                None,
            ),
    );

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec!["echo verification_pass".to_string()];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock-default");
    sess_cfg.approval_policy = ApprovalPolicy::Never;

    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));
    let run_id = handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor app.txt and audit notes.txt in parallel and verify",
            )],
            cwd: root.clone(),
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut saw_phases = Vec::new();
    let mut saw_gates = Vec::new();
    let mut saw_verification = false;
    let mut disclosures = Vec::new();
    let mut final_msg = None;

    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::AgentReasoningDelta { delta } => {
                assert_eq!(evt.id, run_id);
                assert!(saw_gates.contains(&("termination_gate".to_string(), true)));
                disclosures.push(delta);
            }
            EventMsg::OrchestrationPhaseChanged { to_phase, .. } => saw_phases.push(to_phase),
            EventMsg::GateEvaluated {
                gate_name, passed, ..
            } => saw_gates.push((gate_name, passed)),
            EventMsg::VerificationRecorded {
                passed,
                workspace_remained_clean,
                ..
            } => {
                assert!(passed);
                assert!(workspace_remained_clean);
                saw_verification = true;
            }
            EventMsg::TurnComplete {
                last_agent_message, ..
            } => {
                final_msg = last_agent_message;
                break;
            }
            EventMsg::TurnAborted { reason, .. } => {
                panic!("unexpected TurnAborted: {reason:?}");
            }
            _ => {}
        }
    }

    assert!(saw_phases.contains(&"decomposition".to_string()));
    assert!(saw_phases.contains(&"delegation".to_string()));
    assert!(saw_phases.contains(&"execution".to_string()));
    assert!(saw_phases.contains(&"verification".to_string()));
    assert!(saw_phases.contains(&"completed".to_string()));
    assert!(saw_gates.contains(&("decomposition_gate".to_string(), true)));
    assert!(saw_gates.contains(&("delegation_gate".to_string(), true)));
    assert!(saw_gates.contains(&("post_synthesis_verifier_gate".to_string(), true)));
    assert!(saw_gates.contains(&("termination_gate".to_string(), true)));
    assert!(saw_verification);
    assert_eq!(disclosures, ["final display marker"]);
    assert!(final_msg.unwrap().contains("status = ok"));
    assert_eq!(
        fs::read_to_string(root.join("app.txt")).unwrap(),
        "status = ok\n"
    );

    // Verify atomic checkpoint persisted and passes SHA-256 integrity verification!
    let ckpts = CheckpointStore::new(runtime_dir.path().join("checkpoints")).unwrap();
    let (_seq, persisted): (u64, SharedState) = ckpts.load_latest(&run_id).unwrap();
    let saved = serde_json::to_string(&persisted).unwrap();
    assert!(!saved.contains("final display marker") && !saved.contains("worker-only marker"));
    assert_eq!(persisted.phase, OrchestrationPhase::Completed);
    assert!(!persisted.runtime_receipts.is_empty());

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn trivial_atomic_task_takes_fast_path_without_multi_agent_overhead() {
    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let mock = Arc::new(ScriptedMockModelClient::new());
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "2 + 2 = 4")],
        usage: TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cached_input_tokens: None,
            cache_reported_input_tokens: 0,
            total_tokens: 15,
        },
    })
    .await;

    let mut cfg = SessionConfig::new(root.clone(), "mock");
    cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn(cfg, mock, None);

    handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text("what is 2 + 2")],
            cwd: root,
            profile: OrchestrationProfileKind::Standard,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut saw_fast_path = false;
    let mut final_msg = None;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::OrchestrationPhaseChanged { to_phase, .. } if to_phase == "fast_path" => {
                saw_fast_path = true;
            }
            EventMsg::TurnComplete {
                last_agent_message, ..
            } => {
                final_msg = last_agent_message;
                break;
            }
            _ => {}
        }
    }

    assert!(saw_fast_path);
    assert_eq!(final_msg.as_deref(), Some("2 + 2 = 4"));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn post_synthesis_gate_aborts_when_synthesizer_fabricates_receipt_id() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("x.txt"), "hello\n").unwrap();

    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p1".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Verify echo"],
                    "unknowns": [],
                    "hypotheses": ["Single hypothesis"],
                    "evidence_needs": ["Command verification"],
                    "dependencies": [],
                    "independent_branches": [],
                    "verification_needs": ["Run verification command"],
                    "risks": [],
                    "single_branch_justification": "Single cohesive check"
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r1".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Checked x.txt",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    // Synthesizer fabricates a non-existent receipt ID rcpt_hallucinated_999!
    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![
                ResponseItem::reasoning("rejected display marker"),
                ResponseItem::message(
                    Role::Assistant,
                    "Verified everything via rcpt_hallucinated_999!",
                ),
            ],
            usage: TokenUsage::default(),
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock, "mock")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                None,
                None,
                None,
            ),
    );

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec!["echo ok".to_string()];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text("Refactor and verify x.txt carefully")],
            cwd: root,
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut aborted_reason = None;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::TurnAborted { reason, .. } => {
                aborted_reason = Some(reason);
                break;
            }
            EventMsg::TurnComplete { .. } => {
                panic!("must NOT emit TurnComplete when Synthesizer fabricates receipt!");
            }
            EventMsg::AgentReasoningDelta { .. } => {
                panic!("a rejected synthesis must not emit a disclosure");
            }
            _ => {}
        }
    }

    assert_eq!(aborted_reason, Some(TurnAbortReason::VerificationFailed));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn reproducible_benchmark_harness_runs_direct_standard_and_boost_and_writes_report() {
    let ws = tempdir().unwrap();
    let out = tempdir().unwrap();
    // Verification must run a real check without writing a lockfile to the workspace.
    fs::write(
        ws.path().join("Cargo.toml"),
        r#"[package]
name = "bench_case"
version = "0.1.0"
edition = "2021"

[lib]
path = "code.rs"
"#,
    )
    .unwrap();
    fs::write(
        ws.path().join("Cargo.lock"),
        r#"version = 3

[[package]]
name = "bench_case"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        ws.path().join("code.rs"),
        "pub fn val() -> i32 { 42 }\n#[test]\nfn exported_value() { assert_eq!(val(), 42); }\n",
    )
    .unwrap();
    let verification = "cargo test --offline --locked --lib";

    let case = BenchmarkCase {
        case_id: "case_01".to_string(),
        domain: "coding_smoke".to_string(),
        prompt: "Refactor and verify code.rs exports val() = 42".to_string(),
        workspace_root: PathBuf::from(ws.path()),
        expected_answer_contains: Some("42".to_string()),
        code_verification_commands: vec![verification.to_string()],
    };

    let cfg = BenchmarkRunConfig {
        model_name: "mock-bench-model".to_string(),
        modes: vec![
            BenchmarkMode::Direct,
            BenchmarkMode::Standard,
            BenchmarkMode::Boost,
        ],
        budget: EffectiveBudget::default(),
        output_dir: out.path().to_path_buf(),
        use_llm_synthesizer: true,
    };

    let report =
        BenchmarkHarness::run_suite(&cfg, &[case], |mode, _case| -> Arc<dyn ModelClient> {
            let mock = Arc::new(ScriptedMockModelClient::new());
            let mock_clone = Arc::clone(&mock);
            match mode {
                BenchmarkMode::Direct => {
                    futures::executor::block_on(mock_clone.push_response(ModelResponse {
                        items: vec![ResponseItem::message(Role::Assistant, "Direct guess: 41")],
                        usage: TokenUsage {
                            input_tokens: 20,
                            output_tokens: 10,
                            cached_input_tokens: None,
                            cache_reported_input_tokens: 0,
                            total_tokens: 30,
                        },
                    }));
                }
                BenchmarkMode::Standard | BenchmarkMode::Boost => {
                    futures::executor::block_on(async {
                        if mode == BenchmarkMode::Standard {
                            mock_clone
                                .push_response(ModelResponse {
                                    items: vec![ResponseItem::FunctionCall {
                                        call_id: "bp1".into(),
                                        name: "submit_problem_map".into(),
                                        arguments: json!({
                                            "objectives": ["Verify val() == 42"],
                                            "unknowns": ["current value"],
                                            "hypotheses": ["code.rs returns 42"],
                                            "evidence_needs": ["read code.rs"],
                                            "dependencies": [],
                                            "independent_branches": [],
                                            "verification_needs": [verification],
                                            "risks": [],
                                            "single_branch_justification": "single file check"
                                        })
                                        .to_string(),
                                    }],
                                    usage: TokenUsage {
                                        input_tokens: 30,
                                        output_tokens: 20,
                                        cached_input_tokens: None,
                                        cache_reported_input_tokens: 0,
                                        total_tokens: 50,
                                    },
                                })
                                .await;
                        }
                        mock_clone
                            .push_response(ModelResponse {
                                items: vec![ResponseItem::FunctionCall {
                                    call_id: "bw_read".into(),
                                    name: "read_file".into(),
                                    arguments: json!({"file_path": "code.rs"}).to_string(),
                                }],
                                usage: TokenUsage::with_cache_metrics(30, 10, None, 40),
                            })
                            .await;
                        mock_clone
                            .push_response(ModelResponse {
                                items: vec![ResponseItem::FunctionCall {
                                    call_id: "bw1".into(),
                                    name: "submit_worker_report".into(),
                                    arguments: json!({
                                        "summary": "Verified code.rs returns 42",
                                        "remaining_gaps": []
                                    })
                                    .to_string(),
                                }],
                                usage: TokenUsage {
                                    input_tokens: 40,
                                    output_tokens: 20,
                                    cached_input_tokens: None,
                                    cache_reported_input_tokens: 0,
                                    total_tokens: 60,
                                },
                            })
                            .await;
                        mock_clone
                            .push_response(ModelResponse {
                                items: vec![ResponseItem::message(
                                    Role::Assistant,
                                    "Verified: code.rs exports val() = 42.",
                                )],
                                usage: TokenUsage {
                                    input_tokens: 50,
                                    output_tokens: 15,
                                    cached_input_tokens: None,
                                    cache_reported_input_tokens: 0,
                                    total_tokens: 65,
                                },
                            })
                            .await;
                    });
                }
            }
            mock
        })
        .await
        .unwrap();

    assert_eq!(report.results.len(), 3);
    assert_eq!(report.summaries.len(), 3);
    // Direct guessed wrong (0 bps), Standard & Boost passed via runtime gate (10000 bps)
    assert_eq!(report.summaries[0].mode, BenchmarkMode::Direct);
    assert_eq!(report.summaries[0].pass_rate_bps, 0);
    assert_eq!(report.summaries[1].mode, BenchmarkMode::Standard);
    assert_eq!(report.summaries[1].pass_rate_bps, 10_000);
    assert_eq!(report.summaries[2].mode, BenchmarkMode::Boost);
    assert_eq!(report.summaries[2].pass_rate_bps, 10_000);
    assert!(out.path().join("benchmark_report.json").is_file());
    for r in &report.results {
        assert!(r.trace_path.is_file());
    }
}

#[test]
fn tool_access_scope_resolves_relative_leased_paths_and_blocks_sibling_writes() {
    use openo1_heraclitus::ToolAccessScope;
    use openo1_tools::MutationDomain;
    use openo1_tools::ToolAccessPolicy;

    let dir = tempdir().unwrap();
    let workdir = dir.path();
    fs::write(workdir.join("allowed.rs"), "fn a() {}\n").unwrap();
    fs::write(workdir.join("forbidden.rs"), "fn b() {}\n").unwrap();

    let scope = ToolAccessScope::for_implementer(vec![PathBuf::from("allowed.rs")]);
    let allowed_abs = fs::canonicalize(workdir.join("allowed.rs")).unwrap();
    let forbidden_abs = fs::canonicalize(workdir.join("forbidden.rs")).unwrap();

    assert!(
        scope
            .check_access(
                "apply_patch",
                &MutationDomain::WorkspacePaths(vec![allowed_abs]),
                workdir,
            )
            .is_ok()
    );
    assert!(
        scope
            .check_access(
                "apply_patch",
                &MutationDomain::WorkspacePaths(vec![forbidden_abs]),
                workdir,
            )
            .is_err()
    );
}

#[tokio::test]
async fn boost_session_interrupt_aborts_cleanly_and_preserves_checkpoint() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();

    let slow_mock =
        Arc::new(ScriptedMockModelClient::new().with_delay(std::time::Duration::from_secs(5)));
    slow_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "too late")],
            usage: TokenUsage::default(),
        })
        .await;

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn(sess_cfg, slow_mock, Some(eng_cfg));

    let run_id = handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor multiple modules and verify everything",
            )],
            cwd: root,
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut interrupted = false;
    let mut aborted_reason = None;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::WorkerLifecycle { .. } if !interrupted => {
                interrupted = true;
                handle.submit(Op::Interrupt).unwrap();
            }
            EventMsg::TurnAborted { reason, .. } => {
                aborted_reason = Some(reason);
                break;
            }
            _ => {}
        }
    }

    assert!(interrupted);
    assert_eq!(aborted_reason, Some(TurnAbortReason::Interrupted));

    // Interrupted state is atomically persisted as Aborted
    let ckpts = CheckpointStore::new(runtime_dir.path().join("checkpoints")).unwrap();
    let (_seq, persisted): (u64, SharedState) = ckpts.load_latest(&run_id).unwrap();
    assert_eq!(persisted.phase, OrchestrationPhase::Aborted);

    handle.shutdown().await.unwrap();
}

#[test]
fn worker_report_deserialization_rejects_missing_remaining_gaps() {
    use openo1_heraclitus::WorkerReport;

    let missing_gaps = json!({
        "report_id": "rpt_1",
        "worker_id": "w_1",
        "route_id": "route_main",
        "node_id": "n_1",
        "archetype": "implementer",
        "summary": "claimed done without remaining_gaps"
    });
    assert!(serde_json::from_value::<WorkerReport>(missing_gaps).is_err());

    let with_gaps = json!({
        "report_id": "rpt_1",
        "worker_id": "w_1",
        "route_id": "route_main",
        "node_id": "n_1",
        "archetype": "implementer",
        "summary": "claimed done with explicit remaining_gaps",
        "remaining_gaps": []
    });
    assert!(serde_json::from_value::<WorkerReport>(with_gaps).is_ok());
}

#[tokio::test]
async fn boost_reorganization_repairs_after_failed_round_and_succeeds_on_round_2() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("flag.txt"), "bad\n").unwrap();

    // Planner emits single-branch ProblemMap
    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p1".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Fix flag.txt to contain good"],
                    "unknowns": ["current content"],
                    "hypotheses": ["patch flag.txt"],
                    "evidence_needs": ["patch and verify"],
                    "dependencies": [],
                    "independent_branches": [{
                        "branch_id": "b1",
                        "title": "Fix flag",
                        "objective": "Update flag.txt to good",
                        "archetype": "implementer",
                        "target_paths": ["flag.txt"],
                        "depends_on": []
                    }],
                    "verification_needs": ["verify flag.txt == good"],
                    "risks": [],
                    "single_branch_justification": "single file edit"
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    // Implementer round 1: forgets to patch (verification fails!)
    // Implementer round 2: patches flag.txt -> "good\n" (verification passes!)
    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r1_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Round 1 incomplete attempt",
                    "remaining_gaps": ["flag.txt still needs update"]
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::CustomToolCall {
                call_id: "r2_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: flag.txt\n@@\n-bad\n+good\n*** End Patch"
                    .into(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r2_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Round 2 patched flag.txt to good",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(
                Role::Assistant,
                "Repaired flag.txt to good on round 2 after ReorganizationGate retry.",
            )],
            usage: TokenUsage::default(),
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock, "mock")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                None,
                None,
                None,
            ),
    );

    // Verification command checks that flag.txt contains "good" (read-only select-string/grep!)
    let verify_cmd = if cfg!(windows) {
        "findstr good flag.txt".to_string()
    } else {
        "grep good flag.txt".to_string()
    };

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec![verify_cmd];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    let run_id = handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor flag.txt so it passes verification cleanly",
            )],
            cwd: root.clone(),
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut verifications = Vec::new();
    let mut completed = false;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::VerificationRecorded { passed, .. } => verifications.push(passed),
            EventMsg::TurnComplete { .. } => {
                completed = true;
                break;
            }
            EventMsg::TurnAborted { reason, .. } => panic!("unexpected abort: {reason:?}"),
            _ => {}
        }
    }

    assert!(completed);
    // Round 1 failed verification, Round 2 passed after ReorganizationGate repair!
    assert_eq!(verifications, vec![false, true]);
    assert_eq!(fs::read_to_string(root.join("flag.txt")).unwrap(), "good\n");

    // Failed round 1 verdict and negative memory MUST still be preserved in persisted SharedState!
    let ckpts = CheckpointStore::new(runtime_dir.path().join("checkpoints")).unwrap();
    let (_seq, persisted): (u64, SharedState) = ckpts.load_latest(&run_id).unwrap();
    assert_eq!(persisted.verdicts.len(), 2);
    assert!(!persisted.verdicts[0].passed);
    assert!(persisted.verdicts[0].stale); // invalidated when round 2 mutated flag.txt!
    assert!(persisted.verdicts[1].passed);
    assert!(!persisted.negative_memory.is_empty());

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_control_pause_steer_and_resume_end_to_end_via_heraclitus_session() {
    use openo1_protocol::WorkerControlAction;

    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("target.txt"), "hello\n").unwrap();

    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p_ctrl".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Inspect target.txt"],
                    "unknowns": ["contents"],
                    "hypotheses": ["read and report"],
                    "evidence_needs": ["read target.txt"],
                    "dependencies": [],
                    "independent_branches": [{
                        "branch_id": "b_ctrl",
                        "title": "Inspect target",
                        "objective": "Read target.txt then submit report",
                        "archetype": "implementer",
                        "target_paths": ["target.txt"],
                        "depends_on": []
                    }],
                    "verification_needs": ["echo ok"],
                    "risks": [],
                    "single_branch_justification": "single worker pause/resume test"
                })
                .to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 20,
                output_tokens: 15,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 35,
            },
        })
        .await;

    // Implementer step 0 reads file (slow enough to let Pause arrive before step 1);
    // step 1 submits report after Resume + Steer.
    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "impl_read".into(),
                name: "read_file".into(),
                arguments: json!({"file_path": "target.txt"}).to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 25,
                output_tokens: 10,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 35,
            },
        })
        .await;
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "impl_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({
                    "summary": "Read target.txt and honored steering",
                    "remaining_gaps": []
                })
                .to_string(),
            }],
            usage: TokenUsage {
                input_tokens: 30,
                output_tokens: 15,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 45,
            },
        })
        .await;

    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(
                Role::Assistant,
                "Completed after pause, steer, and resume.",
            )],
            usage: TokenUsage {
                input_tokens: 20,
                output_tokens: 10,
                cached_input_tokens: None,
            cache_reported_input_tokens: 0,
                total_tokens: 30,
            },
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock.clone(), "mock-default")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                None,
                None,
                None,
            ),
    );

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec!["echo ctrl_ok".to_string()];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock-default");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    let run_id = handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor and inspect target.txt carefully with verification",
            )],
            cwd: root,
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut sent_pause = false;
    let mut saw_paused = false;
    let mut saw_resumed = false;
    let mut completed = false;
    let mut impl_worker_id = String::new();

    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::WorkerLifecycle {
                worker_id,
                archetype,
                status,
                ..
            } if archetype == "implementer" => {
                if status == "running" && !sent_pause {
                    sent_pause = true;
                    impl_worker_id = worker_id.clone();
                    handle
                        .submit(Op::WorkerControl {
                            worker_id,
                            action: WorkerControlAction::Pause,
                        })
                        .unwrap();
                } else if status == "paused" {
                    saw_paused = true;
                    // While paused, confirm worker does NOT advance to its second model call!
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    assert!(
                        impl_mock.recorded_requests().await.len() <= 1,
                        "paused worker must NOT issue new model requests while paused"
                    );
                    handle
                        .submit(Op::WorkerControl {
                            worker_id: impl_worker_id.clone(),
                            action: WorkerControlAction::Steer {
                                guidance: "verify edge case alpha".to_string(),
                            },
                        })
                        .unwrap();
                    handle
                        .submit(Op::WorkerControl {
                            worker_id: impl_worker_id.clone(),
                            action: WorkerControlAction::Resume,
                        })
                        .unwrap();
                } else if status == "running" && saw_paused {
                    saw_resumed = true;
                }
            }
            EventMsg::Warning { message } if message.contains("watchdog") => {
                panic!("unexpected false watchdog timeout after pause/resume: {message}");
            }
            EventMsg::TurnComplete { .. } => {
                completed = true;
                break;
            }
            EventMsg::TurnAborted { reason, .. } => panic!("unexpected abort: {reason:?}"),
            _ => {}
        }
    }

    assert!(saw_paused, "expected worker to enter paused state");
    assert!(saw_resumed, "expected worker to emit resumed running state");
    assert!(completed);

    // Verify steering guidance actually reached the model on its resumed request!
    let reqs = impl_mock.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    let saw_steering = reqs.iter().any(|r| {
        r.input.iter().any(|item| {
            item.message_text().is_some_and(|t| {
                t.contains("[Supervisor Steering]") && t.contains("verify edge case alpha")
            })
        })
    });
    assert!(
        saw_steering,
        "steering guidance must appear in resumed model request"
    );

    // Verify two-phase budget accounted Planner + Implementer + Verifier + Synthesizer!
    let ckpts = CheckpointStore::new(runtime_dir.path().join("checkpoints")).unwrap();
    let (_seq, persisted): (u64, SharedState) = ckpts.load_latest(&run_id).unwrap();
    assert_eq!(persisted.budget.spent_tokens, 35 + 35 + 45 + 30);
    assert!(persisted.budget.verifier_spent_tool_calls >= 1);
    assert!(persisted.budget.active_reservations.is_empty());

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_workers_same_call_id_approval_disambiguation_and_cancel_isolation() {
    use openo1_protocol::ReviewDecision;
    use openo1_protocol::WorkerControlAction;

    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("a.txt"), "old_a\n").unwrap();
    fs::write(root.join("b.txt"), "old_b\n").unwrap();

    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p_appr".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Patch a.txt and b.txt in parallel"],
                    "unknowns": ["file contents"],
                    "hypotheses": ["disjoint parallel edits", "single pass"],
                    "evidence_needs": ["patches"],
                    "dependencies": [],
                    "independent_branches": [
                        {
                            "branch_id": "b_a",
                            "title": "Patch a.txt",
                            "objective": "Patch a.txt",
                            "archetype": "implementer",
                            "target_paths": ["a.txt"],
                            "depends_on": []
                        },
                        {
                            "branch_id": "b_b",
                            "title": "Patch b.txt",
                            "objective": "Patch b.txt",
                            "archetype": "implementer",
                            "target_paths": ["b.txt"],
                            "depends_on": []
                        }
                    ],
                    "verification_needs": ["echo ok"],
                    "risks": ["concurrent approval collision"]
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    // A custom router client that inspects the objective to know whether it's branch a or b,
    // and emits the EXACT SAME call_id ("dup_call") for both parallel workers!
    struct DualBranchClient;
    #[async_trait::async_trait]
    impl ModelClient for DualBranchClient {
        async fn generate(
            &self,
            req: openo1_core::ModelRequest,
            _on_delta: Option<openo1_core::DeltaCallback>,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> Result<ModelResponse, openo1_core::ModelError> {
            let has_tool_out = req.input.iter().any(|i| {
                matches!(
                    i,
                    ResponseItem::CustomToolCallOutput { .. }
                        | ResponseItem::FunctionCallOutput { .. }
                )
            });
            let is_a = req.instructions.contains("Patch a.txt");
            if !has_tool_out {
                let patch = if is_a {
                    "*** Begin Patch\n*** Update File: a.txt\n@@\n-old_a\n+new_a\n*** End Patch"
                } else {
                    "*** Begin Patch\n*** Update File: b.txt\n@@\n-old_b\n+new_b\n*** End Patch"
                };
                Ok(ModelResponse {
                    items: vec![ResponseItem::CustomToolCall {
                        call_id: "dup_call".to_string(),
                        name: "apply_patch".to_string(),
                        input: patch.to_string(),
                    }],
                    usage: TokenUsage::default(),
                })
            } else {
                Ok(ModelResponse {
                    items: vec![ResponseItem::FunctionCall {
                        call_id: "rpt_done".to_string(),
                        name: "submit_worker_report".to_string(),
                        arguments: json!({
                            "summary": if is_a { "Patched a" } else { "Patched b" },
                            "remaining_gaps": []
                        })
                        .to_string(),
                    }],
                    usage: TokenUsage::default(),
                })
            }
        }
    }

    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(
                Role::Assistant,
                "Approved worker finished cleanly.",
            )],
            usage: TokenUsage::default(),
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(Arc::new(DualBranchClient), "mock")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                None,
                None,
                None,
            ),
    );

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::UnlessTrusted;
    eng_cfg.code_verification_commands = vec!["echo ok".to_string()];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::UnlessTrusted;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor a.txt and b.txt in parallel and verify",
            )],
            cwd: root.clone(),
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    // Wait for BOTH concurrent ApprovalRequested events with identical call_id = "dup_call"!
    let mut pending_approvals: Vec<(String, String, String, String)> = Vec::new();
    let mut resolved_pair = false;
    let mut completed = false;

    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::ApprovalRequested {
                approval_id,
                scope_id,
                call_id,
                summary,
                ..
            } => {
                assert_eq!(call_id, "dup_call");
                pending_approvals.push((approval_id, scope_id, call_id, summary));
                if pending_approvals.len() == 2 && !resolved_pair {
                    resolved_pair = true;
                    assert_ne!(pending_approvals[0].0, pending_approvals[1].0);
                    assert_ne!(pending_approvals[0].1, pending_approvals[1].1);

                    // Cancel the `a.txt` worker while waiting for approval, and approve the `b.txt` worker by approval_id!
                    let (a_entry, b_entry) = if pending_approvals[0].3.contains("a.txt") {
                        (&pending_approvals[0], &pending_approvals[1])
                    } else {
                        (&pending_approvals[1], &pending_approvals[0])
                    };
                    handle
                        .submit(Op::WorkerControl {
                            worker_id: a_entry.1.clone(),
                            action: WorkerControlAction::Cancel,
                        })
                        .unwrap();
                    handle
                        .submit(Op::ExecApproval {
                            approval_id: b_entry.0.clone(),
                            call_id: b_entry.2.clone(),
                            decision: ReviewDecision::Approved,
                        })
                        .unwrap();
                }
            }
            EventMsg::TurnComplete { .. } => {
                completed = true;
                break;
            }
            EventMsg::TurnAborted { reason, .. } => panic!("unexpected abort: {reason:?}"),
            _ => {}
        }
    }

    assert!(
        resolved_pair,
        "expected both parallel workers to request approval concurrently"
    );
    assert!(completed);
    // Worker A was cancelled before applying patch; Worker B succeeded cleanly!
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "old_a\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "new_b\n");

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn llm_verifier_cannot_bypass_runtime_fingerprint_or_cleanliness_check() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("app.txt"), "v1\n").unwrap();

    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p1".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Check app.txt"],
                    "unknowns": [],
                    "hypotheses": ["check"],
                    "evidence_needs": ["verify"],
                    "dependencies": [],
                    "independent_branches": [],
                    "verification_needs": ["independent check"],
                    "risks": [],
                    "single_branch_justification": "single check"
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    for i in 0..6 {
        impl_mock
            .push_response(ModelResponse {
                items: vec![ResponseItem::FunctionCall {
                    call_id: format!("r_{i}"),
                    name: "submit_worker_report".into(),
                    arguments: json!({
                        "summary": "Done",
                        "remaining_gaps": []
                    })
                    .to_string(),
                }],
                usage: TokenUsage::default(),
            })
            .await;
    }

    // LLM Verifier lies and submits a stale/wrong verified_workspace_fingerprint with passed=true!
    let verifier_mock = Arc::new(ScriptedMockModelClient::new());
    for i in 0..6 {
        verifier_mock
            .push_response(ModelResponse {
                items: vec![ResponseItem::FunctionCall {
                    call_id: format!("v_{i}"),
                    name: "submit_verification_verdict".into(),
                    arguments: json!({
                        "passed": true,
                        "score_bps": 10000,
                        "verified_workspace_fingerprint": "forged_wrong_fingerprint",
                        "workspace_remained_clean": true,
                        "checked_criteria": ["explicit_primary_goal"],
                        "summary": "Rubber-stamped without checking real disk fingerprint"
                    })
                    .to_string(),
                }],
                usage: TokenUsage::default(),
            })
            .await;
    }

    let router = Arc::new(
        ModelRouter::single_default(impl_mock, "mock")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Verifier,
                None,
                verifier_mock,
                None,
                None,
                None,
            ),
    );

    // Note: code_verification_commands is EMPTY -> exercises the LLM Verifier path!
    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text(
                "Refactor and implement check on app.txt",
            )],
            cwd: root,
            profile: OrchestrationProfileKind::Standard,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut aborted = None;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::TurnAborted { reason, .. } => {
                aborted = Some(reason);
                break;
            }
            EventMsg::TurnComplete { .. } => {
                panic!("must NOT pass when LLM Verifier submitted mismatched fingerprint!");
            }
            _ => {}
        }
    }
    assert_eq!(aborted, Some(TurnAbortReason::VerificationFailed));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_during_synthesis_emits_turn_aborted_interrupted() {
    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("f.txt"), "ok\n").unwrap();

    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p1".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Verify f.txt"],
                    "unknowns": [],
                    "hypotheses": ["ok"],
                    "evidence_needs": ["check"],
                    "dependencies": [],
                    "independent_branches": [],
                    "verification_needs": ["echo ok"],
                    "risks": [],
                    "single_branch_justification": "single check"
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "w1".into(),
                name: "submit_worker_report".into(),
                arguments: json!({ "summary": "done", "remaining_gaps": [] }).to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let slow_synth =
        Arc::new(ScriptedMockModelClient::new().with_delay(std::time::Duration::from_secs(5)));
    slow_synth
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "too late")],
            usage: TokenUsage::default(),
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock, "mock")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                slow_synth,
                None,
                None,
                None,
            ),
    );

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec!["echo ok".to_string()];

    let mut sess_cfg = SessionConfig::new(root.clone(), "mock");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text("Refactor and verify f.txt")],
            cwd: root,
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut interrupted = false;
    let mut abort_reason = None;
    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::OrchestrationPhaseChanged { to_phase, .. }
                if to_phase == "synthesis" && !interrupted =>
            {
                interrupted = true;
                handle.submit(Op::Interrupt).unwrap();
            }
            EventMsg::TurnAborted { reason, .. } => {
                abort_reason = Some(reason);
                break;
            }
            EventMsg::TurnComplete { .. } => {
                panic!("must NOT emit TurnComplete when interrupted during synthesis!");
            }
            _ => {}
        }
    }

    assert!(interrupted);
    assert_eq!(abort_reason, Some(TurnAbortReason::Interrupted));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn boost_route_fork_preserves_failed_edits_for_review() {
    run_route_fork(true).await;
}

#[tokio::test]
async fn boost_route_fork_continues_only_on_unchanged_workspace() {
    run_route_fork(false).await;
}

async fn run_route_fork(edit_before_fork: bool) {
    use openo1_heraclitus::ArtifactStore;
    use openo1_heraclitus::RouteStatus;

    let dir = tempdir().unwrap();
    let runtime_dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("config.txt"), "baseline\n").unwrap();

    // Planner emits single branch
    let planner_mock = Arc::new(ScriptedMockModelClient::new());
    planner_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "p_fork".into(),
                name: "submit_problem_map".into(),
                arguments: json!({
                    "objectives": ["Fix config.txt cleanly"],
                    "unknowns": ["right setting"],
                    "hypotheses": ["route A"],
                    "evidence_needs": ["patch and verify"],
                    "dependencies": [],
                    "independent_branches": [{
                        "branch_id": "b_cfg",
                        "title": "Edit config",
                        "objective": "Update config.txt",
                        "archetype": "implementer",
                        "target_paths": ["config.txt"],
                        "depends_on": []
                    }],
                    "verification_needs": ["verify config.txt contains GOOD"],
                    "risks": [],
                    "single_branch_justification": "single config edit"
                })
                .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let impl_mock = Arc::new(ScriptedMockModelClient::new());
    if edit_before_fork {
        impl_mock
            .push_response(ModelResponse {
                items: vec![ResponseItem::CustomToolCall {
                    call_id: "r1_bad_patch".into(),
                    name: "apply_patch".into(),
                    input: "*** Begin Patch\n*** Update File: config.txt\n@@\n-baseline\n+wrong_attempt\n*** End Patch".into(),
                }],
                usage: TokenUsage::default(),
            })
            .await;
    }
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r1_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({ "summary": "First attempt", "remaining_gaps": ["unverified"] })
                    .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    // The repeated signature and the first failed verification force a fork.
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r2_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({ "summary": "Stuck", "remaining_gaps": ["still failing"] })
                    .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    // This response must remain unused if any changes require review.
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::CustomToolCall {
                call_id: "r3_good_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: config.txt\n@@\n-baseline\n+GOOD\n*** End Patch".into(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    impl_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::FunctionCall {
                call_id: "r3_rep".into(),
                name: "submit_worker_report".into(),
                arguments: json!({ "summary": "Applied GOOD on new route", "remaining_gaps": [] })
                    .to_string(),
            }],
            usage: TokenUsage::default(),
        })
        .await;

    let synth_mock = Arc::new(ScriptedMockModelClient::new());
    synth_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(
                Role::Assistant,
                "Forked route verified GOOD.",
            )],
            usage: TokenUsage::default(),
        })
        .await;

    let router = Arc::new(
        ModelRouter::single_default(impl_mock.clone(), "base-default-model")
            .with_client_override(
                WorkerArchetype::Planner,
                None,
                planner_mock,
                None,
                None,
                None,
            )
            .with_client_override(
                WorkerArchetype::Synthesizer,
                Some(OrchestrationPhase::Synthesis),
                synth_mock,
                None,
                None,
                None,
            ),
    );

    let verify_cmd = if cfg!(windows) {
        "findstr GOOD config.txt".to_string()
    } else {
        "grep GOOD config.txt".to_string()
    };

    let mut eng_cfg = HeraclitusEngineConfig::new(root.clone(), root.clone());
    eng_cfg.runtime_dir = Some(runtime_dir.path().to_path_buf());
    eng_cfg.approval_policy = ApprovalPolicy::Never;
    eng_cfg.code_verification_commands = vec![verify_cmd];

    let mut sess_cfg = SessionConfig::new(root.clone(), "base-default-model");
    sess_cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = HeraclitusSession::spawn_with_router(sess_cfg, router, Some(eng_cfg));

    let run_id = handle
        .submit(Op::BoostTurn {
            items: vec![UserInputItem::text("Refactor and verify config.txt")],
            cwd: root.clone(),
            profile: OrchestrationProfileKind::Pro,
            approval_policy: None,
            sandbox_policy: None,
            model: Some("turn-override-model".to_string()),
            max_turns: Some(6),
        })
        .unwrap();

    let mut review_warning = false;
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(evt) = handle.next_event().await {
            match evt.msg {
                EventMsg::Warning { message } => {
                    review_warning |= message.contains("人工审阅");
                }
                EventMsg::TurnComplete { .. } => return None,
                EventMsg::TurnAborted { reason, .. } => return Some(reason),
                _ => {}
            }
        }
        panic!("missing terminal event");
    })
    .await
    .expect("route fork timed out");
    assert_eq!(
        terminal,
        edit_before_fork.then_some(TurnAbortReason::VerificationFailed)
    );
    assert_eq!(review_warning, edit_before_fork);
    assert_eq!(
        fs::read_to_string(root.join("config.txt")).unwrap(),
        if edit_before_fork {
            "wrong_attempt\n"
        } else {
            "GOOD\n"
        }
    );

    // 1. Verify Op::BoostTurn `model` override was actually honored!
    let impl_reqs = impl_mock.recorded_requests().await;
    assert!(!impl_reqs.is_empty());
    assert!(
        impl_reqs.iter().all(|r| r.model == "turn-override-model"),
        "Op::BoostTurn model override must propagate to worker ModelRequests"
    );

    let ckpts = CheckpointStore::new(runtime_dir.path().join("checkpoints")).unwrap();
    let (_seq, persisted): (u64, SharedState) = ckpts.load_latest(&run_id).unwrap();
    let main_route = &persisted.routes["route_main"];
    let review = persisted
        .negative_memory
        .iter()
        .find(|entry| entry.failure_kind == "workspace_review_required");
    if edit_before_fork {
        assert_eq!(
            impl_reqs.len(),
            3,
            "a new worker ran after review was required"
        );
        assert_eq!(persisted.phase, OrchestrationPhase::Aborted);
        assert_eq!(persisted.routes.len(), 1);
        assert_eq!(persisted.active_route_id, "route_main");
        assert_eq!(main_route.status, RouteStatus::Active);
        assert_ne!(
            main_route.base_snapshot_id,
            main_route.latest_workspace_fingerprint
        );
        assert!(persisted.file_change_ledger.entries["config.txt"].rollback_eligible);
        let id = review.unwrap().artifact_id.as_ref().unwrap();
        assert!(main_route.diff_artifact_ids.contains(id));
        let artifacts = ArtifactStore::new(runtime_dir.path().join("artifacts")).unwrap();
        assert!(artifacts.read_text(id).unwrap().contains("wrong_attempt"));
    } else {
        assert!(review.is_none());
        assert_eq!(persisted.phase, OrchestrationPhase::Completed);
        assert_eq!(persisted.routes.len(), 2);
        assert_eq!(main_route.status, RouteStatus::Rejected);
        let current = persisted.active_route().unwrap();
        assert_eq!(current.parent_route_id.as_deref(), Some("route_main"));
        assert_eq!(current.base_snapshot_id, main_route.base_snapshot_id);
        assert_eq!(
            persisted.reasoning_tree().active_branch_id(),
            "branch_fork_2"
        );
    }

    handle.shutdown().await.unwrap();
}
