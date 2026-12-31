pub mod browser;
pub mod capability;
pub mod computer_use;
pub mod context;
pub mod handlers;
pub mod locks;
pub mod orchestrator;
pub mod parallel;
pub mod project_file;
pub mod registry;
pub mod router;
pub mod skills;
pub mod spec;
pub mod verification_policy;
pub mod web;

pub use browser::BrowserManager;
pub use browser::BrowserScreenshot;
pub use browser::BrowserTabInfo;
pub use browser::BrowserTypeRequest;
pub use browser::CdpClient;
pub use browser::DomElementRef;
pub use browser::DomSnapshot;
pub use browser::detect_browser_binary;
pub use capability::CapabilityBundleConfig;
pub use capability::CapabilityDisposer;
pub use capability::CapabilityPackage;
pub use capability::CapabilityRegistry;
pub use capability::CapabilityStatus;
pub use capability::ExecutionTier;
pub use capability::PromptFragment;
pub use computer_use::AntiSelfApprovalGuard;
pub use computer_use::DEFAULT_DESKTOP_LEASE_TTL_MS;
pub use computer_use::DesktopBackend;
pub use computer_use::DesktopCapture;
pub use computer_use::DesktopLeaseManager;
pub use computer_use::DesktopMouseButton;
pub use computer_use::DesktopWindowInfo;
#[cfg(windows)]
pub use computer_use::EmergencyStopHotkeyGuard;
pub use computer_use::ScreenRect;
pub use computer_use::StubDesktopBackend;
pub use computer_use::UiTreeNode;
pub use computer_use::UiTreeSnapshot;
#[cfg(windows)]
pub use computer_use::WindowsDesktopBackend;
pub use computer_use::default_desktop_backend;
pub use computer_use::encode_rgb_png;
pub use context::ApprovalRequest;
pub use context::ApprovalRequester;
pub use context::ArchivedToolOutput;
pub use context::BinaryArtifactWriter;
pub use context::EventEmitter;
pub use context::LocalScratchArtifactWriter;
pub use context::MilestoneObserver;
pub use context::NoopApprovalRequester;
pub use context::NoopEventEmitter;
pub use context::PendingApproval;
pub use context::RawOutputRecorder;
pub use context::SessionApprovals;
pub use context::StoredBinaryArtifact;
pub use context::ToolAccessPolicy;
pub use context::ToolContext;
pub use context::ToolError;
pub use context::ToolInvocation;
pub use handlers::build_default_registry;
pub use locks::CachedNetworkResponse;
pub use locks::ConcurrencyDomain;
pub use locks::MutationDomain;
pub use locks::ResourceCoordinator;
pub use locks::ResourceCoordinatorConfig;
pub use locks::ResourceCoordinatorStats;
pub use locks::ResourceGuard;
pub use locks::ResourcePriority;
pub use locks::SingleflightCache;
pub use locks::WorkspaceLockGuard;
pub use locks::WorkspaceLockManager;
pub use locks::normalize_lock_key;
pub use locks::resolve_effective_workdir;
pub use openo1_apply_patch::PatchObserver;
pub use openo1_apply_patch::is_within_allowed_roots;
pub use orchestrator::ApprovalRequirement;
pub use orchestrator::ToolOrchestrator;
pub use parallel::ToolCallRuntime;
pub use registry::ReplayClass;
pub use registry::ToolHandler;
pub use registry::ToolKind;
pub use registry::ToolRegistry;
pub use registry::ToolRegistryBuilder;
pub use router::ToolRouter;
pub use skills::ListSkillsHandler;
pub use skills::ReadSkillHandler;
pub use skills::SkillEntry;
pub use skills::SkillRegistry;
pub use skills::SkillRoot;
pub use skills::SkillScope;
pub use skills::SkillSummary;
pub use spec::ApplyPatchMode;
pub use spec::FreeformToolFormat;
pub use spec::FreeformToolSpec;
pub use spec::FunctionToolSpec;
pub use spec::ToolCall;
pub use spec::ToolPayload;
pub use spec::ToolResult;
pub use spec::ToolSpec;
pub use verification_policy::Sha256Hasher;
pub use verification_policy::VerificationCommandClass;
pub use verification_policy::VerificationShellPolicy;
pub use verification_policy::WorkspaceCleanlinessSnapshot;
pub use verification_policy::WorkspaceDiff;
pub use verification_policy::sha256_file_streaming;
pub use verification_policy::sha256_hex;
pub use web::BraveSearchProvider;
pub use web::DEFAULT_RATE_LIMIT_COOLDOWN;
pub use web::DuckDuckGoHtmlProvider;
pub use web::EXA_HOSTED_MCP_ENDPOINT;
pub use web::ExaMcpSearchProvider;
pub use web::ExaSearchProvider;
pub use web::FallbackSearchProvider;
pub use web::GenericHttpSearchProvider;
pub use web::KeenableSearchProvider;
pub use web::MAX_RATE_LIMIT_COOLDOWN;
pub use web::SearchAttemptRecord;
pub use web::SearchCallError;
pub use web::SearchCooldownKey;
pub use web::SearchCooldownTable;
pub use web::SearchProvider;
pub use web::SearchProviderConfig;
pub use web::SearchQuery;
pub use web::SearchResponse;
pub use web::SearchResultItem;
pub use web::SearxngSearchProvider;
pub use web::SsrfGuard;
pub use web::TavilySearchProvider;
pub use web::api_key_fingerprint;
pub use web::build_default_search_provider;
pub use web::build_search_provider;
pub use web::canonical_url_dedup_key;
pub use web::has_any_header_case_insensitive;
pub use web::html_to_markdown;
pub use web::is_forbidden_ip;
pub use web::safe_http_fetch;
pub use web::sanitize_url_for_display;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use async_trait::async_trait;
    use openo1_protocol::ApprovalPolicy;
    use openo1_protocol::EventMsg;
    use openo1_protocol::ReviewDecision;
    use openo1_protocol::SandboxPolicy;
    use openo1_protocol::TruncationPolicy;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::sync::Mutex;

    use super::*;
    use crate::handlers::is_known_safe_read_only_command;

    struct RecordingEmitter {
        events: Mutex<Vec<EventMsg>>,
    }

    impl RecordingEmitter {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl EventEmitter for RecordingEmitter {
        async fn emit(&self, msg: EventMsg) {
            self.events.lock().await.push(msg);
        }
    }

    struct ScriptedApproval {
        decision: ReviewDecision,
        calls: AtomicUsize,
    }

    impl ApprovalRequester for ScriptedApproval {
        fn register(&self, _scope_id: &str, _req: ApprovalRequest) -> PendingApproval {
            self.calls.fetch_add(1, Ordering::SeqCst);
            PendingApproval::immediate(self.decision)
        }
    }

    #[tokio::test]
    async fn read_file_list_dir_grep_files_and_plan_work() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"hello openo1\");\n}\n",
        )
        .unwrap();
        fs::write(root.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let emitter = Arc::new(RecordingEmitter::new());
        let mut ctx = ToolContext::new(root.clone(), root.clone());
        ctx.event_emitter = emitter.clone();
        let ctx = Arc::new(ctx);

        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));

        // read_file normal + binary guard + path escape
        let r_read = router
            .dispatch(
                ToolCall {
                    call_id: "c1".into(),
                    name: "read_file".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"file_path": "src/main.rs", "offset": 2, "limit": 1})
                            .to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(r_read.success);
        assert!(
            r_read
                .content
                .contains("L2:     println!(\"hello openo1\");")
        );

        let r_bin = router
            .dispatch(
                ToolCall {
                    call_id: "c2".into(),
                    name: "read_file".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"file_path": "bin.dat"}).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(!r_bin.success);
        assert!(r_bin.content.contains("binary"));

        let r_escape = router
            .dispatch(
                ToolCall {
                    call_id: "c3".into(),
                    name: "read_file".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"file_path": "../outside.txt"}).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(!r_escape.success);
        assert!(r_escape.content.contains("outside workspace"));

        // list_dir
        let r_list = router
            .dispatch(
                ToolCall {
                    call_id: "c4".into(),
                    name: "list_dir".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"dir_path": ".", "depth": 2}).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(r_list.success);
        assert!(r_list.content.contains("src/"));
        assert!(r_list.content.contains("src/main.rs"));

        // grep_files
        let r_grep = router
            .dispatch(
                ToolCall {
                    call_id: "c5".into(),
                    name: "grep_files".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"pattern": "openo1", "include": "*.rs"}).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(r_grep.success);
        assert!(r_grep.content.contains("src/main.rs:2:"));

        // update_plan
        let r_plan = router
            .dispatch(
                ToolCall {
                    call_id: "c6".into(),
                    name: "update_plan".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({
                            "explanation": "init",
                            "plan": [
                                {"step": "Read files", "status": "completed"},
                                {"step": "Patch code", "status": "in_progress"}
                            ]
                        })
                        .to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(r_plan.success);
        assert_eq!(r_plan.content, "Plan updated");
        let events = emitter.events.lock().await;
        assert!(events.iter().any(|e| matches!(e, EventMsg::PlanUpdate(_))));
    }

    #[tokio::test]
    async fn apply_patch_handler_respects_sandbox_and_approval() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));

        let patch = "*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch";

        // ReadOnly rejects
        let mut ro_ctx = ToolContext::new(root.clone(), root.clone());
        ro_ctx.sandbox_policy = SandboxPolicy::ReadOnly;
        let res_ro = router
            .dispatch(
                ToolCall {
                    call_id: "p1".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: patch.into(),
                    },
                },
                Arc::new(ro_ctx),
            )
            .await;
        assert!(!res_ro.success);
        assert!(!root.join("a.txt").exists());

        // UnlessTrusted + Denied does not touch disk
        let approver_deny = Arc::new(ScriptedApproval {
            decision: ReviewDecision::Denied,
            calls: AtomicUsize::new(0),
        });
        let mut deny_ctx = ToolContext::new(root.clone(), root.clone());
        deny_ctx.approval_policy = ApprovalPolicy::UnlessTrusted;
        deny_ctx.approval_requester = approver_deny.clone();
        let res_deny = router
            .dispatch(
                ToolCall {
                    call_id: "p2".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: patch.into(),
                    },
                },
                Arc::new(deny_ctx),
            )
            .await;
        assert!(!res_deny.success);
        assert_eq!(approver_deny.calls.load(Ordering::SeqCst), 1);
        assert!(!root.join("a.txt").exists());

        // ApprovedForSession caches key
        let approver_session = Arc::new(ScriptedApproval {
            decision: ReviewDecision::ApprovedForSession,
            calls: AtomicUsize::new(0),
        });
        let mut sess_ctx = ToolContext::new(root.clone(), root.clone());
        assert!(sess_ctx.patch_observer.is_none());
        sess_ctx.approval_policy = ApprovalPolicy::UnlessTrusted;
        sess_ctx.approval_requester = approver_session.clone();
        let sess_ctx = Arc::new(sess_ctx);

        let res_ok1 = router
            .dispatch(
                ToolCall {
                    call_id: "p3".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: patch.into(),
                    },
                },
                sess_ctx.clone(),
            )
            .await;
        assert!(res_ok1.success);
        assert!(
            res_ok1.metadata["unified_diff"]
                .as_str()
                .unwrap()
                .contains("+hello")
        );
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "hello\n");

        let update_patch =
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-hello\n+world\n*** End Patch";
        let res_ok2 = router
            .dispatch(
                ToolCall {
                    call_id: "p4".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"patch": update_patch}).to_string(),
                    },
                },
                sess_ctx.clone(),
            )
            .await;
        assert!(res_ok2.success);
        assert_eq!(approver_session.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "world\n");
    }

    fn observed_patch(input: &str) -> ToolCall {
        ToolCall {
            call_id: "observed".into(),
            name: "apply_patch".into(),
            payload: ToolPayload::Custom {
                input: input.into(),
            },
        }
    }

    #[tokio::test]
    async fn apply_patch_receipts_are_host_only_and_require_approval() {
        struct Observer(AtomicUsize);
        impl PatchObserver for Observer {
            fn on_write(
                &self,
                path: &std::path::Path,
                before: Option<&[u8]>,
                after: Option<&[u8]>,
            ) {
                assert_eq!(path.file_name().unwrap(), "file.txt");
                assert_eq!(before.unwrap(), b"private-old\n");
                assert_eq!(after.unwrap(), b"private-new\n");
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        fs::write(root.join("file.txt"), "private-old\n").unwrap();
        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));
        let observer = Arc::new(Observer(AtomicUsize::new(0)));
        let emitter = Arc::new(RecordingEmitter::new());
        let mut ctx = ToolContext::new(root.clone(), root.clone());
        ctx.patch_observer = Some(observer.clone());
        ctx.event_emitter = emitter.clone();
        ctx.approval_policy = ApprovalPolicy::UnlessTrusted;
        let patch = observed_patch(
            "*** Begin Patch\n*** Update File: file.txt\n@@\n-private-old\n+private-new\n*** End Patch",
        );
        let denied = router.dispatch(patch.clone(), Arc::new(ctx.clone())).await;
        assert!(!denied.success);
        assert_eq!(observer.0.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"private-old\n");

        ctx.approval_policy = ApprovalPolicy::Never;
        let ctx = Arc::new(ctx);
        let result = router.dispatch(patch.clone(), ctx.clone()).await;
        assert!(result.success, "{}", result.content);
        assert_eq!(result.metadata["modified"], json!(["file.txt"]));
        assert!(result.metadata.get("unified_diff").is_none());
        assert!(!serde_json::to_string(&result).unwrap().contains("private-"));
        for invalid in [
            patch,
            observed_patch("*** Begin Patch\nprivate-malformed\n*** End Patch"),
        ] {
            let err = router.dispatch(invalid, ctx.clone()).await;
            assert!(!err.success);
            assert!(!err.content.contains("private-"));
        }
        assert_eq!(observer.0.load(Ordering::SeqCst), 1);
        let events = emitter.events.lock().await;
        assert!(events.iter().any(|event| matches!(
            event, EventMsg::ToolCallBegin { arguments_preview, .. } if arguments_preview == "apply_patch"
        )));
        assert!(!format!("{events:?}").contains("private-"));
    }

    #[tokio::test]
    async fn apply_patch_holds_the_path_lock_through_cancelled_or_dropped_receipts() {
        use std::sync::mpsc;
        use std::time::Duration;

        use tokio::sync::Notify;
        use tokio::time::timeout;

        const LIMIT: Duration = Duration::from_secs(5);
        struct PausedObserver {
            started: Notify,
            release: std::sync::Mutex<mpsc::Receiver<()>>,
        }
        impl PatchObserver for PausedObserver {
            fn on_write(&self, _: &std::path::Path, _: Option<&[u8]>, _: Option<&[u8]>) {
                self.started.notify_one();
                // A failed assertion must not keep a blocking worker alive indefinitely.
                let _ = self.release.lock().unwrap().recv_timeout(LIMIT);
            }
        }

        for abort_dispatch in [false, true] {
            let dir = tempdir().unwrap();
            let root = dir.path().to_owned();
            let (release_tx, release_rx) = mpsc::channel();
            let observer = Arc::new(PausedObserver {
                started: Notify::new(),
                release: std::sync::Mutex::new(release_rx),
            });
            let mut ctx = ToolContext::new(root.clone(), root.clone());
            ctx.patch_observer = Some(observer.clone());
            ctx.approval_policy = ApprovalPolicy::Never;
            let coordinator = ctx.resource_coordinator().clone();
            let cancel = ctx.cancel_token.clone();
            let mut dispatch = tokio::spawn(async move {
                let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));
                let call =
                    observed_patch("*** Begin Patch\n*** Add File: file\n+new\n*** End Patch");
                router.dispatch(call, Arc::new(ctx)).await
            });
            timeout(LIMIT, observer.started.notified()).await.unwrap();
            assert_eq!(fs::read(root.join("file")).unwrap(), b"new\n");
            if abort_dispatch {
                dispatch.abort();
                assert!(
                    timeout(LIMIT, &mut dispatch)
                        .await
                        .unwrap()
                        .unwrap_err()
                        .is_cancelled()
                );
            } else {
                cancel.cancel();
                tokio::task::yield_now().await;
                assert!(!dispatch.is_finished());
            }
            let next = coordinator.acquire(
                ConcurrencyDomain::WorkspaceWritePaths {
                    workdir: root.clone(),
                    paths: vec![root.join("file")],
                },
                ResourcePriority::Background,
            );
            tokio::pin!(next);
            assert!(futures::poll!(&mut next).is_pending());
            release_tx.send(()).unwrap();
            let _guard = timeout(LIMIT, next).await.unwrap();
            if !abort_dispatch {
                let outcome = timeout(LIMIT, dispatch).await.unwrap().unwrap();
                assert!(!outcome.success && outcome.content.contains("aborted"));
            }
        }
    }

    #[tokio::test]
    async fn shell_tools_execute_truncate_timeout_and_classify() {
        assert!(is_known_safe_read_only_command("git status"));
        assert!(is_known_safe_read_only_command("echo hello"));
        assert!(!is_known_safe_read_only_command("echo hi > out.txt"));
        assert!(!is_known_safe_read_only_command("git status && rm -rf x"));
        assert!(!is_known_safe_read_only_command(
            "git diff --output=a.patch"
        ));

        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut ctx = ToolContext::new(root.clone(), root.clone());
        ctx.approval_policy = ApprovalPolicy::Never;
        ctx.truncation_policy = TruncationPolicy::Bytes(80);
        let ctx = Arc::new(ctx);

        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));

        // Normal output + truncation
        let res = router
            .dispatch(
                ToolCall {
                    call_id: "s1".into(),
                    name: "exec_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({
                            "cmd": "echo '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz'"
                        })
                        .to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(res.success);
        assert!(res.content.contains("Exit code: 0"));
        assert!(res.content.contains("truncated"));

        // Non-zero exit code
        let res_err = router
            .dispatch(
                ToolCall {
                    call_id: "s2".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"command": "exit 7"}).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(!res_err.success);
        assert!(res_err.content.contains("Exit code: 7"));

        // Timeout terminates process
        let mut timeout_ctx = ToolContext::new(root.clone(), root.clone());
        timeout_ctx.approval_policy = ApprovalPolicy::Never;
        timeout_ctx.truncation_policy = TruncationPolicy::Tokens(1000);
        let sleep_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 5"
        } else {
            "sleep 5"
        };
        let res_timeout = router
            .dispatch(
                ToolCall {
                    call_id: "s3".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({"command": sleep_cmd, "timeout_ms": 200}).to_string(),
                    },
                },
                Arc::new(timeout_ctx),
            )
            .await;
        assert!(!res_timeout.success);
        assert!(res_timeout.content.contains("timed out"));
    }

    #[tokio::test]
    async fn parallel_runtime_overlaps_reads_and_serializes_writes() {
        struct DelayReadTool {
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ToolHandler for DelayReadTool {
            fn name(&self) -> &'static str {
                "delay_read"
            }
            fn spec(&self) -> ToolSpec {
                ToolSpec::Function(FunctionToolSpec {
                    name: "delay_read".into(),
                    description: "read".into(),
                    parameters: json!({"type": "object"}),
                    strict: false,
                })
            }
            fn is_mutating(&self, _: &ToolInvocation) -> bool {
                false
            }
            fn approval_requirement(
                &self,
                _: &ToolInvocation,
            ) -> Result<ApprovalRequirement, ToolError> {
                Ok(ApprovalRequirement::Skip)
            }
            async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolResult::ok(inv.call_id))
            }
        }

        struct DelayWriteTool {
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ToolHandler for DelayWriteTool {
            fn name(&self) -> &'static str {
                "delay_write"
            }
            fn spec(&self) -> ToolSpec {
                ToolSpec::Function(FunctionToolSpec {
                    name: "delay_write".into(),
                    description: "write".into(),
                    parameters: json!({"type": "object"}),
                    strict: false,
                })
            }
            fn is_mutating(&self, _: &ToolInvocation) -> bool {
                true
            }
            fn approval_requirement(
                &self,
                _: &ToolInvocation,
            ) -> Result<ApprovalRequirement, ToolError> {
                Ok(ApprovalRequirement::Skip)
            }
            async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolResult::ok(inv.call_id))
            }
        }

        let read_active = Arc::new(AtomicUsize::new(0));
        let read_max = Arc::new(AtomicUsize::new(0));
        let write_active = Arc::new(AtomicUsize::new(0));
        let write_max = Arc::new(AtomicUsize::new(0));

        let registry = ToolRegistryBuilder::new()
            .register(DelayReadTool {
                active: read_active,
                max_active: read_max.clone(),
            })
            .register(DelayWriteTool {
                active: write_active,
                max_active: write_max.clone(),
            })
            .build();
        let runtime = ToolCallRuntime::new(Arc::new(ToolRouter::new(registry)));
        let dir = tempdir().unwrap();
        let ctx = Arc::new(ToolContext::new(dir.path().into(), dir.path().into()));

        let calls = vec![
            ToolCall {
                call_id: "r1".into(),
                name: "delay_read".into(),
                payload: ToolPayload::Function {
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                call_id: "r2".into(),
                name: "delay_read".into(),
                payload: ToolPayload::Function {
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                call_id: "w1".into(),
                name: "delay_write".into(),
                payload: ToolPayload::Function {
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                call_id: "w2".into(),
                name: "delay_write".into(),
                payload: ToolPayload::Function {
                    arguments: "{}".into(),
                },
            },
        ];

        let out = runtime.execute_batch(calls, ctx).await;
        let ids: Vec<String> = out.into_iter().map(|(c, _)| c.call_id).collect();
        assert_eq!(ids, vec!["r1", "r2", "w1", "w2"]);
        assert!(read_max.load(Ordering::SeqCst) >= 2);
        assert_eq!(write_max.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn raw_output_recorder_sees_untruncated_output_and_single_truncation_runs() {
        struct CaptureRecorder {
            captured: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl RawOutputRecorder for CaptureRecorder {
            async fn record_raw_output(
                &self,
                _call_id: &str,
                _tool_name: &str,
                raw_content: &str,
                _metadata: &serde_json::Value,
            ) -> Option<String> {
                self.captured.lock().await.push(raw_content.to_string());
                Some("art_raw_1".to_string())
            }
        }

        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let recorder = Arc::new(CaptureRecorder {
            captured: Mutex::new(Vec::new()),
        });

        let mut ctx = ToolContext::new(root.clone(), root.clone());
        ctx.approval_policy = ApprovalPolicy::Never;
        ctx.truncation_policy = TruncationPolicy::Bytes(90);
        ctx.raw_output_recorder = Some(recorder.clone());

        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));
        let payload_str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".repeat(5);
        let res = router
            .dispatch(
                ToolCall {
                    call_id: "raw_1".into(),
                    name: "exec_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({ "cmd": format!("echo {payload_str}") }).to_string(),
                    },
                },
                Arc::new(ctx),
            )
            .await;

        assert!(res.success);
        assert_eq!(res.metadata["truncated"], json!(true));
        assert_eq!(res.metadata["raw_artifact_ref"], json!("art_raw_1"));
        assert!(res.metadata["command"].as_str().unwrap().contains("echo"));
        assert!(!res.metadata["workdir"].as_str().unwrap().is_empty());
        assert!(res.metadata["raw_output_bytes"].as_u64().unwrap() >= payload_str.len() as u64);
        // Only ONE truncation warning header (no double truncation!)
        assert_eq!(res.content.matches("Warning: truncated output").count(), 1);

        let recorded = recorder.captured.lock().await;
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].contains(&payload_str));
        assert!(!recorded[0].contains("Warning: truncated output"));
    }

    #[tokio::test]
    async fn access_policy_runs_before_session_approvals_and_roles_are_isolated() {
        struct DenyApplyPatch;
        impl ToolAccessPolicy for DenyApplyPatch {
            fn check_access(
                &self,
                tool_name: &str,
                _domain: &MutationDomain,
                _workdir: &std::path::Path,
            ) -> Result<(), String> {
                if tool_name == "apply_patch" {
                    Err("verifier cannot mutate files".to_string())
                } else {
                    Ok(())
                }
            }
        }

        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));
        let shared_approvals = Arc::new(SessionApprovals::new());
        let patch = "*** Begin Patch\n*** Add File: x.txt\n+hi\n*** End Patch";
        let resolved_key = format!(
            "apply_patch:{}",
            root.join("x.txt")
                .canonicalize()
                .unwrap_or_else(|_| root.join("x.txt"))
                .display()
        );
        shared_approvals
            .approve_for_session("verifier", resolved_key.clone())
            .await;
        shared_approvals
            .approve_for_session("implementer", resolved_key)
            .await;

        // Even though session approvals cached it, access_policy blocks verifier BEFORE approvals!
        let mut verifier_ctx = ToolContext::new(root.clone(), root.clone());
        verifier_ctx.role_tag = "verifier".to_string();
        verifier_ctx.approvals = Arc::clone(&shared_approvals);
        verifier_ctx.access_policy = Some(Arc::new(DenyApplyPatch));
        let denied = router
            .dispatch(
                ToolCall {
                    call_id: "ap1".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: patch.into(),
                    },
                },
                Arc::new(verifier_ctx),
            )
            .await;
        assert!(!denied.success);
        assert!(denied.content.contains("Tool access denied by scope"));
        assert!(!root.join("x.txt").exists());

        // Role isolation: approval cached for role A does NOT apply to role B
        let approver = Arc::new(ScriptedApproval {
            decision: ReviewDecision::ApprovedForSession,
            calls: AtomicUsize::new(0),
        });
        let mut ctx_a = ToolContext::new(root.clone(), root.clone());
        ctx_a.role_tag = "role_a".to_string();
        ctx_a.approval_policy = ApprovalPolicy::UnlessTrusted;
        ctx_a.approvals = Arc::new(SessionApprovals::new());
        ctx_a.approval_requester = approver.clone();

        let res_a = router
            .dispatch(
                ToolCall {
                    call_id: "ap2".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: patch.into(),
                    },
                },
                Arc::new(ctx_a.clone()),
            )
            .await;
        assert!(res_a.success);
        assert_eq!(approver.calls.load(Ordering::SeqCst), 1);

        let mut ctx_b = ctx_a;
        ctx_b.role_tag = "role_b".to_string();
        let update = "*** Begin Patch\n*** Update File: x.txt\n@@\n-hi\n+bye\n*** End Patch";
        let res_b = router
            .dispatch(
                ToolCall {
                    call_id: "ap3".into(),
                    name: "apply_patch".into(),
                    payload: ToolPayload::Custom {
                        input: update.into(),
                    },
                },
                Arc::new(ctx_b),
            )
            .await;
        assert!(res_b.success);
        // Must prompt again because role_b does not inherit role_a's session approval!
        assert_eq!(approver.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn verification_shell_policy_enforces_allowlist_and_records_cleanliness() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("note.txt"), "clean\n").unwrap();

        let mut ctx = ToolContext::new(root.clone(), root.clone());
        ctx.approval_policy = ApprovalPolicy::Never;
        ctx.verification_shell_policy = Some(Arc::new(VerificationShellPolicy::new(
            scratch.path().to_path_buf(),
        )));
        let ctx = Arc::new(ctx);
        let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));

        // Disallowed command with redirection is rejected
        let bad = router
            .dispatch(
                ToolCall {
                    call_id: "v1".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({ "command": "echo dirty > dirty.txt" }).to_string(),
                    },
                },
                ctx.clone(),
            )
            .await;
        assert!(!bad.success);
        assert!(bad.content.contains("Rejected:"));
        assert!(!root.join("dirty.txt").exists());

        // Allowed read-only command succeeds and reports workspace_remained_clean = true
        let ok = router
            .dispatch(
                ToolCall {
                    call_id: "v2".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({ "command": "echo verification_ok" }).to_string(),
                    },
                },
                ctx,
            )
            .await;
        assert!(ok.success);
        assert_eq!(ok.metadata["workspace_remained_clean"], json!(true));

        // PowerShell subexpression injection is rejected and never creates files on disk
        let injected = router
            .dispatch(
                ToolCall {
                    call_id: "v3".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({ "command": "echo (Set-Content pwned.txt x)" })
                            .to_string(),
                    },
                },
                Arc::new({
                    let mut c = ToolContext::new(root.clone(), root.clone());
                    c.approval_policy = ApprovalPolicy::Never;
                    c.verification_shell_policy = Some(Arc::new(VerificationShellPolicy::new(
                        scratch.path().to_path_buf(),
                    )));
                    c
                }),
            )
            .await;
        assert!(!injected.success);
        assert!(injected.content.contains("Rejected:"));
        assert!(!root.join("pwned.txt").exists());

        // Custom shell override is forbidden under VerificationShellPolicy
        let custom_shell = router
            .dispatch(
                ToolCall {
                    call_id: "v4".into(),
                    name: "exec_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({
                            "cmd": "echo ok",
                            "shell": "cmd.exe"
                        })
                        .to_string(),
                    },
                },
                Arc::new({
                    let mut c = ToolContext::new(root.clone(), root.clone());
                    c.approval_policy = ApprovalPolicy::Never;
                    c.verification_shell_policy = Some(Arc::new(VerificationShellPolicy::new(
                        scratch.path().to_path_buf(),
                    )));
                    c
                }),
            )
            .await;
        assert!(!custom_shell.success);
        assert!(custom_shell.content.contains("custom shell override"));
    }

    #[tokio::test]
    async fn cancelling_running_shell_kills_process_tree_promptly() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut ctx = ToolContext::new(root.clone(), root);
        ctx.approval_policy = ApprovalPolicy::Never;
        ctx.cancel_token = cancel.clone();

        let router = Arc::new(ToolRouter::new(build_default_registry(
            ApplyPatchMode::Function,
        )));
        let sleep_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 15"
        } else {
            "sleep 15"
        };

        let started = std::time::Instant::now();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            cancel_bg.cancel();
        });

        let res = router
            .dispatch(
                ToolCall {
                    call_id: "cancel_sleep".into(),
                    name: "shell_command".into(),
                    payload: ToolPayload::Function {
                        arguments: json!({ "command": sleep_cmd, "timeout_ms": 20_000 })
                            .to_string(),
                    },
                },
                Arc::new(ctx),
            )
            .await;
        let elapsed = started.elapsed();
        assert!(!res.success);
        assert!(res.content.contains("aborted"));
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "expected prompt process-tree kill on cancel, took {elapsed:?}"
        );
    }
}
