use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use openo1_daemon::DaemonConfig;
use openo1_daemon::default_home_dir;
use openo1_daemon::run_daemon_until_ctrl_c;

#[derive(Debug, Parser)]
#[command(
    name = "openo1d",
    about = "OpenO1 local-first HTTP/1.1 REST + SSE daemon bound strictly to 127.0.0.1"
)]
struct DaemonCli {
    /// Loopback TCP port on 127.0.0.1 (`0` binds an OS-assigned ephemeral port; falls back to OPENO1_DAEMON_PORT).
    #[arg(long)]
    port: Option<u16>,

    /// Data directory for openo1.db, artifacts/, daemon.lock, and daemon.json (falls back to OPENO1_HOME).
    #[arg(long)]
    home: Option<PathBuf>,

    /// Additional CORS Origin(s) permitted beyond loopback and built-in desktop shells.
    #[arg(long = "allow-origin")]
    allow_origins: Vec<String>,

    /// Disable the background DreamEngine idle/nightly consolidation loop.
    #[arg(long)]
    no_dream: bool,

    /// Disable the Windows global physical Ctrl+Alt+Esc emergency-stop hotkey.
    #[arg(long)]
    no_hotkey: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = DaemonCli::parse();
    let port = match args.port {
        Some(p) => p,
        None => match std::env::var("OPENO1_DAEMON_PORT") {
            Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u16>() {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("openo1d error: invalid OPENO1_DAEMON_PORT '{raw}': {err}");
                    return ExitCode::FAILURE;
                }
            },
            _ => 0,
        },
    };
    let config = DaemonConfig {
        home_dir: args.home.unwrap_or_else(default_home_dir),
        port,
        allow_origins: args.allow_origins,
        enable_dream_scheduler: !args.no_dream,
        enable_emergency_hotkey: !args.no_hotkey,
        ..DaemonConfig::default()
    };

    match run_daemon_until_ctrl_c(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("openo1d error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
