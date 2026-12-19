use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::bail;
use openo1_storage::Sha256;
use openo1_storage::StorageConfig;
use openo1_storage::atomic_write_bytes;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

pub const API_VERSION: &str = "v1";
pub const LOCK_FILE_NAME: &str = "daemon.lock";
pub const DISCOVERY_FILE_NAME: &str = "daemon.json";

/// Resolves the OpenO1 data directory (`<OPENO1_HOME>` or `~/.openo1`).
pub fn default_home_dir() -> PathBuf {
    StorageConfig::default_home_dir()
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Generates a 256-bit cryptographically random Bearer token (`o1d_<64 lowercase hex>`).
///
/// Combines three independent OS-CSPRNG UUIDv4 values (366 bits of entropy) through SHA-256
/// to yield a uniform 256-bit secret with zero predictable version/variant bit positions.
pub fn generate_bearer_token() -> String {
    let mut hasher = Sha256::new();
    for _ in 0..3 {
        hasher.update(Uuid::new_v4().as_bytes());
    }
    format!("o1d_{}", hasher.finalize_hex())
}

/// Discovery metadata atomically persisted to `~/.openo1/daemon.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDiscovery {
    pub pid: u32,
    pub base_url: String,
    pub token: String,
    pub api_version: String,
    pub started_at_ms: u64,
}

impl fmt::Debug for DaemonDiscovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonDiscovery")
            .field("pid", &self.pid)
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("api_version", &self.api_version)
            .field("started_at_ms", &self.started_at_ms)
            .finish()
    }
}

/// Reads and parses `<home_dir>/daemon.json`.
pub fn read_discovery(home_dir: &Path) -> anyhow::Result<DaemonDiscovery> {
    let path = home_dir.join(DISCOVERY_FILE_NAME);
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read daemon discovery file {}", path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse daemon discovery file {}", path.display()))
}

/// Holds the exclusive OS file lock on `~/.openo1/daemon.lock`.
///
/// Released automatically by the OS when dropped or when the process exits/crashes.
pub struct DaemonLock {
    path: PathBuf,
    _file: File,
}

impl fmt::Debug for DaemonLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonLock")
            .field("path", &self.path)
            .finish()
    }
}

impl DaemonLock {
    /// Acquires a non-blocking exclusive OS lock on `<home_dir>/daemon.lock`.
    /// Fails fast with diagnostic details if another `openo1d` process already owns the lock.
    pub fn acquire(home_dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(home_dir).with_context(|| {
            format!(
                "failed to create OpenO1 home directory {}",
                home_dir.display()
            )
        })?;
        let lock_path = home_dir.join(LOCK_FILE_NAME);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;

        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                if let Ok(existing) = read_discovery(home_dir) {
                    bail!(
                        "another openo1d instance is already running (pid={}, base_url={}, lock={})",
                        existing.pid,
                        existing.base_url,
                        lock_path.display()
                    );
                }
                bail!(
                    "another openo1d instance is already running (exclusive lock held on {})",
                    lock_path.display()
                );
            }
            Err(TryLockError::Error(err)) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to acquire exclusive lock on {}",
                        lock_path.display()
                    )
                });
            }
        }

        // Best-effort diagnostic PID stamp inside the lock file.
        let pid_line = format!("{}\n", std::process::id());
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.write_all(pid_line.as_bytes());
        let _ = file.flush();

        Ok(Self {
            path: lock_path,
            _file: file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// RAII guard for `<home_dir>/daemon.json`.
///
/// Removes `daemon.json` cleanly when dropped. Paired inside `DaemonLifecycleGuard` BEFORE
/// `DaemonLock` so Rust's deterministic field drop order guarantees `daemon.json` is deleted
/// while this process STILL holds the exclusive `daemon.lock`.
pub struct DiscoveryFileGuard {
    path: PathBuf,
    active: bool,
}

impl DiscoveryFileGuard {
    /// Atomically writes `discovery` to `<home_dir>/daemon.json`.
    pub fn write_atomic(home_dir: &Path, discovery: &DaemonDiscovery) -> anyhow::Result<Self> {
        let path = home_dir.join(DISCOVERY_FILE_NAME);
        let bytes =
            serde_json::to_vec_pretty(discovery).context("failed to serialize daemon.json")?;
        atomic_write_bytes(&path, &bytes)
            .with_context(|| format!("failed to atomically write {}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }

        Ok(Self { path, active: true })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn remove_now(&mut self) {
        if self.active {
            self.active = false;
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for DiscoveryFileGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

/// Combined RAII lifecycle guard guaranteeing strict drop order:
/// 1. `discovery` (`daemon.json` deleted first)
/// 2. `lock` (`daemon.lock` OS lock released second)
pub struct DaemonLifecycleGuard {
    discovery: DiscoveryFileGuard,
    lock: DaemonLock,
}

impl DaemonLifecycleGuard {
    pub fn new(lock: DaemonLock, discovery: DiscoveryFileGuard) -> Self {
        Self { discovery, lock }
    }

    pub fn discovery_path(&self) -> &Path {
        self.discovery.path()
    }

    pub fn lock_path(&self) -> &Path {
        self.lock.path()
    }

    pub fn cleanup_discovery_now(&mut self) {
        self.discovery.remove_now();
    }
}
