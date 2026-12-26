//! OpenO1 Local HTTP/1.1 REST + SSE Daemon (`openo1-daemon` / `openo1d`).
//!
//! Provides a thin, frontend-agnostic network shell over [`openo1_runtime::OpenO1Runtime`]:
//! - Single-instance exclusive OS lock (`~/.openo1/daemon.lock`) via `std::fs::File::try_lock()`
//! - Atomic discovery file (`~/.openo1/daemon.json`) with 256-bit random Bearer token
//! - Strict loopback binding (`127.0.0.1`), `Host` validation, `Origin`/CORS allowlist,
//!   constant-time Bearer auth, and bounded singleflight `Idempotency-Key` support
//! - Complete `/v1/*` REST contract, constant-memory streaming `/v1/artifacts`, and zero-gap SSE `/v1/events`
//! - Background Dream scheduler & Windows global `Ctrl+Alt+Esc` emergency-stop hotkey wiring

pub mod error;
mod http_drain;
pub mod lock;
pub mod routes;
pub mod security;
pub mod sse;
pub mod state;

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use openo1_runtime::DEFAULT_EVENT_RING_CAPACITY;
use openo1_runtime::DEFAULT_ZONE1_IDLE_REFRESH_MS;
use openo1_runtime::OpenO1Runtime;
use openo1_runtime::RuntimeConfig;
use openo1_storage::Storage;
#[cfg(windows)]
use openo1_tools::EmergencyStopHotkeyGuard;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use error::ApiError;
pub use error::ApiResult;
pub use error::ErrorBody;
pub use error::ErrorEnvelope;
pub use lock::API_VERSION;
pub use lock::DISCOVERY_FILE_NAME;
pub use lock::DaemonDiscovery;
pub use lock::DaemonLifecycleGuard;
pub use lock::DaemonLock;
pub use lock::DiscoveryFileGuard;
pub use lock::LOCK_FILE_NAME;
pub use lock::default_home_dir;
pub use lock::generate_bearer_token;
pub use lock::now_epoch_ms;
pub use lock::read_discovery;
pub use routes::build_router;
pub use security::SecurityConfig;
pub use state::DaemonState;

const SHUTDOWN_BG_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for starting an embedded or standalone `openo1d` instance.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Data directory hosting `openo1.db`, `artifacts/`, `daemon.lock`, and `daemon.json`.
    pub home_dir: PathBuf,
    /// TCP port on `127.0.0.1` (`0` selects an OS-assigned ephemeral port).
    pub port: u16,
    /// Additional allowlisted CORS `Origin` values beyond loopback & built-in desktop shells.
    pub allow_origins: Vec<String>,
    /// Start the background B1 DreamEngine idle/nightly consolidation loop.
    pub enable_dream_scheduler: bool,
    /// Register the Windows global physical `Ctrl+Alt+Esc` emergency-stop hotkey.
    pub enable_emergency_hotkey: bool,
    /// In-memory ring capacity for ephemeral streaming delta events.
    pub event_ring_capacity: usize,
    /// Idle threshold before Chat Zone-1 memory snapshot refreshes on the next turn.
    pub zone1_idle_refresh_ms: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            home_dir: default_home_dir(),
            port: 0,
            allow_origins: Vec::new(),
            enable_dream_scheduler: true,
            enable_emergency_hotkey: true,
            event_ring_capacity: DEFAULT_EVENT_RING_CAPACITY,
            zone1_idle_refresh_ms: DEFAULT_ZONE1_IDLE_REFRESH_MS,
        }
    }
}

impl DaemonConfig {
    pub fn in_dir(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
            ..Self::default()
        }
    }
}

/// Keep cancellation and task ownership together, including when startup fails
/// or an embedded caller drops the server without awaiting graceful shutdown.
struct BackgroundServices {
    shutdown: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

impl BackgroundServices {
    async fn drain(&mut self) {
        let deadline = tokio::time::Instant::now() + SHUTDOWN_BG_TIMEOUT;
        for task in &mut self.tasks {
            if tokio::time::timeout_at(deadline, &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        self.tasks.clear();
    }
}

impl Drop for BackgroundServices {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Running `openo1d` server instance holding its TCP listener, router, runtime, lock,
/// discovery file guard, background services, and optional Windows emergency-stop hotkey.
pub struct DaemonServer {
    background: BackgroundServices,
    listener: TcpListener,
    router: Router,
    discovery: DaemonDiscovery,
    runtime: Arc<OpenO1Runtime>,
    #[cfg(windows)]
    hotkey_guard: Option<EmergencyStopHotkeyGuard>,
    // Release the single-instance lock after cancellation and hotkey teardown.
    lifecycle: DaemonLifecycleGuard,
}

impl DaemonServer {
    /// Acquires `daemon.lock`, binds strictly to `127.0.0.1:<port>`, initializes storage &
    /// `OpenO1Runtime`, wires background services, and atomically writes `daemon.json`.
    pub async fn start(config: DaemonConfig) -> anyhow::Result<Self> {
        // 1. Single-instance exclusive OS lock (fail fast before touching SQLite or ports).
        let lock = DaemonLock::acquire(&config.home_dir)?;

        // 2. Bind strictly to IPv4 loopback `127.0.0.1`.
        let bind_addr = SocketAddr::from(([127, 0, 0, 1], config.port));
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("failed to bind openo1d on {bind_addr}"))?;
        let local_addr = listener
            .local_addr()
            .context("failed to read bound loopback address")?;
        let bound_port = local_addr.port();
        let base_url = format!("http://127.0.0.1:{bound_port}");

        // 3. Open local sovereign SQLite + ArtifactStore and initialize domain runtime.
        let storage = Storage::open_in_dir(&config.home_dir)
            .with_context(|| format!("failed to open storage in {}", config.home_dir.display()))?;
        // The exclusive daemon lock guarantees no other live session owns these rows.
        storage.chats().purge_temporary_chats().await
            .context("failed to clear interrupted temporary chats")?;
        storage.chats().backfill_chat_titles().await
            .context("failed to fill missing chat titles")?;
        let runtime_cfg = RuntimeConfig {
            home_dir: config.home_dir.clone(),
            event_ring_capacity: config.event_ring_capacity,
            zone1_idle_refresh_ms: config.zone1_idle_refresh_ms,
            daemon_loopback_port: Some(bound_port),
        };
        let runtime = OpenO1Runtime::initialize(storage, runtime_cfg)
            .await
            .context("failed to initialize OpenO1Runtime")?;
        runtime.set_daemon_loopback_port(bound_port);

        // 4. Generate 256-bit Bearer token & construct security middleware state.
        let token = generate_bearer_token();
        let started_at_ms = now_epoch_ms();
        let discovery = DaemonDiscovery {
            pid: std::process::id(),
            base_url,
            token: token.clone(),
            api_version: API_VERSION.to_string(),
            started_at_ms,
        };

        let shutdown = CancellationToken::new();
        let security = SecurityConfig::new(&token, bound_port, config.allow_origins);
        let state = DaemonState::new(
            Arc::clone(&runtime),
            security,
            started_at_ms,
            shutdown.clone(),
        );
        let router = build_router(state);

        // 5. Start background services (Dream B1 idle/nightly loop & Windows Ctrl+Alt+Esc hotkey).
        let tasks = if config.enable_dream_scheduler {
            runtime.spawn_background_services(shutdown.clone())
        } else {
            Vec::new()
        };
        let background = BackgroundServices { shutdown, tasks };

        #[cfg(windows)]
        let hotkey_guard = if config.enable_emergency_hotkey {
            Some(EmergencyStopHotkeyGuard::start(Arc::clone(
                runtime.desktop_lease_manager(),
            )))
        } else {
            None
        };

        // 6. Atomically publish `~/.openo1/daemon.json` only after listener & runtime are ready.
        let discovery_guard = DiscoveryFileGuard::write_atomic(&config.home_dir, &discovery)?;
        let lifecycle = DaemonLifecycleGuard::new(lock, discovery_guard);

        Ok(Self {
            background,
            listener,
            router,
            discovery,
            runtime,
            lifecycle,
            #[cfg(windows)]
            hotkey_guard,
        })
    }

    pub fn discovery(&self) -> &DaemonDiscovery {
        &self.discovery
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn runtime(&self) -> &Arc<OpenO1Runtime> {
        &self.runtime
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.background.shutdown.clone()
    }

    pub fn discovery_path(&self) -> &std::path::Path {
        self.lifecycle.discovery_path()
    }

    /// Serves HTTP/1.1 REST + SSE traffic until `shutdown_signal` completes, then performs
    /// full ordered cleanup (SSE drain -> hotkey unregister -> Dream tasks -> runtime/DB
    /// shutdown -> delete `daemon.json` -> release `daemon.lock`).
    pub async fn serve_until<F>(mut self, shutdown_signal: F) -> anyhow::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let token = self.shutdown_token();
        let graceful = async move {
            tokio::select! {
                _ = shutdown_signal => {
                    token.cancel();
                }
                _ = token.cancelled() => {}
            }
        };

        let listener =
            http_drain::DrainListener::new(self.listener, self.background.shutdown.clone());
        let serve_res = axum::serve(listener, self.router)
            .with_graceful_shutdown(graceful)
            .await
            .context("openo1d HTTP server exited with error");

        // Ensure all SSE streams and background loops are cancelled.
        self.background.shutdown.cancel();

        #[cfg(windows)]
        {
            // Explicitly drop the Win32 global hotkey monitor before runtime teardown.
            drop(self.hotkey_guard.take());
        }

        // Also stop any Dream started directly by an embedded caller.
        self.runtime.dream_engine().cancel();
        self.background.drain().await;

        // Shut down runtime (active Works/Chats, browser tabs, desktop lease, SQLite WAL).
        let shutdown = self.runtime.shutdown().await;

        // Remove `daemon.json` before `self.lifecycle` drops `daemon.lock`.
        self.lifecycle.cleanup_discovery_now();
        drop(self.lifecycle);

        match (serve_res, shutdown) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(err), Ok(())) => Err(err),
            (Ok(()), Err(err)) => Err(err.into()),
            (Err(err), Err(shutdown)) => {
                Err(err.context(format!("runtime shutdown failed: {shutdown}")))
            }
        }
    }
}

/// Convenience helper that starts `openo1d` and serves until `Ctrl-C` (or `SIGTERM` on Unix).
pub async fn run_daemon_until_ctrl_c(config: DaemonConfig) -> anyhow::Result<()> {
    let server = DaemonServer::start(config).await?;
    let info = server.discovery().clone();
    tracing::info!(
        pid = info.pid,
        base_url = %info.base_url,
        api_version = %info.api_version,
        discovery = %server.discovery_path().display(),
        "openo1d listening on loopback"
    );
    eprintln!(
        "[openo1d] listening on {} (pid={}, api={}, discovery={})",
        info.base_url,
        info.pid,
        info.api_version,
        server.discovery_path().display()
    );

    server.serve_until(os_shutdown_signal()).await
}

async fn os_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;

        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        let terminate = async {
            if let Ok(mut sig) = signal(SignalKind::terminate()) {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persistent_approval_audit_failure_reaches_caller_after_daemon_cleanup()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let mut config = DaemonConfig::in_dir(home.path());
        config.enable_emergency_hotkey = false;
        config.enable_dream_scheduler = false;
        let server = DaemonServer::start(config).await?;
        let discovery = server.discovery_path().to_owned();
        let storage = server.runtime().storage().clone();
        storage
            .db()
            .write(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER refuse_approved BEFORE UPDATE ON approvals
                 WHEN NEW.status='approved' BEGIN SELECT RAISE(IGNORE); END;",
                )?;
                Ok(())
            })
            .await?;
        let broker = server.runtime().approval_broker();
        let pending = broker.register_scoped(
            "scope",
            openo1_tools::ApprovalRequest {
                call_id: "call".into(),
                tool_name: "read_file".into(),
                reason: "test".into(),
                summary: "test".into(),
            },
        );
        let id = pending.approval_id;
        storage
            .works()
            .upsert_pending_approval(broker.get_pending(&id).unwrap())
            .await?;
        let decision = openo1_protocol::ReviewDecision::Approved;
        server
            .runtime()
            .resolve_approval(&id, decision, Some("desktop".into()))
            .await?;
        assert_eq!(pending.receiver.await?, decision);
        let err = tokio::time::timeout(Duration::from_secs(10), server.serve_until(async {}))
            .await?
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("approval_audit_incomplete pending=1 discarded=0")
        );
        assert!(!discovery.try_exists()?);
        drop(DaemonLock::acquire(home.path())?);
        assert!(matches!(
            storage.db().write(|_| Ok(())).await,
            Err(openo1_storage::StorageError::EngineClosed)
        ));
        let reopened = Storage::open_in_dir(home.path())?;
        let status: String = reopened
            .db()
            .read_interactive(move |conn| {
                Ok(conn.query_row(
                    "SELECT status FROM approvals WHERE approval_id=?1",
                    [id],
                    |row| row.get(0),
                )?)
            })
            .await?;
        assert_eq!(status, "expired");
        reopened.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_an_unserved_daemon_cancels_its_scheduler() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let mut config = DaemonConfig::in_dir(home.path());
        config.enable_emergency_hotkey = false;
        config.enable_dream_scheduler = true;
        let server = DaemonServer::start(config).await?;
        let storage = server.runtime().storage().clone();
        let dream = Arc::downgrade(server.runtime().dream_engine());
        let shutdown = server.shutdown_token();
        let addr = server.local_addr()?;
        let discovery = server.discovery_path().to_owned();
        assert!(discovery.try_exists()?);
        assert!(!server.background.tasks.is_empty());

        drop(server);
        assert!(shutdown.is_cancelled());
        assert!(!discovery.try_exists()?);
        drop(DaemonLock::acquire(home.path())?);
        drop(TcpListener::bind(addr).await?);
        tokio::time::timeout(Duration::from_secs(3), async {
            while dream.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        storage.shutdown().await?;
        drop(storage);
        home.close()?;
        Ok(())
    }
}
