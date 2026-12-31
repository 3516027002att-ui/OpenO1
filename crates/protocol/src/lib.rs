mod annotation;
pub mod event;
pub mod items;
pub mod op;
pub mod plan;
pub mod policy;
pub mod prompts;
pub mod reasoning;
pub mod swarm;
pub mod timeline;
pub mod truncation;
mod work_intent;

/// Per-request Dream output. The remaining daily budget and input may reduce it.
pub const DREAM_DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8_192;
pub const DREAM_OUTPUT_CAPACITY: u32 = 16_384;

pub use annotation::{InlineAnnotation, annotated_text, work_quotes};
pub use prompts::CHAT_DIALOGUE_ADDENDUM;
pub use prompts::CHAT_MEMORY_ATTRIBUTION_ADDENDUM;
pub use prompts::CHAT_MEMORY_GUARDRAIL_SHORT;
pub use prompts::CHAT_TOOLS_CORE_PROMPT;
pub use prompts::CHAT_TOOLS_MEMORY_RECALL_LINE;
pub use prompts::CHAT_TOOLS_REACT_LINE;
pub use prompts::CHAT_TOOLS_SAVE_MEMORY_LINE;
pub use prompts::CHAT_TOOLS_TIER1_PROMPT;
pub use prompts::CHAT_TOOLS_WORK_PROMPT;
pub use prompts::CHAT_TOOLS_WRITE_ATTACHMENT_LINE;
pub use prompts::DYNAMIC_WORKFLOW_UPGRADE_PROMPT;
pub use prompts::LOOP_TOOL_PROMPT;
pub use prompts::MILESTONE_AND_BLOCKER_PROMPT;
pub use prompts::OPENO1_AGENT_CORE_PROMPT;
pub use prompts::SKILLS_PROTOCOL_PROMPT;
pub use prompts::SPECIALIST_DISCIPLINE_ADDENDUM;
pub use swarm::*;
pub use timeline::MAX_INTERIM_NOTE_CHARS;
pub use timeline::TimelineTextRole;
pub use timeline::has_non_note_content;
pub use timeline::is_interim_note_text;
pub use timeline::strip_byte_ranges;
pub use timeline::strip_timeline_notes;
pub use timeline::strip_timeline_notes_json;
pub use timeline::timeline_note_ranges;
pub use timeline::timeline_note_ranges_from_json;
pub use event::DaemonEventEnvelope;
pub use event::Event;
pub use event::EventMsg;
pub use event::EventScope;
pub use event::PanelContent;
pub use event::PendingApprovalView;
pub use event::TurnAbortReason;
pub use event::WorkCommandEvent;
pub use event::WorkCommandPage;
pub use event::WorkCommandResult;
pub use event::WorkContextStats;
pub use event::WorkHistoryEvent;
pub use event::WorkHistoryKind;
pub use event::WorkHistoryPage;
pub use event::is_shell_command;
pub use items::ContentItem;
pub use items::ImageDetail;
pub use items::ResponseItem;
pub use items::Role;
pub use items::TokenUsage;
pub use items::ToolOutputPayload;
pub use op::Op;
pub use op::Submission;
pub use op::UserInputItem;
pub use plan::PlanItemArg;
pub use plan::PlanValidationError;
pub use plan::StepStatus;
pub use plan::UpdatePlanArgs;
pub use policy::ApprovalPolicy;
pub use policy::AuthMode;
pub use policy::BlockerSource;
pub use policy::BudgetMode;
pub use policy::CapabilityKind;
pub use policy::CapabilityPolicy;
pub use policy::DesktopLeaseState;
pub use policy::OrchestrationProfileKind;
pub use policy::OutputTokenField;
pub use policy::PermissionTier;
pub use policy::ProviderDialect;
pub use policy::ReasoningEffort;
pub use policy::ReasoningReplayMode;
pub use policy::ReviewDecision;
pub use policy::SandboxPolicy;
pub use policy::TemperaturePolicy;
pub use policy::WorkModelSelection;
pub use policy::WorkerControlAction;
pub use reasoning::ModelCapabilities;
pub use reasoning::is_obviously_non_deepseek_model;
pub use reasoning::join_endpoint_path;
pub use reasoning::normalize_provider_base_url;
pub use truncation::TextTruncation;
pub use truncation::TruncationPolicy;
pub use truncation::approx_bytes_for_tokens;
pub use truncation::approx_token_count;
pub use truncation::approx_tokens_from_byte_count;
pub use truncation::formatted_truncate_text;
pub use truncation::plan_token_truncation;
pub use truncation::take_bytes_at_char_boundary;
pub use truncation::truncate_middle_chars;
pub use truncation::truncate_text;
pub use work_intent::WorkIntent;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn submission_and_event_serde_roundtrip() {
        let sub = Submission {
            id: "sub-1".to_string(),
            op: Op::UserTurn {
                items: vec![UserInputItem::text("hello")],
                cwd: PathBuf::from("."),
                approval_policy: Some(ApprovalPolicy::OnRequest),
                sandbox_policy: Some(SandboxPolicy::default()),
                model: Some("gpt-5.2-codex".to_string()),
                max_turns: Some(8),
            },
        };
        let json = serde_json::to_string(&sub).unwrap();
        let decoded: Submission = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, sub);

        let evt = Event {
            id: "sub-1".to_string(),
            msg: EventMsg::TurnComplete {
                turn_id: "turn-1".to_string(),
                last_agent_message: Some("done".to_string()),
                usage: TokenUsage::with_cache_metrics(10, 5, Some(2), 15),
                tool_calls_count: 1,
            },
        };
        let evt_json = serde_json::to_string(&evt).unwrap();
        let evt_decoded: Event = serde_json::from_str(&evt_json).unwrap();
        assert_eq!(evt_decoded, evt);
    }

    #[test]
    fn plan_validation_rejects_multiple_in_progress_and_empty_steps() {
        let valid = UpdatePlanArgs {
            explanation: Some("working".to_string()),
            plan: vec![
                PlanItemArg {
                    step: "Step 1".to_string(),
                    status: StepStatus::Completed,
                },
                PlanItemArg {
                    step: "Step 2".to_string(),
                    status: StepStatus::InProgress,
                },
                PlanItemArg {
                    step: "Step 3".to_string(),
                    status: StepStatus::Pending,
                },
            ],
        };
        assert_eq!(valid.validate(), Ok(()));

        let invalid_multi = UpdatePlanArgs {
            explanation: None,
            plan: vec![
                PlanItemArg {
                    step: "Step 1".to_string(),
                    status: StepStatus::InProgress,
                },
                PlanItemArg {
                    step: "Step 2".to_string(),
                    status: StepStatus::InProgress,
                },
            ],
        };
        assert_eq!(
            invalid_multi.validate(),
            Err(PlanValidationError::MultipleInProgress { count: 2 })
        );

        let invalid_empty = UpdatePlanArgs {
            explanation: None,
            plan: vec![PlanItemArg {
                step: "   ".to_string(),
                status: StepStatus::Pending,
            }],
        };
        assert_eq!(
            invalid_empty.validate(),
            Err(PlanValidationError::EmptyStep { index: 0 })
        );
    }

    #[test]
    fn response_item_message_text_joins_parts() {
        let item = ResponseItem::Message {
            role: Role::Assistant,
            content: vec![ContentItem::text("hello"), ContentItem::text("world")],
        };
        assert_eq!(item.message_text().as_deref(), Some("hello\nworld"));
    }

    #[test]
    fn orchestration_ops_and_events_preserve_eq_and_serde_roundtrip() {
        fn assert_eq_trait<T: Eq>() {}
        assert_eq_trait::<EventMsg>();
        assert_eq_trait::<Event>();
        assert_eq_trait::<Op>();
        assert_eq_trait::<Submission>();
        assert_eq_trait::<ContentItem>();
        assert_eq_trait::<ToolOutputPayload>();
        assert_eq_trait::<CapabilityPolicy>();
        assert_eq_trait::<BudgetMode>();
        assert_eq_trait::<DesktopLeaseState>();
        assert_eq_trait::<DaemonEventEnvelope>();
        assert_eq_trait::<PendingApprovalView>();
        assert_eq_trait::<ProviderDialect>();

        // Verify Restricted default policy allows read-only web with SSRF guard
        let default_policy = CapabilityPolicy::default();
        assert_eq!(default_policy.permission_tier, PermissionTier::Restricted);
        assert!(default_policy.allow_web_read);
        assert!(default_policy.enforce_ssrf_guard);
        assert!(!default_policy.allow_computer_use);

        // Verify fixed-point BudgetMode bps and serde roundtrip
        let usage = TokenUsage::with_cache_metrics(400, 100, Some(200), 500);
        assert_eq!(
            BudgetMode::OutputTokens(200).consumed_bps(usage),
            Some(5000)
        );
        assert_eq!(
            BudgetMode::TotalTokens(1000).consumed_bps(usage),
            Some(5000)
        );
        assert_eq!(BudgetMode::Unlimited.consumed_bps(usage), None);
        for mode in [
            BudgetMode::OutputTokens(1000),
            BudgetMode::TotalTokens(5000),
            BudgetMode::Unlimited,
        ] {
            let decoded: BudgetMode =
                serde_json::from_str(&serde_json::to_string(&mode).unwrap()).unwrap();
            assert_eq!(decoded, mode);
        }

        let envelope = DaemonEventEnvelope {
            seq: 42,
            ts_ms: 1_700_000_000_000,
            scope: EventScope {
                project_id: Some("proj_1".into()),
                chat_id: Some("chat_1".into()),
                work_id: None,
                worker_id: None,
            },
            event: EventMsg::AgentReasoningDelta {
                delta: "thinking...".into(),
            },
        };
        let env_decoded: DaemonEventEnvelope =
            serde_json::from_str(&serde_json::to_string(&envelope).unwrap()).unwrap();
        assert_eq!(env_decoded, envelope);

        let img_payload = ToolOutputPayload::with_attachments(
            "captured",
            Some(true),
            vec![ContentItem::image_artifact(
                "art_abc",
                "image/png",
                Some(1280),
                Some(720),
                Some(ImageDetail::Auto),
            )],
        );
        let payload_decoded: ToolOutputPayload =
            serde_json::from_str(&serde_json::to_string(&img_payload).unwrap()).unwrap();
        assert_eq!(payload_decoded, img_payload);

        let ops = vec![
            Op::BoostTurn {
                items: vec![UserInputItem::text("refactor module")],
                cwd: PathBuf::from("."),
                profile: OrchestrationProfileKind::Boost,
                approval_policy: Some(ApprovalPolicy::OnRequest),
                sandbox_policy: Some(SandboxPolicy::default()),
                model: Some("gpt-5.2-codex".to_string()),
                max_turns: Some(16),
            },
            Op::WorkerControl {
                worker_id: "w-1".to_string(),
                action: WorkerControlAction::Steer {
                    guidance: "focus on lock ordering".to_string(),
                },
            },
            Op::ExecApproval {
                approval_id: "appr-1".to_string(),
                call_id: "call-1".to_string(),
                decision: ReviewDecision::ApprovedForSession,
            },
        ];
        for op in ops {
            let json = serde_json::to_string(&op).unwrap();
            let decoded: Op = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, op);
        }

        let events = vec![
            EventMsg::ApprovalRequested {
                approval_id: "appr-1".to_string(),
                scope_id: "worker-1".to_string(),
                call_id: "call-1".to_string(),
                tool_name: "shell_command".to_string(),
                reason: "may mutate".to_string(),
                summary: "cargo test".to_string(),
            },
            EventMsg::OrchestrationPhaseChanged {
                run_id: "run-1".to_string(),
                from_phase: "intake".to_string(),
                to_phase: "decomposition".to_string(),
                reason: "complex multi-file task".to_string(),
            },
            EventMsg::WorkerLifecycle {
                run_id: "run-1".to_string(),
                worker_id: "w-1".to_string(),
                archetype: "implementer".to_string(),
                status: "running".to_string(),
                phase: "execution".to_string(),
                summary: Some("patching parser".to_string()),
            },
            EventMsg::GateEvaluated {
                run_id: "run-1".to_string(),
                gate_name: "delegation_gate".to_string(),
                passed: true,
                score_bps: 7500,
                reason: "2 independent branches".to_string(),
            },
            EventMsg::VerificationRecorded {
                run_id: "run-1".to_string(),
                route_id: "route-1".to_string(),
                verifier_id: "ver-1".to_string(),
                passed: true,
                score_bps: 10000,
                workspace_remained_clean: true,
                summary: "all tests passed".to_string(),
            },
        ];
        for msg in events {
            let json = serde_json::to_string(&msg).unwrap();
            let decoded: EventMsg = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn token_usage_tracks_optional_cache_denominator_and_normalizes_legacy_zero() {
        let mut total = TokenUsage::default();
        total += TokenUsage::with_cache_metrics(10_000, 100, None, 10_100);
        total += TokenUsage::with_cache_metrics(10_000, 100, Some(8_000), 10_100);
        total += TokenUsage::with_cache_metrics(10_000, 100, Some(0), 10_100);
        assert_eq!(total.input_tokens, 30_000);
        assert_eq!(total.cached_input_tokens, Some(8_000));
        assert_eq!(total.cache_reported_input_tokens, 20_000);
        assert!((total.cache_hit_rate().unwrap() - 0.4).abs() < 1e-9);
        assert!((total.cache_coverage().unwrap() - (2.0 / 3.0)).abs() < 1e-9);

        let encoded = serde_json::to_string(&TokenUsage::with_cache_metrics(10_000, 0, Some(0), 10_000)).unwrap();
        let decoded: TokenUsage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.cached_input_tokens, Some(0));
        assert_eq!(decoded.cache_reported_input_tokens, 10_000);

        let legacy_zero: TokenUsage = serde_json::from_str(
            r#"{"input_tokens":10000,"output_tokens":500,"cached_input_tokens":0,"total_tokens":10500}"#,
        )
        .unwrap();
        assert_eq!(legacy_zero.cached_input_tokens, None);
        assert_eq!(legacy_zero.cache_reported_input_tokens, 0);

        let legacy_hit: TokenUsage = serde_json::from_str(
            r#"{"input_tokens":10000,"output_tokens":500,"cached_input_tokens":8000,"total_tokens":10500}"#,
        )
        .unwrap();
        assert_eq!(legacy_hit.cached_input_tokens, Some(8_000));
        assert_eq!(legacy_hit.cache_reported_input_tokens, 10_000);
    }
}
