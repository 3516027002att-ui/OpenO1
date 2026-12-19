use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::FromRef;
use openo1_runtime::OpenO1Runtime;
use openo1_runtime::RuntimeError;
use openo1_runtime::RuntimeResult;
use tokio_util::sync::CancellationToken;

use crate::security::SecurityConfig;

/// Shared immutable handle passed to every Axum handler in `openo1-daemon`.
#[derive(Clone)]
pub struct DaemonState {
    pub runtime: Arc<OpenO1Runtime>,
    pub security: SecurityConfig,
    pub started_at: Instant,
    pub started_at_ms: u64,
    pub shutdown: CancellationToken,
}

impl fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonState")
            .field("security", &self.security)
            .field("started_at_ms", &self.started_at_ms)
            .finish()
    }
}

impl DaemonState {
    pub fn new(
        runtime: Arc<OpenO1Runtime>,
        security: SecurityConfig,
        started_at_ms: u64,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            runtime,
            security,
            started_at: Instant::now(),
            started_at_ms,
            shutdown,
        }
    }

    pub fn uptime_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// HTTP drain precedes runtime shutdown. Only race operations that can be
    /// dropped safely, such as remote probes and supervised Dream requests.
    pub(crate) async fn until_shutdown<T>(
        &self,
        operation: impl Future<Output = RuntimeResult<T>>,
    ) -> RuntimeResult<T> {
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(RuntimeError::shutting_down()),
            result = operation => result,
        }
    }
}

impl FromRef<DaemonState> for SecurityConfig {
    fn from_ref(state: &DaemonState) -> Self {
        state.security.clone()
    }
}
