mod daemon_client;

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
use openo1_core::ProviderConfig;
use openo1_core::SessionConfig;
use openo1_core::WireApi;
use openo1_heraclitus::BoostRoute;
use openo1_heraclitus::HeraclitusEngineConfig;
use openo1_heraclitus::HeraclitusSession;
use openo1_heraclitus::ModelRouter;
use openo1_heraclitus::WorkExecutionTier;
use openo1_heraclitus::WorkflowRuntime;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::EventMsg;
use openo1_protocol::Op;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::ReviewDecision;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TurnAbortReason;
use openo1_protocol::UserInputItem;
use openo1_protocol::WorkIntent;
use openo1_tools::ApplyPatchMode;
use openo1_tools::build_default_registry;
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliWireApi {
    Responses,
    Chat,
}

impl From<CliWireApi> for WireApi {
    fn from(value: CliWireApi) -> Self {
        match value {
            CliWireApi::Responses => WireApi::Responses,
            CliWireApi::Chat => WireApi::ChatCompletions,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliApproval {
    Never,
    OnRequest,
    OnFailure,
    UnlessTrusted,
}

impl From<CliApproval> for ApprovalPolicy {
    fn from(value: CliApproval) -> Self {
        match value {
            CliApproval::Never => ApprovalPolicy::Never,
            CliApproval::OnRequest => ApprovalPolicy::OnRequest,
            CliApproval::OnFailure => ApprovalPolicy::OnFailure,
            CliApproval::UnlessTrusted => ApprovalPolicy::UnlessTrusted,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSandbox {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl From<CliSandbox> for SandboxPolicy {
    fn from(value: CliSandbox) -> Self {
        match value {
            CliSandbox::ReadOnly => SandboxPolicy::ReadOnly,
            CliSandbox::WorkspaceWrite => SandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access: false,
            },
            CliSandbox::DangerFullAccess => SandboxPolicy::DangerFullAccess,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliProfile {
    Standard,
    Boost,
    Swarm,
    #[value(hide = true, alias = "deep-research", alias = "deep_research")]
    Pro,
}

impl From<CliProfile> for OrchestrationProfileKind {
    fn from(value: CliProfile) -> Self {
        match value {
            CliProfile::Standard => OrchestrationProfileKind::Standard,
            CliProfile::Boost => OrchestrationProfileKind::Boost,
            CliProfile::Swarm => OrchestrationProfileKind::Swarm,
            CliProfile::Pro => OrchestrationProfileKind::Pro,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum CliBoostRoute {
    Solo,
    Implementer,
    Investigator,
    #[value(alias = "math-prover")]
    MathProver,
}

impl From<CliBoostRoute> for BoostRoute {
    fn from(value: CliBoostRoute) -> Self {
        match value {
            CliBoostRoute::Solo => Self::Solo,
            CliBoostRoute::Implementer => Self::Implementer,
            CliBoostRoute::Investigator => Self::Investigator,
            CliBoostRoute::MathProver => Self::MathProver,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "openo1",
    about = "OpenO1 agentic reasoning runtime CLI (Codex loop + Heraclitus/BOOST + local daemon)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Print registered tool names and specifications, then exit.
    #[arg(long)]
    list_tools: bool,

    /// Prompt text to execute in a single turn (supports `/boost <prompt>` prefix).
    #[arg(long, short = 'p')]
    prompt: Option<String>,

    /// Positional prompt text (used if --prompt is not set).
    #[arg(value_name = "PROMPT")]
    positional_prompt: Vec<String>,

    /// Working directory for the session.
    #[arg(long)]
    cwd: Option<PathBuf>,

    /// Orchestration profile. Select swarm for a named team with a shared message board.
    #[arg(long, value_enum, default_value_t = CliProfile::Standard)]
    profile: CliProfile,

    /// Override automatic routing for /boost or --profile boost.
    #[arg(long, value_enum, conflicts_with = "workflow")]
    boost_route: Option<CliBoostRoute>,

    /// Load and validate a workflow definition package from a UTF-8 JSON file.
    #[arg(long, value_name = "JSON_FILE")]
    workflow: Option<PathBuf>,

    /// Wire API format to use.
    #[arg(long, value_enum, default_value_t = CliWireApi::Responses)]
    wire_api: CliWireApi,

    /// Model name (defaults to OPENAI_MODEL or gpt-5.2-codex).
    #[arg(long)]
    model: Option<String>,

    /// OpenAI-compatible API base URL (defaults to OPENAI_BASE_URL or https://api.openai.com/v1).
    #[arg(long)]
    base_url: Option<String>,

    /// Approval policy.
    #[arg(long, value_enum, default_value_t = CliApproval::OnRequest)]
    approval: CliApproval,

    /// Sandbox policy.
    #[arg(long, value_enum, default_value_t = CliSandbox::WorkspaceWrite)]
    sandbox: CliSandbox,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start or inspect the local OpenO1 daemon (`openo1d`).
    Daemon(DaemonArgs),
    /// Import an OpenAI ChatGPT full data export into local OpenO1 storage.
    ImportOpenai(ImportOpenaiArgs),
}

#[derive(Debug, Args)]
struct ImportOpenaiArgs {
    /// Path to the extracted ChatGPT export directory containing `conversations-*.json`.
    #[arg(long, value_name = "DIR")]
    export_dir: PathBuf,

    /// Target OpenO1 data directory (falls back to OPENO1_HOME or ~/.openo1).
    #[arg(long, value_name = "DIR")]
    home: Option<PathBuf>,

    /// Scan and report without writing any files or database rows.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct DaemonArgs {
    #[command(subcommand)]
    action: Option<DaemonAction>,

    /// Loopback TCP port on 127.0.0.1 (`0` binds an ephemeral port; falls back to OPENO1_DAEMON_PORT).
    #[arg(long)]
    port: Option<u16>,

    /// Data directory for openo1.db, artifacts/, daemon.lock, and daemon.json (falls back to OPENO1_HOME).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    /// Additional CORS Origin(s) allowed beyond loopback & built-in desktop shells.
    #[arg(long = "allow-origin")]
    allow_origins: Vec<String>,

    /// Disable the background DreamEngine idle/nightly loop.
    #[arg(long)]
    no_dream: bool,

    /// Disable the Windows global Ctrl+Alt+Esc emergency-stop hotkey.
    #[arg(long)]
    no_hotkey: bool,
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start `openo1d` in the foreground (default when no subcommand is given).
    Start {
        /// Loopback TCP port on 127.0.0.1 (`0` binds an ephemeral port; falls back to OPENO1_DAEMON_PORT).
        #[arg(long)]
        port: Option<u16>,

        /// Additional CORS Origin(s) allowed beyond loopback & built-in desktop shells.
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,

        /// Disable the background DreamEngine idle/nightly loop.
        #[arg(long)]
        no_dream: bool,

        /// Disable the Windows global Ctrl+Alt+Esc emergency-stop hotkey.
        #[arg(long)]
        no_hotkey: bool,
    },
    /// Read `~/.openo1/daemon.json` and check `GET /v1/health`.
    Status {
        /// Output raw JSON combining discovery metadata (token redacted) and `/v1/health`.
        #[arg(long)]
        json: bool,
    },
    /// Query `GET /v1/capabilities` from the running local daemon.
    Capabilities,
    /// Trigger `POST /v1/desktop/emergency-stop` on the running local daemon.
    EmergencyStop {
        /// Optional human-readable reason recorded on the desktop lease state.
        #[arg(long)]
        reason: Option<String>,
    },
}

struct QueuedApproval {
    approval_id: String,
    scope_id: String,
    call_id: String,
    tool_name: String,
    reason: String,
    summary: String,
}

struct ApprovalAnswer {
    approval_id: String,
    call_id: String,
    decision: ReviewDecision,
}

fn parse_prompt_and_profile(
    raw_prompt: String,
    cli_profile: CliProfile,
) -> (OrchestrationProfileKind, String) {
    let trimmed = raw_prompt.trim();
    if let Some(rest) = trimmed.strip_prefix("/boost")
        && rest.starts_with(char::is_whitespace)
    {
        let cleaned = rest.trim();
        if !cleaned.is_empty() {
            return (OrchestrationProfileKind::Boost, cleaned.to_string());
        }
    }
    (cli_profile.into(), raw_prompt)
}

fn load_workflow(path: &Path) -> anyhow::Result<WorkflowRuntime> {
    let json = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read workflow file {} as UTF-8", path.display()))?;
    WorkflowRuntime::from_json(&json)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("invalid workflow definition in {}", path.display()))
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let mut cli = Cli::parse();

    match cli.command.take() {
        Some(Commands::Daemon(daemon_args)) => {
            return match run_daemon_command(daemon_args).await {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("error: {err:#}");
                    ExitCode::FAILURE
                }
            };
        }
        Some(Commands::ImportOpenai(import_args)) => {
            return match run_import_openai_command(import_args).await {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("error: {err:#}");
                    ExitCode::FAILURE
                }
            };
        }
        None => {}
    }

    if cli.list_tools {
        let mode = match cli.wire_api {
            CliWireApi::Responses => ApplyPatchMode::Freeform,
            CliWireApi::Chat => ApplyPatchMode::Function,
        };
        let registry = build_default_registry(mode);
        let specs = registry.specs();
        match serde_json::to_string_pretty(&specs) {
            Ok(json) => {
                println!("{json}");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("failed to serialize tool specs: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let prompt_text = match cli.prompt.take() {
        Some(p) => p,
        None if !cli.positional_prompt.is_empty() => {
            std::mem::take(&mut cli.positional_prompt).join(" ")
        }
        None => {
            eprintln!("error: provide --prompt <TEXT> or pass --list-tools");
            return ExitCode::FAILURE;
        }
    };

    match run_prompt(cli, prompt_text).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_daemon_command(args: DaemonArgs) -> anyhow::Result<ExitCode> {
    let env_port = std::env::var("OPENO1_DAEMON_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok());
    match args.action {
        None => {
            daemon_client::launch_daemon_process(daemon_client::DaemonLaunchOptions {
                home: args.home,
                port: args.port.or(env_port).unwrap_or(0),
                allow_origins: args.allow_origins,
                no_dream: args.no_dream,
                no_hotkey: args.no_hotkey,
            })
            .await
        }
        Some(DaemonAction::Start {
            port,
            allow_origins,
            no_dream,
            no_hotkey,
        }) => {
            daemon_client::launch_daemon_process(daemon_client::DaemonLaunchOptions {
                home: args.home,
                port: port.or(args.port).or(env_port).unwrap_or(0),
                allow_origins: if allow_origins.is_empty() {
                    args.allow_origins
                } else {
                    allow_origins
                },
                no_dream: no_dream || args.no_dream,
                no_hotkey: no_hotkey || args.no_hotkey,
            })
            .await
        }
        Some(DaemonAction::Status { json }) => {
            let home = daemon_client::resolve_home_dir(args.home.as_deref());
            let info = daemon_client::read_discovery_info(&home)?;
            let resp = daemon_client::request_daemon_json(&info, "GET", "/v1/health", None).await?;
            if json {
                let out = serde_json::json!({
                    "discovery": {
                        "pid": info.pid,
                        "base_url": info.base_url,
                        "api_version": info.api_version,
                        "started_at_ms": info.started_at_ms,
                        "path": info.path.display().to_string(),
                    },
                    "http_status": resp.status,
                    "health": resp.body,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "openo1d status: {} (HTTP {})",
                    resp.body
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown"),
                    resp.status
                );
                println!("  pid:         {}", info.pid);
                println!("  base_url:    {}", info.base_url);
                println!("  api_version: {}", info.api_version);
                println!("  discovery:   {}", info.path.display());
                if let Some(uptime_ms) = resp
                    .body
                    .get("uptime_ms")
                    .and_then(serde_json::Value::as_u64)
                {
                    println!("  uptime_ms:   {uptime_ms}");
                }
                if let Some(seq) = resp
                    .body
                    .get("latest_event_seq")
                    .and_then(serde_json::Value::as_u64)
                {
                    println!("  event_seq:   {seq}");
                }
                if let (Some(chats), Some(works), Some(approvals)) = (
                    resp.body
                        .get("active_chats")
                        .and_then(serde_json::Value::as_u64),
                    resp.body
                        .get("active_works")
                        .and_then(serde_json::Value::as_u64),
                    resp.body
                        .get("pending_approvals")
                        .and_then(serde_json::Value::as_u64),
                ) {
                    println!(
                        "  active:      chats={chats} works={works} pending_approvals={approvals}"
                    );
                }
            }
            if (200..300).contains(&resp.status) {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
        Some(DaemonAction::Capabilities) => {
            let home = daemon_client::resolve_home_dir(args.home.as_deref());
            let info = daemon_client::read_discovery_info(&home)?;
            let resp =
                daemon_client::request_daemon_json(&info, "GET", "/v1/capabilities", None).await?;
            println!("{}", serde_json::to_string_pretty(&resp.body)?);
            if (200..300).contains(&resp.status) {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
        Some(DaemonAction::EmergencyStop { reason }) => {
            let home = daemon_client::resolve_home_dir(args.home.as_deref());
            let info = daemon_client::read_discovery_info(&home)?;
            let body = reason.map(|r| serde_json::json!({ "reason": r }));
            let resp = daemon_client::request_daemon_json(
                &info,
                "POST",
                "/v1/desktop/emergency-stop",
                body.as_ref(),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&resp.body)?);
            if (200..300).contains(&resp.status) {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

fn spawn_approval_prompt(item: QueuedApproval) -> oneshot::Receiver<ApprovalAnswer> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let decision =
            prompt_user_approval(&item.scope_id, &item.tool_name, &item.reason, &item.summary);
        let _ = tx.send(ApprovalAnswer {
            approval_id: item.approval_id,
            call_id: item.call_id,
            decision,
        });
    });
    rx
}

async fn run_prompt(cli: Cli, raw_prompt: String) -> anyhow::Result<bool> {
    // Fail even if a /boost prefix or --workflow would otherwise mask the
    // explicit profile. No provider, workspace or session has been opened.
    if matches!(cli.profile, CliProfile::Pro) {
        anyhow::bail!("work_tier_locked: Pro 已锁定。请使用 --profile standard、boost 或 swarm。");
    }
    let (profile, prompt_text) = parse_prompt_and_profile(raw_prompt, cli.profile);
    let mut work_intent = None;
    if matches!(cli.profile, CliProfile::Swarm) {
        if profile == OrchestrationProfileKind::Boost {
            anyhow::bail!("--profile swarm cannot be combined with a /boost prompt");
        }
        if cli.workflow.is_some() {
            anyhow::bail!("--profile swarm cannot be combined with --workflow");
        }
        match WorkIntent::parse(&prompt_text) {
            Some((WorkIntent::Plan, _)) => {
                anyhow::bail!("--profile swarm cannot be combined with read-only /plan");
            }
            Some((WorkIntent::Goal, "")) => anyhow::bail!("/goal requires a task description"),
            Some((WorkIntent::Goal, _)) => work_intent = Some(WorkIntent::Goal),
            None => {}
        }
    }
    if cli.boost_route.is_some() && profile != OrchestrationProfileKind::Boost {
        anyhow::bail!("--boost-route requires --profile boost or a /boost prompt");
    }

    // Validate a requested workflow before requiring provider credentials or starting a session.
    let workflow = cli.workflow.as_deref().map(load_workflow).transpose()?;

    let api_key = std::env::var("OPENAI_API_KEY")
        .context("OPENAI_API_KEY environment variable is required to run a turn")?;
    let base_url = cli
        .base_url
        .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
        .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
    let model = cli
        .model
        .or_else(|| std::env::var("OPENAI_MODEL").ok())
        .unwrap_or_else(|| "gpt-5.2-codex".to_string());

    let cwd = match cli.cwd {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    let router = std::sync::Arc::new(
        ModelRouter::from_provider(ProviderConfig::new(
            base_url,
            api_key,
            model.clone(),
            cli.wire_api.into(),
        ))?
        .apply_env_overrides(),
    );

    let mut config = SessionConfig::new(cwd.clone(), model);
    config.approval_policy = cli.approval.into();
    config.sandbox_policy = cli.sandbox.into();

    let mut engine = HeraclitusEngineConfig::new(config.cwd.clone(), config.workspace_root.clone());
    engine.work_intent = work_intent;
    engine.workflow = workflow.map(Arc::new);
    if engine.workflow.is_none() {
        engine.execution_tier = match profile {
            OrchestrationProfileKind::Standard | OrchestrationProfileKind::Workflow => {
                WorkExecutionTier::Standard
            }
            OrchestrationProfileKind::Boost => WorkExecutionTier::Boost,
            OrchestrationProfileKind::Swarm => WorkExecutionTier::Swarm,
            OrchestrationProfileKind::Pro => WorkExecutionTier::Pro,
        };
        engine.boost_input.route = cli.boost_route.map(Into::into);
    }
    let mut handle = HeraclitusSession::spawn_with_router(config, router, Some(engine));
    let initial_op = match profile {
        OrchestrationProfileKind::Standard => Op::UserTurn {
            items: vec![UserInputItem::text(prompt_text)],
            cwd,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        },
        OrchestrationProfileKind::Boost
        | OrchestrationProfileKind::Swarm
        | OrchestrationProfileKind::Workflow
        | OrchestrationProfileKind::Pro => Op::BoostTurn {
            items: vec![UserInputItem::text(prompt_text)],
            cwd,
            profile,
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        },
    };
    handle.submit(initial_op)?;

    let mut streamed_any_delta = false;
    let mut ok = true;
    let mut approval_queue: VecDeque<QueuedApproval> = VecDeque::new();
    let mut active_approval: Option<oneshot::Receiver<ApprovalAnswer>> = None;

    loop {
        tokio::select! {
            biased;
            ctrl_c_res = tokio::signal::ctrl_c() => {
                if ctrl_c_res.is_ok() {
                    eprintln!("\n[interrupt] Ctrl-C received, interrupting active run...");
                    approval_queue.clear();
                    let _ = handle.submit(Op::Interrupt);
                }
            }
            Some(answer_res) = async {
                match &mut active_approval {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if active_approval.is_some() => {
                active_approval = None;
                if let Ok(answer) = answer_res {
                    let _ = handle.submit(Op::ExecApproval {
                        approval_id: answer.approval_id,
                        call_id: answer.call_id,
                        decision: answer.decision,
                    });
                }
                if let Some(next_item) = approval_queue.pop_front() {
                    active_approval = Some(spawn_approval_prompt(next_item));
                }
            }
            maybe_evt = handle.next_event() => {
                let Some(evt) = maybe_evt else {
                    break;
                };
                match evt.msg {
                    EventMsg::AgentMessageDelta { delta } => {
                        print!("{delta}");
                        let _ = std::io::stdout().flush();
                        streamed_any_delta = true;
                    }
                    EventMsg::AgentMessage { message, role } => {
                        if streamed_any_delta {
                            println!();
                            streamed_any_delta = false;
                        }
                        if role == Some(openo1_protocol::TimelineTextRole::Milestone) {
                            println!("[milestone] {message}");
                        } else {
                            println!("{message}");
                        }
                    }
                    EventMsg::ToolCallBegin {
                        tool_name,
                        arguments_preview,
                        ..
                    } => {
                        if streamed_any_delta {
                            println!();
                            streamed_any_delta = false;
                        }
                        eprintln!("[tool:begin] {tool_name} {arguments_preview}");
                    }
                    EventMsg::ToolCallEnd {
                        tool_name,
                        success,
                        duration_ms,
                        ..
                    } => {
                        eprintln!("[tool:end] {tool_name} success={success} ({duration_ms}ms)");
                    }
                    EventMsg::ApprovalRequested {
                        approval_id,
                        scope_id,
                        call_id,
                        tool_name,
                        reason,
                        summary,
                    } => {
                        let queued = QueuedApproval {
                            approval_id,
                            scope_id,
                            call_id,
                            tool_name,
                            reason,
                            summary,
                        };
                        if active_approval.is_none() {
                            active_approval = Some(spawn_approval_prompt(queued));
                        } else {
                            approval_queue.push_back(queued);
                        }
                    }
                    EventMsg::OrchestrationPhaseChanged {
                        from_phase,
                        to_phase,
                        reason,
                        ..
                    } => {
                        eprintln!("[phase] {from_phase} -> {to_phase}: {reason}");
                    }
                    EventMsg::BoostProgress {
                        route, reason, round, repair_reason, gaps, stagnant_rounds, ..
                    } => {
                        eprintln!("[boost:{route}] round={round} stagnant={stagnant_rounds} {reason}");
                        if let Some(why) = repair_reason {
                            eprintln!("[boost:review] {why}");
                        }
                        for gap in gaps {
                            eprintln!("[boost:gap] {gap}");
                        }
                    }
                    EventMsg::WorkerLifecycle {
                        worker_id,
                        archetype,
                        status,
                        phase,
                        summary,
                        ..
                    } => {
                        let extra = summary.map(|s| format!(" ({s})")).unwrap_or_default();
                        eprintln!("[worker:{worker_id}] {archetype} status={status} phase={phase}{extra}");
                    }
                    EventMsg::GateEvaluated {
                        gate_name,
                        passed,
                        score_bps,
                        reason,
                        ..
                    } => {
                        eprintln!("[gate:{gate_name}] passed={passed} score_bps={score_bps} {reason}");
                    }
                    EventMsg::VerificationRecorded {
                        route_id,
                        verifier_id,
                        passed,
                        score_bps,
                        workspace_remained_clean,
                        summary,
                        ..
                    } => {
                        eprintln!(
                            "[verify:{route_id}] verifier={verifier_id} passed={passed} score_bps={score_bps} clean={workspace_remained_clean} {summary}"
                        );
                    }
                    EventMsg::Warning { message } => eprintln!("[warn] {message}"),
                    EventMsg::Error { message } => {
                        eprintln!("[error] {message}");
                        ok = false;
                    }
                    EventMsg::TurnAborted { reason, .. } => {
                        if reason != TurnAbortReason::Interrupted {
                            ok = false;
                        }
                        eprintln!("[aborted] {reason:?}");
                        break;
                    }
                    EventMsg::TurnComplete { usage, .. } => {
                        eprintln!(
                            "[done] tokens: input={} output={} total={}",
                            usage.input_tokens, usage.output_tokens, usage.total_tokens
                        );
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    approval_queue.clear();
    let had_pending_stdin_approval = active_approval.take().is_some();
    handle.shutdown().await?;
    if had_pending_stdin_approval {
        // Avoid hanging Tokio runtime shutdown on a `spawn_blocking` thread blocked in `stdin::read_line`.
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::process::exit(if ok { 0 } else { 130 });
    }
    Ok(ok)
}

fn prompt_user_approval(
    scope_id: &str,
    tool_name: &str,
    reason: &str,
    summary: &str,
) -> ReviewDecision {
    if !std::io::stdin().is_terminal() {
        eprintln!("[approval:{scope_id}] non-interactive stdin, denying {tool_name}: {summary}");
        return ReviewDecision::Denied;
    }

    eprint!(
        "[approval required:{scope_id}] {tool_name}: {summary}\n  reason: {reason}\n  Allow? [y=yes / s=session / n=no / a=abort]: "
    );
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return ReviewDecision::Denied;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ReviewDecision::Approved,
        "s" | "session" => ReviewDecision::ApprovedForSession,
        "a" | "abort" => ReviewDecision::Abort,
        _ => ReviewDecision::Denied,
    }
}

async fn run_import_openai_command(args: ImportOpenaiArgs) -> anyhow::Result<ExitCode> {
    let home_dir = args
        .home
        .unwrap_or_else(openo1_storage::StorageConfig::default_home_dir);
    let storage = openo1_storage::Storage::open_in_dir(&home_dir)
        .with_context(|| format!("failed opening OpenO1 storage at {}", home_dir.display()))?;
    let opts = openo1_storage::OpenAiImportOptions {
        export_dir: args.export_dir,
        dry_run: args.dry_run,
        summary_dir: Some(home_dir.join("imports")),
    };
    let report = openo1_storage::import_openai_export(&storage, &opts).await?;
    storage.shutdown().await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_argument_is_optional_and_preserves_the_path() {
        let plain = Cli::try_parse_from(["openo1", "--prompt", "hello"]).unwrap();
        assert!(plain.workflow.is_none());

        let explicit = Cli::try_parse_from([
            "openo1",
            "--workflow",
            "definitions/my workflow.json",
            "--prompt",
            "hello",
        ])
        .unwrap();
        assert_eq!(
            explicit.workflow.as_deref(),
            Some(Path::new("definitions/my workflow.json"))
        );
    }

    #[test]
    fn parse_boost_prefix_overrides_standard_profile() {
        let (profile, text) = parse_prompt_and_profile(
            "/boost refactor parser safely".to_string(),
            CliProfile::Standard,
        );
        assert_eq!(profile, OrchestrationProfileKind::Boost);
        assert_eq!(text, "refactor parser safely");

        let (profile2, text2) =
            parse_prompt_and_profile("plain prompt".to_string(), CliProfile::Pro);
        assert_eq!(profile2, OrchestrationProfileKind::Pro);
        assert_eq!(text2, "plain prompt");

        // Must require whitespace boundary so `/boosted ...` is NOT misparsed as `/boost`
        let (profile3, text3) = parse_prompt_and_profile(
            "/boosted performance query".to_string(),
            CliProfile::Standard,
        );
        assert_eq!(profile3, OrchestrationProfileKind::Standard);
        assert_eq!(text3, "/boosted performance query");
    }

    #[test]
    fn daemon_subcommand_parses_without_breaking_standalone_prompts() {
        let pos = Cli::try_parse_from(["openo1", "explain", "ownership"]).unwrap();
        assert!(pos.command.is_none());
        assert_eq!(pos.positional_prompt, vec!["explain", "ownership"]);

        let run =
            Cli::try_parse_from(["openo1", "daemon", "--port", "18765", "--no-dream"]).unwrap();
        match run.command {
            Some(Commands::Daemon(d)) => {
                assert!(d.action.is_none());
                assert_eq!(d.port, Some(18765));
                assert!(d.no_dream);
            }
            _ => panic!("expected daemon command"),
        }

        let status = Cli::try_parse_from([
            "openo1",
            "daemon",
            "status",
            "--home",
            "C:\\temp\\openo1",
            "--json",
        ])
        .unwrap();
        match status.command {
            Some(Commands::Daemon(d)) => {
                assert_eq!(d.home.as_deref(), Some(Path::new("C:\\temp\\openo1")));
                assert!(matches!(
                    d.action,
                    Some(DaemonAction::Status { json: true })
                ));
            }
            _ => panic!("expected daemon status subcommand"),
        }
    }
}
