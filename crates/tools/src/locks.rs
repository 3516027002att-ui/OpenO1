use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use openo1_apply_patch::normalize_lexical;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const WEAK_POOL_SWEEP_INTERVAL: u64 = 64;

/// Legacy 4-state mutation domain preserved for backward compatibility with
/// existing `ToolHandler::mutation_domain` and `ToolAccessPolicy::check_access`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationDomain {
    InternalStateOnly,
    ReadOnly(Vec<PathBuf>),
    WorkspacePaths(Vec<PathBuf>),
    WorkspaceGlobal,
}

/// 10-state orthogonal concurrency domain eliminating false serialization across
/// single-worker batches, multi-worker Boost worktrees, and multi-Work + Chat.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConcurrencyDomain {
    /// Lock-free pure internal state update (e.g., `update_plan`, host control signals).
    InternalStateOnly,
    /// Local SQLite WAL read pool (e.g., `memory_recall`) with reserved Chat interactive fast slots.
    LocalStoreRead,
    /// Read-only network request: global cap + per-host cap + URL Singleflight + short TTL cache.
    /// Never acquires any workspace lock.
    NetworkReadOnly {
        host: String,
        dedup_key: Option<String>,
    },
    /// Mutating network request (POST/PUT/DELETE/upload): per-host low concurrency semaphore.
    /// Never acquires any workspace lock.
    NetworkMutating { host: String },
    /// Shared workspace read partitioned by canonicalized `effective_workdir`.
    WorkspaceRead {
        workdir: PathBuf,
        paths: Vec<PathBuf>,
    },
    /// Disjoint-path workspace write partitioned by canonicalized `effective_workdir`.
    /// Paths are lexicographically sorted and deduplicated before locking to prevent deadlocks.
    WorkspaceWritePaths {
        workdir: PathBuf,
        paths: Vec<PathBuf>,
    },
    /// Exclusive workspace-wide operation (e.g., mutating shell, cargo build/test, MergeGate)
    /// scoped ONLY to its canonicalized `effective_workdir` partition.
    WorkspaceGlobal { workdir: PathBuf },
    /// Controllable browser tab access: global `max_tabs` semaphore + per-tab mutex (cross-tab parallel).
    BrowserTab { session_id: String, tab_id: String },
    /// Shared physical desktop screen/UI inspection (`desktop_rw.read()`).
    DesktopScreenRead,
    /// Machine-wide exclusive physical mouse/keyboard input (`desktop_rw.write()`).
    /// Never blocks web, workspace, or browser operations.
    DesktopInputExclusive,
}

impl ConcurrencyDomain {
    pub fn from_legacy(domain: MutationDomain, effective_workdir: PathBuf) -> Self {
        match domain {
            MutationDomain::InternalStateOnly => Self::InternalStateOnly,
            MutationDomain::ReadOnly(paths) => Self::WorkspaceRead {
                workdir: effective_workdir,
                paths,
            },
            MutationDomain::WorkspacePaths(mut paths) => {
                sort_and_dedup_paths(&mut paths);
                Self::WorkspaceWritePaths {
                    workdir: effective_workdir,
                    paths,
                }
            }
            MutationDomain::WorkspaceGlobal => Self::WorkspaceGlobal {
                workdir: effective_workdir,
            },
        }
    }

    pub fn to_legacy_mutation_domain(&self, is_mutating: bool) -> MutationDomain {
        match self {
            Self::InternalStateOnly => MutationDomain::InternalStateOnly,
            Self::LocalStoreRead | Self::NetworkReadOnly { .. } | Self::DesktopScreenRead => {
                MutationDomain::ReadOnly(Vec::new())
            }
            Self::WorkspaceRead { paths, .. } => MutationDomain::ReadOnly(paths.clone()),
            Self::WorkspaceWritePaths { paths, .. } => {
                MutationDomain::WorkspacePaths(paths.clone())
            }
            Self::WorkspaceGlobal { .. }
            | Self::NetworkMutating { .. }
            | Self::DesktopInputExclusive => MutationDomain::WorkspaceGlobal,
            Self::BrowserTab { .. } => {
                if is_mutating {
                    MutationDomain::WorkspaceGlobal
                } else {
                    MutationDomain::ReadOnly(Vec::new())
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResourcePriority {
    #[default]
    Background,
    /// Reserved interactive priority lane for Chat responsiveness under heavy Boost load.
    Interactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCoordinatorConfig {
    /// Total read-only network permits (shared + chat reserved). Default: 24.
    pub network_read_global_limit: usize,
    /// Subset of `network_read_global_limit` exclusively reserved for interactive Chat fast slots. Default: 4.
    pub network_read_chat_reserved: usize,
    /// Per-host read-only network concurrency cap. Default: 4.
    pub network_read_per_host_limit: usize,
    /// Per-host mutating network concurrency cap. Default: 2.
    pub network_mutating_per_host_limit: usize,
    /// Total WAL local store read permits (shared + chat reserved). Default: 16.
    pub local_store_read_global_limit: usize,
    /// Subset of `local_store_read_global_limit` reserved for Chat interactive `memory_recall`. Default: 4.
    pub local_store_read_chat_reserved: usize,
    /// Global maximum concurrent browser tab slots. Default: 6.
    pub browser_max_tabs: usize,
    /// Short TTL in milliseconds for URL singleflight response cache. Default: 30_000 ms.
    pub network_cache_ttl_ms: u64,
    /// Maximum cached entries in the URL singleflight cache. Default: 256.
    pub network_cache_max_entries: usize,
    /// Maximum byte size per cached network entry. Default: 2 MiB.
    pub network_cache_max_item_bytes: usize,
}

impl Default for ResourceCoordinatorConfig {
    fn default() -> Self {
        Self {
            network_read_global_limit: 24,
            network_read_chat_reserved: 4,
            network_read_per_host_limit: 4,
            network_mutating_per_host_limit: 2,
            local_store_read_global_limit: 16,
            local_store_read_chat_reserved: 4,
            browser_max_tabs: 6,
            network_cache_ttl_ms: 30_000,
            network_cache_max_entries: 256,
            network_cache_max_item_bytes: 2 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCoordinatorStats {
    pub active_workdir_partitions: usize,
    pub active_network_read_hosts: usize,
    pub active_network_mutating_hosts: usize,
    pub active_browser_tabs: usize,
    pub network_read_global_limit: usize,
    pub network_read_chat_reserved: usize,
    pub network_read_per_host_limit: usize,
    pub browser_max_tabs: usize,
    pub singleflight_cached_entries: usize,
    pub singleflight_in_flight: usize,
}

/// Generic lazy-sweeping `HashMap<String, Weak<V>>` preventing unbounded memory growth
/// in long-running daemons while guaranteeing active contenders share the exact same `Arc<V>`.
struct WeakPool<V> {
    map: StdMutex<HashMap<String, Weak<V>>>,
    misses: AtomicU64,
}

impl<V> Default for WeakPool<V> {
    fn default() -> Self {
        Self {
            map: StdMutex::new(HashMap::new()),
            misses: AtomicU64::new(0),
        }
    }
}

impl<V> WeakPool<V> {
    fn get_or_init(&self, key: &str, init: impl FnOnce() -> V) -> Arc<V> {
        let mut guard = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let arc = Arc::new(init());
        guard.insert(key.to_owned(), Arc::downgrade(&arc));
        let count = self.misses.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(WEAK_POOL_SWEEP_INTERVAL)
            || (guard.len() > 256 && count.is_multiple_of(32))
        {
            Self::prune_locked(&mut guard);
        }
        arc
    }

    fn sweep_dead(&self) -> usize {
        let mut guard = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.len();
        Self::prune_locked(&mut guard);
        before.saturating_sub(guard.len())
    }

    fn live_count(&self) -> usize {
        let guard = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.values().filter(|w| w.strong_count() > 0).count()
    }

    fn prune_locked(map: &mut HashMap<String, Weak<V>>) {
        map.retain(|_, weak| weak.strong_count() > 0);
        if map.capacity() > map.len().saturating_mul(4).saturating_add(64) {
            map.shrink_to_fit();
        }
    }
}

struct WorkdirLockTable {
    global_rw: Arc<RwLock<()>>,
    path_locks: WeakPool<RwLock<()>>,
}

impl WorkdirLockTable {
    fn new() -> Self {
        Self {
            global_rw: Arc::new(RwLock::new(())),
            path_locks: WeakPool::default(),
        }
    }
}

/// Dual-lane semaphore guaranteeing interactive Chat requests are never starved
/// by background Boost workers while allowing Chat to spill into shared capacity.
struct PrioritySemaphore {
    shared: Arc<Semaphore>,
    chat_reserved: Arc<Semaphore>,
}

impl PrioritySemaphore {
    fn new(total: usize, reserved: usize) -> Self {
        let total = total.max(1);
        let reserved = reserved.min(total.saturating_sub(1));
        let shared = (total - reserved).max(1);
        Self {
            shared: Arc::new(Semaphore::new(shared)),
            chat_reserved: Arc::new(Semaphore::new(reserved)),
        }
    }

    async fn acquire(&self, priority: ResourcePriority) -> OwnedSemaphorePermit {
        match priority {
            ResourcePriority::Background => Arc::clone(&self.shared)
                .acquire_owned()
                .await
                .expect("resource semaphore is never closed"),
            ResourcePriority::Interactive => {
                if let Ok(permit) = Arc::clone(&self.chat_reserved).try_acquire_owned() {
                    return permit;
                }
                if let Ok(permit) = Arc::clone(&self.shared).try_acquire_owned() {
                    return permit;
                }
                tokio::select! {
                    biased;
                    p = Arc::clone(&self.chat_reserved).acquire_owned() => {
                        p.expect("chat reserved semaphore is never closed")
                    }
                    p = Arc::clone(&self.shared).acquire_owned() => {
                        p.expect("shared semaphore is never closed")
                    }
                }
            }
        }
    }
}

/// Cached read-only network payload shared by URL Singleflight and short TTL cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedNetworkResponse {
    pub url: String,
    pub final_url: String,
    #[serde(default)]
    pub resolved_addrs: Vec<SocketAddr>,
    pub status_code: u16,
    pub content_type: String,
    pub title: Option<String>,
    pub extracted_text: String,
    pub raw_bytes_len: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    pub content_sha256: String,
    pub fetched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_artifact_id: Option<String>,
}

impl CachedNetworkResponse {
    pub fn approx_bytes(&self) -> usize {
        self.url.len()
            + self.final_url.len()
            + self.resolved_addrs.len() * std::mem::size_of::<SocketAddr>()
            + self.content_type.len()
            + self.title.as_ref().map_or(0, String::len)
            + self.extracted_text.len()
            + self.content_sha256.len()
            + self.fetched_artifact_id.as_ref().map_or(0, String::len)
            + 64
    }
}

enum FlightState<V> {
    InFlight,
    Ready(Arc<V>),
    Failed(String),
    LeaderCancelled,
}

impl<V> Clone for FlightState<V> {
    fn clone(&self) -> Self {
        match self {
            Self::InFlight => Self::InFlight,
            Self::Ready(v) => Self::Ready(Arc::clone(v)),
            Self::Failed(e) => Self::Failed(e.clone()),
            Self::LeaderCancelled => Self::LeaderCancelled,
        }
    }
}

struct CacheEntry<V> {
    value: Arc<V>,
    expires_at: Instant,
    generation: u64,
}

struct SingleflightInner<V> {
    in_flight: HashMap<String, watch::Receiver<FlightState<V>>>,
    cache: HashMap<String, CacheEntry<V>>,
    insertion_order: VecDeque<(String, u64)>,
    next_generation: u64,
}

/// Cancellation-safe, leader-failover-safe URL Singleflight deduplicator with bounded TTL cache.
pub struct SingleflightCache<V> {
    inner: Arc<StdMutex<SingleflightInner<V>>>,
    ttl: Duration,
    max_entries: usize,
    max_item_bytes: usize,
}

enum FlightAction<V> {
    Hit(Arc<V>),
    Follow(watch::Receiver<FlightState<V>>),
    Lead(watch::Sender<FlightState<V>>),
}

impl<V: Send + Sync + 'static> SingleflightCache<V> {
    pub fn new(ttl: Duration, max_entries: usize, max_item_bytes: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(SingleflightInner {
                in_flight: HashMap::new(),
                cache: HashMap::new(),
                insertion_order: VecDeque::new(),
                next_generation: 1,
            })),
            ttl,
            max_entries: max_entries.max(1),
            max_item_bytes,
        }
    }

    pub fn stats(&self) -> (usize, usize) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.cache.len(), guard.in_flight.len())
    }

    fn start_or_follow(guard: &mut SingleflightInner<V>, key: &str) -> FlightAction<V> {
        if let Some(rx) = guard.in_flight.get(key) {
            return FlightAction::Follow(rx.clone());
        }
        let (tx, rx) = watch::channel(FlightState::InFlight);
        guard.in_flight.insert(key.to_owned(), rx);
        FlightAction::Lead(tx)
    }

    /// Executes `loader` once per concurrent key; concurrent callers share the in-flight
    /// result. If the leader is cancelled before finishing, waiting followers re-elect a leader.
    pub async fn get_or_load<F, Fut, S>(
        &self,
        key: &str,
        cancel: &CancellationToken,
        size_fn: S,
        mut loader: F,
    ) -> Result<(Arc<V>, bool), String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<V, String>>,
        S: Fn(&V) -> usize,
    {
        loop {
            if cancel.is_cancelled() {
                return Err("request cancelled".to_string());
            }

            let action = {
                let mut guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = Instant::now();

                if let Some(entry) = guard.cache.get(key) {
                    if now < entry.expires_at {
                        FlightAction::Hit(Arc::clone(&entry.value))
                    } else {
                        guard.cache.remove(key);
                        Self::start_or_follow(&mut guard, key)
                    }
                } else {
                    Self::start_or_follow(&mut guard, key)
                }
            };

            match action {
                FlightAction::Hit(val) => return Ok((val, true)),
                FlightAction::Follow(mut rx) => {
                    let state = loop {
                        let current = rx.borrow().clone();
                        match current {
                            FlightState::InFlight => {
                                tokio::select! {
                                    biased;
                                    () = cancel.cancelled() => {
                                        return Err("request cancelled while awaiting singleflight".to_string());
                                    }
                                    changed = rx.changed() => {
                                        if changed.is_err() {
                                            break FlightState::LeaderCancelled;
                                        }
                                    }
                                }
                            }
                            other => break other,
                        }
                    };
                    match state {
                        FlightState::Ready(val) => return Ok((val, true)),
                        FlightState::Failed(err) => return Err(err),
                        FlightState::LeaderCancelled | FlightState::InFlight => continue,
                    }
                }
                FlightAction::Lead(tx) => {
                    struct LeaderCleanup<V> {
                        inner: Arc<StdMutex<SingleflightInner<V>>>,
                        key: String,
                        tx: Option<watch::Sender<FlightState<V>>>,
                        completed: bool,
                    }
                    impl<V> Drop for LeaderCleanup<V> {
                        fn drop(&mut self) {
                            if !self.completed {
                                {
                                    let mut guard = self
                                        .inner
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard.in_flight.remove(&self.key);
                                }
                                if let Some(tx) = self.tx.take() {
                                    let _ = tx.send(FlightState::LeaderCancelled);
                                }
                            }
                        }
                    }

                    let mut cleanup = LeaderCleanup {
                        inner: Arc::clone(&self.inner),
                        key: key.to_owned(),
                        tx: Some(tx),
                        completed: false,
                    };

                    let res = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            // LeaderCleanup::drop removes in_flight and wakes followers to re-elect.
                            return Err("request cancelled".to_string());
                        }
                        r = loader() => r,
                    };

                    match res {
                        Ok(val) => {
                            let item_bytes = size_fn(&val);
                            let arc = Arc::new(val);
                            {
                                let mut guard = self
                                    .inner
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.in_flight.remove(key);
                                if !self.ttl.is_zero() && item_bytes <= self.max_item_bytes {
                                    let now = Instant::now();
                                    // Drain stale generations and expired entries from the front first.
                                    while let Some((front_key, front_gen)) =
                                        guard.insertion_order.front()
                                    {
                                        let remove_front = match guard.cache.get(front_key) {
                                            None => true,
                                            Some(e) if e.generation != *front_gen => true,
                                            Some(e) if now >= e.expires_at => {
                                                let k = front_key.clone();
                                                guard.cache.remove(&k);
                                                true
                                            }
                                            Some(_) => false,
                                        };
                                        if remove_front {
                                            guard.insertion_order.pop_front();
                                        } else {
                                            break;
                                        }
                                    }

                                    // Evict oldest live entries if bounded capacity would be exceeded.
                                    while !guard.cache.contains_key(key)
                                        && guard.cache.len() >= self.max_entries
                                    {
                                        let Some((oldest_key, oldest_gen)) =
                                            guard.insertion_order.pop_front()
                                        else {
                                            break;
                                        };
                                        if guard
                                            .cache
                                            .get(&oldest_key)
                                            .is_some_and(|e| e.generation == oldest_gen)
                                        {
                                            guard.cache.remove(&oldest_key);
                                        }
                                    }

                                    let generation = guard.next_generation;
                                    guard.next_generation = guard.next_generation.wrapping_add(1);
                                    guard
                                        .insertion_order
                                        .push_back((key.to_owned(), generation));
                                    guard.cache.insert(
                                        key.to_owned(),
                                        CacheEntry {
                                            value: Arc::clone(&arc),
                                            expires_at: now + self.ttl,
                                            generation,
                                        },
                                    );

                                    // Keep insertion_order strictly bounded even under heavy expiry churn.
                                    if guard.insertion_order.len()
                                        > self.max_entries.saturating_mul(2)
                                    {
                                        let inner = &mut *guard;
                                        let cache_ref = &inner.cache;
                                        let mut compacted =
                                            VecDeque::with_capacity(cache_ref.len());
                                        for (k, g) in inner.insertion_order.drain(..) {
                                            if cache_ref.get(&k).is_some_and(|e| {
                                                e.generation == g && now < e.expires_at
                                            }) {
                                                compacted.push_back((k, g));
                                            }
                                        }
                                        inner.insertion_order = compacted;
                                    }
                                }
                            }
                            cleanup.completed = true;
                            if let Some(tx) = cleanup.tx.take() {
                                let _ = tx.send(FlightState::Ready(Arc::clone(&arc)));
                            }
                            return Ok((arc, false));
                        }
                        Err(err) => {
                            {
                                let mut guard = self
                                    .inner
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.in_flight.remove(key);
                            }
                            cleanup.completed = true;
                            if let Some(tx) = cleanup.tx.take() {
                                let _ = tx.send(FlightState::Failed(err.clone()));
                            }
                            return Err(err);
                        }
                    }
                }
            }
        }
    }
}

/// Owned resource lock/permit guard held across a single tool execution.
pub struct ResourceGuard {
    _workdir_table: Option<Arc<WorkdirLockTable>>,
    _global_read: Option<OwnedRwLockReadGuard<()>>,
    _global_write: Option<OwnedRwLockWriteGuard<()>>,
    _path_reads: Vec<OwnedRwLockReadGuard<()>>,
    _path_writes: Vec<OwnedRwLockWriteGuard<()>>,
    _sem_permits: Vec<OwnedSemaphorePermit>,
    _tab_mutex: Option<OwnedMutexGuard<()>>,
    _desktop_read: Option<OwnedRwLockReadGuard<()>>,
    _desktop_write: Option<OwnedRwLockWriteGuard<()>>,
}

impl ResourceGuard {
    fn empty() -> Self {
        Self {
            _workdir_table: None,
            _global_read: None,
            _global_write: None,
            _path_reads: Vec::new(),
            _path_writes: Vec::new(),
            _sem_permits: Vec::new(),
            _tab_mutex: None,
            _desktop_read: None,
            _desktop_write: None,
        }
    }
}

/// Backward-compatible alias for [`ResourceGuard`].
pub type WorkspaceLockGuard = ResourceGuard;

/// Daemon-level 10-state orthogonal concurrency coordinator shared across
/// all Chat sessions, Work runs, and Boost worker worktrees.
pub struct ResourceCoordinator {
    config: ResourceCoordinatorConfig,
    workdir_tables: WeakPool<WorkdirLockTable>,
    local_store_read: PrioritySemaphore,
    network_read_global: PrioritySemaphore,
    network_read_per_host: WeakPool<Semaphore>,
    network_mutating_per_host: WeakPool<Semaphore>,
    browser_tabs_global: Arc<Semaphore>,
    browser_tab_mutexes: WeakPool<tokio::sync::Mutex<()>>,
    desktop_rw: Arc<RwLock<()>>,
    network_singleflight: Arc<SingleflightCache<CachedNetworkResponse>>,
}

impl Default for ResourceCoordinator {
    fn default() -> Self {
        Self::new(ResourceCoordinatorConfig::default())
    }
}

impl ResourceCoordinator {
    pub fn new(config: ResourceCoordinatorConfig) -> Self {
        let local_store_read = PrioritySemaphore::new(
            config.local_store_read_global_limit,
            config.local_store_read_chat_reserved,
        );
        let network_read_global = PrioritySemaphore::new(
            config.network_read_global_limit,
            config.network_read_chat_reserved,
        );
        let browser_tabs_global = Arc::new(Semaphore::new(config.browser_max_tabs.max(1)));
        let network_singleflight = Arc::new(SingleflightCache::new(
            Duration::from_millis(config.network_cache_ttl_ms),
            config.network_cache_max_entries,
            config.network_cache_max_item_bytes,
        ));
        Self {
            config,
            workdir_tables: WeakPool::default(),
            local_store_read,
            network_read_global,
            network_read_per_host: WeakPool::default(),
            network_mutating_per_host: WeakPool::default(),
            browser_tabs_global,
            browser_tab_mutexes: WeakPool::default(),
            desktop_rw: Arc::new(RwLock::new(())),
            network_singleflight,
        }
    }

    pub fn config(&self) -> &ResourceCoordinatorConfig {
        &self.config
    }

    pub fn network_singleflight(&self) -> &Arc<SingleflightCache<CachedNetworkResponse>> {
        &self.network_singleflight
    }

    pub fn sweep_dead_locks(&self) -> usize {
        self.workdir_tables.sweep_dead()
            + self.network_read_per_host.sweep_dead()
            + self.network_mutating_per_host.sweep_dead()
            + self.browser_tab_mutexes.sweep_dead()
    }

    pub fn stats(&self) -> ResourceCoordinatorStats {
        let (cached, in_flight) = self.network_singleflight.stats();
        ResourceCoordinatorStats {
            active_workdir_partitions: self.workdir_tables.live_count(),
            active_network_read_hosts: self.network_read_per_host.live_count(),
            active_network_mutating_hosts: self.network_mutating_per_host.live_count(),
            active_browser_tabs: self.browser_tab_mutexes.live_count(),
            network_read_global_limit: self.config.network_read_global_limit,
            network_read_chat_reserved: self.config.network_read_chat_reserved,
            network_read_per_host_limit: self.config.network_read_per_host_limit,
            browser_max_tabs: self.config.browser_max_tabs,
            singleflight_cached_entries: cached,
            singleflight_in_flight: in_flight,
        }
    }

    fn workdir_table(&self, workdir: &Path) -> Arc<WorkdirLockTable> {
        let key = canonical_workdir_key(workdir);
        self.workdir_tables.get_or_init(&key, WorkdirLockTable::new)
    }

    fn canonical_sorted_keys(paths: &[PathBuf]) -> Vec<String> {
        let mut keys: Vec<String> = paths.iter().map(|p| normalize_lock_key(p)).collect();
        keys.sort();
        keys.dedup();
        keys
    }

    pub async fn acquire(
        &self,
        domain: ConcurrencyDomain,
        priority: ResourcePriority,
    ) -> ResourceGuard {
        match domain {
            ConcurrencyDomain::InternalStateOnly => ResourceGuard::empty(),
            ConcurrencyDomain::LocalStoreRead => {
                let permit = self.local_store_read.acquire(priority).await;
                let mut guard = ResourceGuard::empty();
                guard._sem_permits.push(permit);
                guard
            }
            ConcurrencyDomain::NetworkReadOnly { host, .. } => {
                // Acyclic ordering: acquire per-host permit FIRST, then global/lane permit,
                // preventing one slow/congested host from starving the global pool for other hosts.
                let host_key = normalize_host_key(&host);
                let per_host_limit = self.config.network_read_per_host_limit.max(1);
                let host_sem = self
                    .network_read_per_host
                    .get_or_init(&host_key, || Semaphore::new(per_host_limit));
                let host_permit = host_sem
                    .acquire_owned()
                    .await
                    .expect("per-host read semaphore is never closed");
                let global_permit = self.network_read_global.acquire(priority).await;
                let mut guard = ResourceGuard::empty();
                guard._sem_permits.push(host_permit);
                guard._sem_permits.push(global_permit);
                guard
            }
            ConcurrencyDomain::NetworkMutating { host } => {
                let host_key = normalize_host_key(&host);
                let per_host_limit = self.config.network_mutating_per_host_limit.max(1);
                let host_sem = self
                    .network_mutating_per_host
                    .get_or_init(&host_key, || Semaphore::new(per_host_limit));
                let host_permit = host_sem
                    .acquire_owned()
                    .await
                    .expect("per-host mutating semaphore is never closed");
                let mut guard = ResourceGuard::empty();
                guard._sem_permits.push(host_permit);
                guard
            }
            ConcurrencyDomain::WorkspaceGlobal { workdir } => {
                let table = self.workdir_table(&workdir);
                let global_write = Arc::clone(&table.global_rw).write_owned().await;
                let mut guard = ResourceGuard::empty();
                guard._workdir_table = Some(table);
                guard._global_write = Some(global_write);
                guard
            }
            ConcurrencyDomain::WorkspaceRead { workdir, paths } => {
                let table = self.workdir_table(&workdir);
                let global_read = Arc::clone(&table.global_rw).read_owned().await;
                let keys = Self::canonical_sorted_keys(&paths);
                let mut path_reads = Vec::with_capacity(keys.len());
                for key in keys {
                    let lock = table.path_locks.get_or_init(&key, || RwLock::new(()));
                    path_reads.push(lock.read_owned().await);
                }
                let mut guard = ResourceGuard::empty();
                guard._workdir_table = Some(table);
                guard._global_read = Some(global_read);
                guard._path_reads = path_reads;
                guard
            }
            ConcurrencyDomain::WorkspaceWritePaths { workdir, paths } => {
                let table = self.workdir_table(&workdir);
                let global_read = Arc::clone(&table.global_rw).read_owned().await;
                let keys = Self::canonical_sorted_keys(&paths);
                let mut path_writes = Vec::with_capacity(keys.len());
                for key in keys {
                    let lock = table.path_locks.get_or_init(&key, || RwLock::new(()));
                    path_writes.push(lock.write_owned().await);
                }
                let mut guard = ResourceGuard::empty();
                guard._workdir_table = Some(table);
                guard._global_read = Some(global_read);
                guard._path_writes = path_writes;
                guard
            }
            ConcurrencyDomain::BrowserTab { session_id, tab_id } => {
                // Acyclic ordering: acquire per-tab mutex FIRST, then global browser tab cap,
                // preventing queued ops on one tab from starving the other 5 browser tabs.
                let tab_key = format!("{session_id}:{tab_id}");
                let tab_lock = self
                    .browser_tab_mutexes
                    .get_or_init(&tab_key, || tokio::sync::Mutex::new(()));
                let tab_guard = tab_lock.lock_owned().await;
                let global_permit = Arc::clone(&self.browser_tabs_global)
                    .acquire_owned()
                    .await
                    .expect("browser tab semaphore is never closed");
                let mut guard = ResourceGuard::empty();
                guard._tab_mutex = Some(tab_guard);
                guard._sem_permits.push(global_permit);
                guard
            }
            ConcurrencyDomain::DesktopScreenRead => {
                let read_guard = Arc::clone(&self.desktop_rw).read_owned().await;
                let mut guard = ResourceGuard::empty();
                guard._desktop_read = Some(read_guard);
                guard
            }
            ConcurrencyDomain::DesktopInputExclusive => {
                let write_guard = Arc::clone(&self.desktop_rw).write_owned().await;
                let mut guard = ResourceGuard::empty();
                guard._desktop_write = Some(write_guard);
                guard
            }
        }
    }
}

/// Backward-compatible wrapper backed by a shared [`ResourceCoordinator`].
#[derive(Clone, Default)]
pub struct WorkspaceLockManager {
    coordinator: Arc<ResourceCoordinator>,
}

impl WorkspaceLockManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_coordinator(coordinator: Arc<ResourceCoordinator>) -> Self {
        Self { coordinator }
    }

    pub fn coordinator(&self) -> &Arc<ResourceCoordinator> {
        &self.coordinator
    }

    pub async fn acquire(&self, domain: MutationDomain) -> WorkspaceLockGuard {
        let concurrency = ConcurrencyDomain::from_legacy(domain, PathBuf::from("."));
        self.coordinator
            .acquire(concurrency, ResourcePriority::Background)
            .await
    }

    pub async fn acquire_domain(
        &self,
        domain: ConcurrencyDomain,
        priority: ResourcePriority,
    ) -> ResourceGuard {
        self.coordinator.acquire(domain, priority).await
    }
}

/// Computes the canonicalized `effective_workdir` partition key for workspace locking.
/// If `target_dir` resides outside `workspace_root`, locks partition by `target_dir`;
/// otherwise locks partition by `workspace_root` (so separate Git worktrees never contend).
pub fn resolve_effective_workdir(workspace_root: &Path, target_dir: Option<&Path>) -> PathBuf {
    let canonical_root = canonicalize_or_lexical(workspace_root);
    let Some(target) = target_dir else {
        return canonical_root;
    };
    let canonical_target = canonicalize_or_lexical(target);
    let root_key = normalize_lock_key(&canonical_root);
    let target_key = normalize_lock_key(&canonical_target);
    if target_key == root_key || target_key.starts_with(&format!("{root_key}/")) {
        canonical_root
    } else {
        canonical_target
    }
}

fn canonicalize_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path))
}

fn canonical_workdir_key(workdir: &Path) -> String {
    normalize_lock_key(&canonicalize_or_lexical(workdir))
}

fn normalize_host_key(host: &str) -> String {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']');
    if trimmed.is_empty() {
        "_unknown_host_".to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn sort_and_dedup_paths(paths: &mut Vec<PathBuf>) {
    paths.sort_by_key(|p| normalize_lock_key(p));
    paths.dedup_by(|a, b| normalize_lock_key(a) == normalize_lock_key(b));
}

pub fn normalize_lock_key(path: &Path) -> String {
    let normalized = normalize_lexical(path);
    let raw = normalized.to_string_lossy().replace('\\', "/");
    let trimmed = raw.strip_prefix("//?/").unwrap_or(&raw);
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn disjoint_workspace_paths_run_concurrently_while_overlapping_serialize() {
        let mgr = Arc::new(WorkspaceLockManager::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        // Disjoint paths A and B should overlap
        let m1 = Arc::clone(&mgr);
        let a1 = Arc::clone(&active);
        let max1 = Arc::clone(&max_active);
        let t1 = tokio::spawn(async move {
            let _g = m1
                .acquire(MutationDomain::WorkspacePaths(vec![PathBuf::from("a.rs")]))
                .await;
            let cur = a1.fetch_add(1, Ordering::SeqCst) + 1;
            max1.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(60)).await;
            a1.fetch_sub(1, Ordering::SeqCst);
        });

        let m2 = Arc::clone(&mgr);
        let a2 = Arc::clone(&active);
        let max2 = Arc::clone(&max_active);
        let t2 = tokio::spawn(async move {
            let _g = m2
                .acquire(MutationDomain::WorkspacePaths(vec![PathBuf::from("b.rs")]))
                .await;
            let cur = a2.fetch_add(1, Ordering::SeqCst) + 1;
            max2.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(60)).await;
            a2.fetch_sub(1, Ordering::SeqCst);
        });

        t1.await.unwrap();
        t2.await.unwrap();
        assert!(max_active.load(Ordering::SeqCst) >= 2);

        // Overlapping reversed paths [b, a] vs [a, b] must serialize without deadlocking
        active.store(0, Ordering::SeqCst);
        max_active.store(0, Ordering::SeqCst);

        let m3 = Arc::clone(&mgr);
        let a3 = Arc::clone(&active);
        let max3 = Arc::clone(&max_active);
        let t3 = tokio::spawn(async move {
            let _g = m3
                .acquire(MutationDomain::WorkspacePaths(vec![
                    PathBuf::from("b.rs"),
                    PathBuf::from("a.rs"),
                ]))
                .await;
            let cur = a3.fetch_add(1, Ordering::SeqCst) + 1;
            max3.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            a3.fetch_sub(1, Ordering::SeqCst);
        });

        let m4 = Arc::clone(&mgr);
        let a4 = Arc::clone(&active);
        let max4 = Arc::clone(&max_active);
        let t4 = tokio::spawn(async move {
            let _g = m4
                .acquire(MutationDomain::WorkspacePaths(vec![
                    PathBuf::from("a.rs"),
                    PathBuf::from("b.rs"),
                ]))
                .await;
            let cur = a4.fetch_add(1, Ordering::SeqCst) + 1;
            max4.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            a4.fetch_sub(1, Ordering::SeqCst);
        });

        t3.await.unwrap();
        t4.await.unwrap();
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }
}
