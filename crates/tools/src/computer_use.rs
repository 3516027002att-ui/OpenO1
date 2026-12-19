use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use openo1_protocol::DesktopLeaseState;
use serde::Deserialize;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::capability::CapabilityDisposer;
use crate::web::now_epoch_ms;

pub const DEFAULT_DESKTOP_LEASE_TTL_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopMouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopWindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub class_name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub is_foreground: bool,
    pub is_protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiTreeNode {
    pub id: String,
    pub control_type: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    pub enabled: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiTreeSnapshot {
    pub source: String,
    pub hwnd: u64,
    pub window_title: String,
    pub nodes: Vec<UiTreeNode>,
}

#[derive(Debug, Clone)]
pub struct DesktopCapture {
    pub png_bytes: Vec<u8>,
    pub image_width: u32,
    pub image_height: u32,
    pub virtual_x: i32,
    pub virtual_y: i32,
    pub virtual_width: u32,
    pub virtual_height: u32,
}

/// Hard-invariant guard blocking self-approval (OpenO1's own process windows) and
/// Windows UAC / security elevation prompts. Cannot be disabled under any permission tier.
#[derive(Debug)]
pub struct AntiSelfApprovalGuard {
    self_pid: u32,
    protected_pids: StdMutex<HashSet<u32>>,
}

impl Default for AntiSelfApprovalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl AntiSelfApprovalGuard {
    pub fn new() -> Self {
        Self {
            self_pid: std::process::id(),
            protected_pids: StdMutex::new(HashSet::new()),
        }
    }

    pub fn self_pid(&self) -> u32 {
        self.self_pid
    }

    pub fn register_protected_pid(&self, pid: u32) {
        if pid != 0 {
            let mut guard = self
                .protected_pids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(pid);
        }
    }

    pub fn unregister_protected_pid(&self, pid: u32) {
        let mut guard = self
            .protected_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&pid);
    }

    pub fn is_protected_pid(&self, pid: u32) -> bool {
        if pid == self.self_pid {
            return true;
        }
        let guard = self
            .protected_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.contains(&pid)
    }

    /// Evaluates PID, executable basename, window class, and window title against the
    /// Anti-Self-Approval & UAC security invariant.
    pub fn check_target_metadata(
        &self,
        pid: u32,
        exe_name: Option<&str>,
        class_name: &str,
        window_title: &str,
    ) -> Result<(), String> {
        if self.is_protected_pid(pid) {
            return Err(format!(
                "Anti-Self-Approval blocked input to protected OpenO1 process (PID {pid})"
            ));
        }

        if let Some(exe) = exe_name {
            let base = exe
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(exe)
                .to_ascii_lowercase();
            const BLOCKED_EXES: &[&str] = &[
                "consent.exe",
                "credentialuibroker.exe",
                "logonui.exe",
                "lockapp.exe",
                "secinit.exe",
                "openo1.exe",
                "openo1d.exe",
                "openo1-cli.exe",
                "openo1-desktop.exe",
            ];
            if BLOCKED_EXES.contains(&base.as_str()) {
                return Err(format!(
                    "Anti-Self-Approval / UAC guard blocked input to protected executable '{base}' (PID {pid})"
                ));
            }
        }

        let class_lower = class_name.to_ascii_lowercase();
        if class_lower.contains("credential dialog")
            || class_lower.contains("authui")
            || class_lower.contains("uac")
        {
            return Err(format!(
                "UAC/security guard blocked input to protected window class '{class_name}'"
            ));
        }

        let title_lower = window_title.to_ascii_lowercase();
        const BLOCKED_TITLE_SUBSTRS: &[&str] = &[
            "user account control",
            "用户帐户控制",
            "windows security",
            "windows 安全中心",
            "openo1 approval",
            "openo1 审批",
        ];
        if BLOCKED_TITLE_SUBSTRS
            .iter()
            .any(|needle| title_lower.contains(needle))
        {
            return Err(format!(
                "Anti-Self-Approval / UAC guard blocked input to protected window '{window_title}'"
            ));
        }

        Ok(())
    }
}

type LeaseStateListener = Arc<dyn Fn(DesktopLeaseState) + Send + Sync>;

/// Mutations, token registration, and the order of lease events share one
/// lock. Neither cancellation nor callbacks run while it is held.
#[derive(Default)]
struct LeaseInner {
    state: DesktopLeaseState,
    holder_tokens: Vec<(String, CancellationToken)>,
    pending_lease_approvals: VecDeque<(String, Instant)>,
    changes: VecDeque<DesktopLeaseState>,
    notifying: bool,
}

impl LeaseInner {
    fn record_change(&mut self) -> bool {
        self.changes.push_back(self.state.clone());
        !std::mem::replace(&mut self.notifying, true)
    }
}

/// Hard-invariant explicit machine-wide `DesktopLease` gate with instant emergency-stop revocation.
pub struct DesktopLeaseManager {
    inner: StdMutex<LeaseInner>,
    emergency_stopped: AtomicBool,
    on_state_change: StdMutex<Option<LeaseStateListener>>,
}

impl Default for DesktopLeaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopLeaseManager {
    pub fn new() -> Self {
        Self {
            inner: StdMutex::new(LeaseInner::default()),
            emergency_stopped: AtomicBool::new(false),
            on_state_change: StdMutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LeaseInner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records that `call_id` passed through an explicit `NeedsApproval` lease gate.
    pub fn mark_call_approved_for_lease_mint(&self, call_id: &str) {
        let mut inner = self.lock();
        if matches!(inner.state, DesktopLeaseState::EmergencyStopped { .. }) {
            return;
        }
        let now = Instant::now();
        let guard = &mut inner.pending_lease_approvals;
        while let Some((_, ts)) = guard.front() {
            if now.saturating_duration_since(*ts) > Duration::from_secs(600) || guard.len() >= 256 {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.push_back((call_id.to_owned(), now));
    }

    /// Consumes a prior `mark_call_approved_for_lease_mint` marker for `call_id`.
    pub fn consume_call_approved_for_lease_mint(&self, call_id: &str) -> bool {
        let mut inner = self.lock();
        let now = Instant::now();
        let guard = &mut inner.pending_lease_approvals;
        guard.retain(|(_, ts)| now.saturating_duration_since(*ts) <= Duration::from_secs(600));
        if let Some(pos) = guard.iter().position(|(id, _)| id == call_id) {
            guard.remove(pos);
            true
        } else {
            false
        }
    }

    pub fn set_state_listener(&self, listener: LeaseStateListener) {
        let mut guard = self
            .on_state_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(listener);
    }

    // Exactly one caller drains the FIFO. A concurrent hotkey can immediately
    // revoke the lease, even during a listener callback, without reordering SSE.
    fn drain_changes(&self) {
        loop {
            let state = {
                let mut inner = self.lock();
                let Some(state) = inner.changes.pop_front() else {
                    inner.notifying = false;
                    return;
                };
                state
            };
            let listener = self.on_state_change
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(cb) = listener {
                cb(state);
            }
        }
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.emergency_stopped.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> DesktopLeaseState {
        let mut inner = self.lock();
        Self::expire_if_needed(&mut inner.state);
        inner.state.clone()
    }

    fn expire_if_needed(state: &mut DesktopLeaseState) {
        if let DesktopLeaseState::Held { expires_at_ms, .. } = state
            && now_epoch_ms() >= *expires_at_ms
        {
            *state = DesktopLeaseState::Free;
        }
    }

    /// Acquires or renews the machine-wide `DesktopLease` for `holder_id`.
    pub fn acquire_lease(
        &self,
        holder_work_id: &str,
        holder_worker_id: Option<String>,
        approval_id: Option<String>,
        ttl_ms: u64,
        holder_cancel: CancellationToken,
    ) -> Result<DesktopLeaseState, String> {
        if self.emergency_stopped.load(Ordering::SeqCst) {
            return Err(
                "Desktop Computer-Use is halted by Emergency Stop; reset emergency stop before acquiring a lease".to_string(),
            );
        }

        let (new_state, notify) = {
            let mut inner = self.lock();
            if holder_cancel.is_cancelled() {
                return Err("DesktopLease holder is already cancelled".to_string());
            }
            let guard = &mut inner.state;
            Self::expire_if_needed(guard);
            let now = now_epoch_ms();
            let ttl = ttl_ms.clamp(5_000, 30 * 60 * 1000);

            match &*guard {
                DesktopLeaseState::EmergencyStopped { reason, .. } => {
                    return Err(format!(
                        "Desktop Computer-Use is halted by Emergency Stop: {reason}"
                    ));
                }
                DesktopLeaseState::Held {
                    holder_work_id: current,
                    lease_id,
                    ..
                } if current != holder_work_id => {
                    return Err(format!(
                        "DesktopLease '{lease_id}' is currently held by another Work '{current}'"
                    ));
                }
                DesktopLeaseState::Held { lease_id, .. } => {
                    *guard = DesktopLeaseState::Held {
                        lease_id: lease_id.clone(),
                        holder_work_id: holder_work_id.to_string(),
                        holder_worker_id,
                        approval_id,
                        acquired_at_ms: now,
                        expires_at_ms: now.saturating_add(ttl),
                    };
                }
                DesktopLeaseState::Free => {
                    let lease_id = format!("dlease_{}", &Uuid::new_v4().simple().to_string()[..12]);
                    *guard = DesktopLeaseState::Held {
                        lease_id,
                        holder_work_id: holder_work_id.to_string(),
                        holder_worker_id,
                        approval_id,
                        acquired_at_ms: now,
                        expires_at_ms: now.saturating_add(ttl),
                    };
                }
            };
            inner.holder_tokens.retain(|(_, tok)| !tok.is_cancelled());
            inner.holder_tokens.push((holder_work_id.to_string(), holder_cancel));
            (inner.state.clone(), inner.record_change())
        };
        if notify {
            self.drain_changes();
        }
        Ok(new_state)
    }

    pub fn verify_held_by(&self, holder_work_id: &str) -> Result<(), String> {
        if self.emergency_stopped.load(Ordering::SeqCst) {
            return Err("Desktop Computer-Use halted by Emergency Stop".to_string());
        }
        let mut inner = self.lock();
        let guard = &mut inner.state;
        Self::expire_if_needed(guard);
        match &*guard {
            DesktopLeaseState::Held {
                holder_work_id: current,
                ..
            } if current == holder_work_id => Ok(()),
            DesktopLeaseState::Held {
                holder_work_id: other,
                ..
            } => Err(format!(
                "DesktopLease is held by '{other}', not '{holder_work_id}'"
            )),
            DesktopLeaseState::Free => Err(
                "DesktopLease is not held; explicit approval/lease acquisition is required before desktop input"
                    .to_string(),
            ),
            DesktopLeaseState::EmergencyStopped { reason, .. } => Err(format!(
                "Desktop Computer-Use halted by Emergency Stop: {reason}"
            )),
        }
    }

    pub fn release_lease(&self, holder_work_id: &str) -> DesktopLeaseState {
        let (state, notify) = {
            let mut inner = self.lock();
            inner.holder_tokens.retain(|(id, _)| id != holder_work_id);
            Self::expire_if_needed(&mut inner.state);
            let changed = matches!(&inner.state, DesktopLeaseState::Held {
                holder_work_id: current, ..
            } if current == holder_work_id);
            if changed {
                inner.state = DesktopLeaseState::Free;
            }
            (inner.state.clone(), changed && inner.record_change())
        };
        if notify {
            self.drain_changes();
        }
        state
    }

    /// Every press creates a new stop, including two presses in the same ms.
    pub fn trigger_emergency_stop(&self, reason: impl Into<String>) -> DesktopLeaseState {
        let reason = reason.into();
        let stop_id = format!("stop_{}", Uuid::new_v4().simple());
        let (state, tokens, notify) = {
            let mut inner = self.lock();
            self.emergency_stopped.store(true, Ordering::SeqCst);
            let prev = match &inner.state {
                DesktopLeaseState::Held { holder_work_id, .. } => Some(holder_work_id.clone()),
                DesktopLeaseState::EmergencyStopped { previous_holder_work_id, .. } => previous_holder_work_id.clone(),
                DesktopLeaseState::Free => None,
            };
            inner.state = DesktopLeaseState::EmergencyStopped {
                stop_id,
                stopped_at_ms: now_epoch_ms(),
                previous_holder_work_id: prev,
                reason,
            };
            inner.pending_lease_approvals.clear();
            let tokens = std::mem::take(&mut inner.holder_tokens);
            (inner.state.clone(), tokens, inner.record_change())
        };
        for (_, tok) in tokens {
            tok.cancel();
        }
        if notify {
            self.drain_changes();
        }
        state
    }

    /// Compare and clear in one critical section. A delayed reset can never
    /// acknowledge a later hotkey press, including after a daemon restart.
    pub fn reset_emergency_stop(&self, expected_stop_id: &str) -> Option<DesktopLeaseState> {
        let notify = {
            let mut inner = self.lock();
            if expected_stop_id.is_empty() || !matches!(&inner.state,
                DesktopLeaseState::EmergencyStopped { stop_id, .. } if stop_id == expected_stop_id)
            {
                return None;
            }
            inner.state = DesktopLeaseState::Free;
            self.emergency_stopped.store(false, Ordering::SeqCst);
            inner.record_change()
        };
        if notify {
            self.drain_changes();
        }
        Some(DesktopLeaseState::Free)
    }
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    fn stop_id(state: &DesktopLeaseState) -> &str {
        let DesktopLeaseState::EmergencyStopped { stop_id, .. } = state else { panic!("missing stop") };
        stop_id
    }

    #[test]
    fn only_the_reviewed_stop_can_be_cleared_and_no_old_lease_survives() {
        let manager = DesktopLeaseManager::new();
        let cancel = CancellationToken::new();
        manager.acquire_lease("work", None, None, 10_000, cancel.clone()).unwrap();
        manager.mark_call_approved_for_lease_mint("pending");
        let first = manager.trigger_emergency_stop("same reason");
        let second = manager.trigger_emergency_stop("same reason");
        assert_ne!(stop_id(&first), stop_id(&second));
        assert!(cancel.is_cancelled());
        assert!(manager.reset_emergency_stop("").is_none());
        assert!(manager.reset_emergency_stop(stop_id(&first)).is_none());
        assert_eq!(manager.state(), second);
        assert!(manager.is_emergency_stopped());
        assert!(manager.acquire_lease("work", None, None, 10_000, CancellationToken::new()).is_err());
        assert_eq!(manager.reset_emergency_stop(stop_id(&second)), Some(DesktopLeaseState::Free));
        assert!(manager.reset_emergency_stop(stop_id(&second)).is_none());
        assert!(!manager.is_emergency_stopped());
        assert!(!manager.consume_call_approved_for_lease_mint("pending"));
        assert!(manager.verify_held_by("work").is_err());
        assert!(manager.acquire_lease("work", None, None, 10_000, cancel).is_err());
    }

    #[test]
    fn stop_during_reset_notification_remains_effective_and_events_are_ordered() {
        let manager = Arc::new(DesktopLeaseManager::new());
        let weak = Arc::downgrade(&manager);
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let output = Arc::clone(&observed);
        manager.set_state_listener(Arc::new(move |state| {
            if state == DesktopLeaseState::Free {
                weak.upgrade().unwrap().trigger_emergency_stop("hotkey");
            }
            output.lock().unwrap().push(state);
        }));
        let first = manager.trigger_emergency_stop("first");
        manager.reset_emergency_stop(stop_id(&first)).unwrap();
        let latest = manager.state();
        assert!(manager.is_emergency_stopped());
        assert_ne!(stop_id(&first), stop_id(&latest));
        assert_eq!(*observed.lock().unwrap(), vec![first, DesktopLeaseState::Free, latest]);
    }
}

#[async_trait]
impl CapabilityDisposer for DesktopLeaseManager {
    async fn dispose(&self, scope_id: &str) {
        let _ = self.release_lease(scope_id);
    }
}

/// Platform-abstracted desktop Computer-Use backend (`WindowsDesktopBackend` on Windows).
pub trait DesktopBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;

    fn is_available(&self) -> (bool, Option<String>);

    fn anti_self_approval(&self) -> &AntiSelfApprovalGuard;

    fn capture_screenshot(
        &self,
        region: Option<ScreenRect>,
        max_width: Option<u32>,
    ) -> Result<DesktopCapture, String>;

    fn list_windows(&self) -> Result<Vec<DesktopWindowInfo>, String>;

    fn inspect_ui_tree(
        &self,
        hwnd: Option<u64>,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, String>;

    fn click(&self, x: i32, y: i32, button: DesktopMouseButton, clicks: u8) -> Result<(), String>;

    fn drag(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: DesktopMouseButton,
        steps: u8,
    ) -> Result<(), String>;

    fn type_text(&self, text: &str) -> Result<(), String>;

    fn hotkey(&self, keys: &[String]) -> Result<(), String>;

    fn scroll(
        &self,
        x: Option<i32>,
        y: Option<i32>,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<(), String>;

    fn focus_window(&self, hwnd: u64) -> Result<(), String>;
}

/// Builds the default platform desktop backend (`WindowsDesktopBackend` on Windows).
pub fn default_desktop_backend() -> Arc<dyn DesktopBackend> {
    #[cfg(windows)]
    {
        Arc::new(WindowsDesktopBackend::new())
    }
    #[cfg(not(windows))]
    {
        Arc::new(StubDesktopBackend::new())
    }
}

pub struct StubDesktopBackend {
    guard: AntiSelfApprovalGuard,
}

impl Default for StubDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl StubDesktopBackend {
    pub fn new() -> Self {
        Self {
            guard: AntiSelfApprovalGuard::new(),
        }
    }
}

impl DesktopBackend for StubDesktopBackend {
    fn backend_name(&self) -> &'static str {
        "stub_unsupported"
    }

    fn is_available(&self) -> (bool, Option<String>) {
        (
            false,
            Some("native desktop Computer-Use is currently supported on Windows".to_string()),
        )
    }

    fn anti_self_approval(&self) -> &AntiSelfApprovalGuard {
        &self.guard
    }

    fn capture_screenshot(
        &self,
        _: Option<ScreenRect>,
        _: Option<u32>,
    ) -> Result<DesktopCapture, String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn list_windows(&self) -> Result<Vec<DesktopWindowInfo>, String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn inspect_ui_tree(
        &self,
        _: Option<u64>,
        _: usize,
        _: usize,
    ) -> Result<UiTreeSnapshot, String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn click(&self, _: i32, _: i32, _: DesktopMouseButton, _: u8) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn drag(
        &self,
        _: i32,
        _: i32,
        _: i32,
        _: i32,
        _: DesktopMouseButton,
        _: u8,
    ) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn type_text(&self, _: &str) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn hotkey(&self, _: &[String]) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn scroll(&self, _: Option<i32>, _: Option<i32>, _: i32, _: i32) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }

    fn focus_window(&self, _: u64) -> Result<(), String> {
        Err("native desktop Computer-Use backend is unavailable on this platform".to_string())
    }
}

// ============================================================================
// Pure-Rust Lossless PNG Encoder (zero external compression crates)
// ============================================================================

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if (c & 1) != 0 {
                c = 0xedb8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in bytes {
        c = CRC32_TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % MOD_ADLER;
        s2 = (s2 + s1) % MOD_ADLER;
    }
    (s2 << 16) | s1
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[crc_start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
}

/// Encodes an RGB24 buffer (`width * height * 3` bytes) into a valid lossless PNG.
pub fn encode_rgb_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let row_bytes = (width as usize).saturating_mul(3);
    let expected = row_bytes.saturating_mul(height as usize);
    if width == 0 || height == 0 || rgb.len() != expected {
        return Err(format!(
            "invalid RGB buffer dimensions: {width}x{height} expected {expected} bytes, got {}",
            rgb.len()
        ));
    }

    let raw_len = (row_bytes + 1).saturating_mul(height as usize);
    let mut raw = Vec::with_capacity(raw_len);
    for y in 0..height as usize {
        raw.push(0u8); // Filter type 0 (None)
        let start = y * row_bytes;
        raw.extend_from_slice(&rgb[start..start + row_bytes]);
    }

    // Wrap raw scanlines in RFC 1950 zlib stream using RFC 1951 stored DEFLATE blocks.
    let block_count = raw.len().div_ceil(65_535).max(1);
    let mut zlib = Vec::with_capacity(2 + raw.len() + block_count * 5 + 4);
    zlib.push(0x78); // CMF: DEFLATE, 32K window
    zlib.push(0x01); // FLG: no dict, check bits valid (0x7801 % 31 == 0)

    if raw.is_empty() {
        zlib.push(0x01);
        zlib.extend_from_slice(&0u16.to_le_bytes());
        zlib.extend_from_slice(&0xffffu16.to_le_bytes());
    } else {
        let mut offset = 0usize;
        while offset < raw.len() {
            let chunk_len = (raw.len() - offset).min(65_535);
            let is_final = offset + chunk_len >= raw.len();
            zlib.push(if is_final { 0x01 } else { 0x00 });
            let len_u16 = chunk_len as u16;
            zlib.extend_from_slice(&len_u16.to_le_bytes());
            zlib.extend_from_slice(&(!len_u16).to_le_bytes());
            zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
            offset += chunk_len;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(64 + zlib.len());
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // color type: Truecolor RGB
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);

    Ok(png)
}

fn downscale_bgra_to_rgb(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    max_width: Option<u32>,
) -> (u32, u32, Vec<u8>) {
    let (dst_w, dst_h) = match max_width {
        Some(limit) if limit > 0 && src_w > limit => {
            let scaled_h = ((u64::from(src_h) * u64::from(limit)) / u64::from(src_w)).max(1) as u32;
            (limit, scaled_h)
        }
        _ => (src_w, src_h),
    };

    let mut rgb = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 3);
    if dst_w == src_w && dst_h == src_h {
        let (pixels, _) = bgra.as_chunks::<4>();
        for px in pixels {
            rgb.push(px[2]); // R
            rgb.push(px[1]); // G
            rgb.push(px[0]); // B
        }
        return (dst_w, dst_h, rgb);
    }

    for y in 0..dst_h {
        let sy = ((u64::from(y) * u64::from(src_h)) / u64::from(dst_h)) as usize;
        let row_off = sy * (src_w as usize) * 4;
        for x in 0..dst_w {
            let sx = ((u64::from(x) * u64::from(src_w)) / u64::from(dst_w)) as usize;
            let off = row_off + sx * 4;
            if off + 2 < bgra.len() {
                rgb.push(bgra[off + 2]);
                rgb.push(bgra[off + 1]);
                rgb.push(bgra[off]);
            } else {
                rgb.extend_from_slice(&[0, 0, 0]);
            }
        }
    }
    (dst_w, dst_h, rgb)
}

// ============================================================================
// Windows Native Win32 + UI Automation DesktopBackend
// ============================================================================

#[cfg(windows)]
pub mod windows_backend {
    use std::ffi::OsString;
    use std::io::Read;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Stdio;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;
    use std::time::Instant;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Foundation::LPARAM;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Foundation::TRUE;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::Graphics::Gdi::BI_RGB;
    use windows_sys::Win32::Graphics::Gdi::BITMAPINFO;
    use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
    use windows_sys::Win32::Graphics::Gdi::BitBlt;
    use windows_sys::Win32::Graphics::Gdi::CAPTUREBLT;
    use windows_sys::Win32::Graphics::Gdi::CreateCompatibleBitmap;
    use windows_sys::Win32::Graphics::Gdi::CreateCompatibleDC;
    use windows_sys::Win32::Graphics::Gdi::DIB_RGB_COLORS;
    use windows_sys::Win32::Graphics::Gdi::DeleteDC;
    use windows_sys::Win32::Graphics::Gdi::DeleteObject;
    use windows_sys::Win32::Graphics::Gdi::GetDC;
    use windows_sys::Win32::Graphics::Gdi::GetDIBits;
    use windows_sys::Win32::Graphics::Gdi::ReleaseDC;
    use windows_sys::Win32::Graphics::Gdi::SRCCOPY;
    use windows_sys::Win32::Graphics::Gdi::SelectObject;
    use windows_sys::Win32::System::Threading::CreateEventW;
    use windows_sys::Win32::System::Threading::INFINITE;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    use windows_sys::Win32::System::Threading::SetEvent;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::KEYBDINPUT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_EXTENDEDKEY;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_UNICODE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_ALT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_CONTROL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_ABSOLUTE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_HWHEEL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTDOWN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTUP;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MIDDLEDOWN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MIDDLEUP;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_RIGHTDOWN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_RIGHTUP;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_VIRTUALDESK;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_WHEEL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEINPUT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SendInput;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_BACK;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_DELETE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_DOWN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_END;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F1;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_HOME;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_LEFT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_LWIN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MENU;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_NEXT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_PRIOR;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RIGHT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SPACE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_UP;
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumChildWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongW;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextLengthW;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    use windows_sys::Win32::UI::WindowsAndMessaging::MSG;
    use windows_sys::Win32::UI::WindowsAndMessaging::MWMO_INPUTAVAILABLE;
    use windows_sys::Win32::UI::WindowsAndMessaging::MsgWaitForMultipleObjectsEx;
    use windows_sys::Win32::UI::WindowsAndMessaging::PM_NOREMOVE;
    use windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE;
    use windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW;
    use windows_sys::Win32::UI::WindowsAndMessaging::QS_ALLINPUT;
    use windows_sys::Win32::UI::WindowsAndMessaging::SM_CXVIRTUALSCREEN;
    use windows_sys::Win32::UI::WindowsAndMessaging::SM_CYVIRTUALSCREEN;
    use windows_sys::Win32::UI::WindowsAndMessaging::SM_XVIRTUALSCREEN;
    use windows_sys::Win32::UI::WindowsAndMessaging::SM_YVIRTUALSCREEN;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE;
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_HOTKEY;
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT;
    use windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW;
    use windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint;
    use windows_sys::core::BOOL;

    use super::*;

    const EMERGENCY_HOTKEY_ID: i32 = 0x4F31;
    const UIA_POWERSHELL_TIMEOUT: Duration = Duration::from_secs(5);

    /// Optional global physical emergency-stop hotkey monitor (`Ctrl+Alt+Esc`).
    pub struct EmergencyStopHotkeyGuard {
        worker: Option<(Arc<OwnedHandle>, JoinHandle<()>)>,
    }

    impl EmergencyStopHotkeyGuard {
        pub fn start(lease_manager: Arc<DesktopLeaseManager>) -> Self {
            Self::spawn(Duration::from_secs(2), move |stop, ready| unsafe {
                let mut msg: MSG = std::mem::zeroed();
                let _ = PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                if RegisterHotKey(
                    null_mut(),
                    EMERGENCY_HOTKEY_ID,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    u32::from(VK_ESCAPE),
                ) == 0
                {
                    return;
                }
                // A late registration must unregister immediately when the owner timed out.
                if ready.send(()).is_ok() {
                    while wait_for_hotkey(stop) {
                        lease_manager.trigger_emergency_stop(
                            "Global emergency-stop hotkey (Ctrl+Alt+Esc) pressed",
                        );
                    }
                }
                let _ = UnregisterHotKey(null_mut(), EMERGENCY_HOTKEY_ID);
            })
        }

        fn spawn(
            timeout: Duration,
            monitor: impl FnOnce(&OwnedHandle, mpsc::SyncSender<()>) + Send + 'static,
        ) -> Self {
            // A kernel event also wakes an idle monitor when its message queue is full.
            let event = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
            if event.is_null() {
                return Self { worker: None };
            }
            // SAFETY: CreateEventW returned a new, valid handle owned by this guard and its worker.
            let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(event) });
            let worker_stop = Arc::clone(&stop);
            // Zero capacity means success proves that the owner accepted the handoff.
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let Ok(handle) = std::thread::Builder::new()
                .name("openo1-desktop-estop".to_string())
                .spawn(move || monitor(&worker_stop, ready_tx))
            else {
                return Self { worker: None };
            };
            if ready_rx.recv_timeout(timeout).is_err() {
                // The thread may still be entering RegisterHotKey. Never join it here.
                drop(ready_rx);
                return Self { worker: None };
            }
            Self {
                worker: Some((stop, handle)),
            }
        }
    }

    fn wait_for_hotkey(stop: &OwnedHandle) -> bool {
        let event = stop.as_raw_handle();
        // SAFETY: the worker keeps the event alive and reads only its own Win32 message queue.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while MsgWaitForMultipleObjectsEx(1, &event, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_OBJECT_0 + 1
            {
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    continue;
                }
                if msg.message == WM_QUIT {
                    break;
                }
                if msg.message == WM_HOTKEY && msg.wParam as i32 == EMERGENCY_HOTKEY_ID {
                    return true;
                }
            }
            false
        }
    }

    impl Drop for EmergencyStopHotkeyGuard {
        fn drop(&mut self) {
            if let Some((stop, handle)) = self.worker.take()
                && unsafe { SetEvent(stop.as_raw_handle()) } != 0
            {
                let _ = handle.join();
            }
        }
    }

    #[cfg(test)]
    mod hotkey_tests {
        use super::*;

        #[test]
        fn timed_out_registration_cannot_enter_the_message_loop() {
            let (release, delayed) = mpsc::channel();
            let (result, received) = mpsc::channel();
            let guard = EmergencyStopHotkeyGuard::spawn(Duration::ZERO, move |_, ready| {
                delayed.recv_timeout(Duration::from_secs(3)).unwrap();
                result.send(ready.send(()).is_ok()).unwrap();
            });
            assert!(guard.worker.is_none());
            release.send(()).unwrap();
            assert!(!received.recv_timeout(Duration::from_secs(3)).unwrap());
        }

        #[test]
        fn dropping_an_idle_monitor_wakes_and_joins_it() {
            let (done, exit) = mpsc::channel();
            let guard =
                EmergencyStopHotkeyGuard::spawn(Duration::from_secs(3), move |stop, ready| {
                    ready.send(()).unwrap();
                    done.send(wait_for_hotkey(stop)).unwrap();
                });
            assert!(guard.worker.is_some());
            drop(guard);
            assert!(!exit.try_recv().unwrap());
        }
    }

    /// Windows native Win32 + UI Automation desktop Computer-Use backend.
    pub struct WindowsDesktopBackend {
        guard: AntiSelfApprovalGuard,
    }

    impl Default for WindowsDesktopBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsDesktopBackend {
        pub fn new() -> Self {
            Self {
                guard: AntiSelfApprovalGuard::new(),
            }
        }

        fn check_hwnd_allowed(&self, hwnd: HWND) -> Result<(), String> {
            if hwnd.is_null() {
                return Err("target window handle is null".to_string());
            }
            let root = unsafe {
                let r = GetAncestor(hwnd, GA_ROOT);
                if r.is_null() { hwnd } else { r }
            };
            let mut pid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(root, &mut pid);
            }
            let title = read_window_text(root);
            let class_name = read_window_class(root);

            let exe_name = if pid != 0 {
                match query_process_image_name(pid) {
                    Ok(name) => Some(name),
                    Err(ProcessQueryError::AccessDenied) => {
                        return Err(format!(
                            "Target window '{title}' (PID {pid}) belongs to an elevated/protected process (UIPI boundary); input injection refused"
                        ));
                    }
                    Err(ProcessQueryError::Other) => None,
                }
            } else {
                None
            };

            self.guard
                .check_target_metadata(pid, exe_name.as_deref(), &class_name, &title)
        }

        fn check_point_allowed(&self, x: i32, y: i32) -> Result<(), String> {
            let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
            if hwnd.is_null() {
                return Ok(());
            }
            self.check_hwnd_allowed(hwnd)
        }

        fn check_foreground_allowed(&self) -> Result<(), String> {
            let fg = unsafe { GetForegroundWindow() };
            if fg.is_null() {
                return Err("no active foreground window available for keyboard input".to_string());
            }
            self.check_hwnd_allowed(fg)
        }
    }

    enum ProcessQueryError {
        AccessDenied,
        Other,
    }

    fn query_process_image_name(pid: u32) -> Result<String, ProcessQueryError> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if handle.is_null() {
                if GetLastError() == ERROR_ACCESS_DENIED {
                    return Err(ProcessQueryError::AccessDenied);
                }
                return Err(ProcessQueryError::Other);
            }
            let mut buf = vec![0u16; 512];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
            let _ = CloseHandle(handle);
            if ok == 0 || size == 0 {
                return Err(ProcessQueryError::Other);
            }
            let os = OsString::from_wide(&buf[..size as usize]);
            Ok(os.to_string_lossy().into_owned())
        }
    }

    fn read_window_text(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if written <= 0 {
                return String::new();
            }
            OsString::from_wide(&buf[..written as usize])
                .to_string_lossy()
                .into_owned()
        }
    }

    fn read_window_class(hwnd: HWND) -> String {
        unsafe {
            let mut buf = [0u16; 256];
            let written = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if written <= 0 {
                return String::new();
            }
            OsString::from_wide(&buf[..written as usize])
                .to_string_lossy()
                .into_owned()
        }
    }

    fn virtual_screen_bounds() -> (i32, i32, i32, i32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            (vx, vy, vw, vh)
        }
    }

    fn normalize_virtual_coords(x: i32, y: i32) -> (i32, i32) {
        let (vx, vy, vw, vh) = virtual_screen_bounds();
        let nx = (((i64::from(x) - i64::from(vx)) * 65_535) / i64::from((vw - 1).max(1)))
            .clamp(0, 65_535) as i32;
        let ny = (((i64::from(y) - i64::from(vy)) * 65_535) / i64::from((vh - 1).max(1)))
            .clamp(0, 65_535) as i32;
        (nx, ny)
    }

    fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent != inputs.len() as u32 {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "Win32 SendInput dispatched {sent}/{} events (GetLastError={err}; possible UIPI elevation boundary)",
                inputs.len()
            ));
        }
        Ok(())
    }

    fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn map_key_name_to_vk(name: &str) -> Result<(u16, bool), String> {
        let lower = name.trim().to_ascii_lowercase();
        let (vk, extended) = match lower.as_str() {
            "ctrl" | "control" => (VK_CONTROL, false),
            "alt" | "menu" => (VK_MENU, false),
            "shift" => (VK_SHIFT, false),
            "win" | "meta" | "super" | "cmd" => (VK_LWIN, true),
            "enter" | "return" => (VK_RETURN, false),
            "tab" => (VK_TAB, false),
            "esc" | "escape" => (VK_ESCAPE, false),
            "space" => (VK_SPACE, false),
            "backspace" | "bs" => (VK_BACK, false),
            "delete" | "del" => (VK_DELETE, true),
            "home" => (VK_HOME, true),
            "end" => (VK_END, true),
            "pageup" | "pgup" => (VK_PRIOR, true),
            "pagedown" | "pgdn" => (VK_NEXT, true),
            "up" => (VK_UP, true),
            "down" => (VK_DOWN, true),
            "left" => (VK_LEFT, true),
            "right" => (VK_RIGHT, true),
            s if s.starts_with('f') && s.len() <= 3 => {
                let num = s[1..]
                    .parse::<u16>()
                    .map_err(|_| format!("unsupported key name '{name}'"))?;
                if (1..=12).contains(&num) {
                    (VK_F1 + (num - 1), false)
                } else {
                    return Err(format!("unsupported function key '{name}'"));
                }
            }
            s if s.len() == 1 => {
                let b = s.as_bytes()[0];
                if b.is_ascii_lowercase() {
                    (u16::from(b.to_ascii_uppercase()), false)
                } else if b.is_ascii_digit() {
                    (u16::from(b), false)
                } else {
                    return Err(format!("unsupported hotkey character '{name}'"));
                }
            }
            _ => return Err(format!("unsupported hotkey name '{name}'")),
        };
        Ok((vk, extended))
    }

    fn inspect_uia_tree_powershell(
        hwnd: u64,
        max_depth: usize,
        max_nodes: usize,
    ) -> Option<Vec<UiTreeNode>> {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
$root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]::new({hwnd}))
if ($null -eq $root) {{ Write-Output '[]'; exit 0 }}
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
$nodes = New-Object System.Collections.Generic.List[object]
$queue = New-Object System.Collections.Generic.Queue[object]
$queue.Enqueue(@{{ el = $root; depth = 0 }})
$idx = 0
while ($queue.Count -gt 0 -and $nodes.Count -lt {max_nodes}) {{
    $item = $queue.Dequeue()
    $el = $item.el
    $d = $item.depth
    try {{
        $c = $el.Current
        $rect = $c.BoundingRectangle
        $x = if ([double]::IsInfinity($rect.X) -or [double]::IsNaN($rect.X)) {{ 0 }} else {{ [int][Math]::Round($rect.X) }}
        $y = if ([double]::IsInfinity($rect.Y) -or [double]::IsNaN($rect.Y)) {{ 0 }} else {{ [int][Math]::Round($rect.Y) }}
        $w = if ([double]::IsInfinity($rect.Width) -or [double]::IsNaN($rect.Width)) {{ 0 }} else {{ [int][Math]::Round($rect.Width) }}
        $h = if ([double]::IsInfinity($rect.Height) -or [double]::IsNaN($rect.Height)) {{ 0 }} else {{ [int][Math]::Round($rect.Height) }}
        $idx++
        $nodes.Add([PSCustomObject]@{{
            id = "u$idx"
            control_type = ($c.ControlType.ProgrammaticName -replace '^ControlType\.', '')
            name = [string]$c.Name
            automation_id = [string]$c.AutomationId
            value = ''
            enabled = [bool]$c.IsEnabled
            x = $x
            y = $y
            width = $w
            height = $h
            depth = [int]$d
        }})
        if ($d -lt {max_depth}) {{
            $child = $walker.GetFirstChild($el)
            while ($null -ne $child -and $nodes.Count + $queue.Count -lt {max_nodes}) {{
                $queue.Enqueue(@{{ el = $child; depth = ($d + 1) }})
                $child = $walker.GetNextSibling($child)
            }}
        }}
    }} catch {{}}
}}
ConvertTo-Json -InputObject @($nodes) -Compress
"#
        );

        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        // Drain stdout concurrently on a background thread so large UIA JSON never fills the OS pipe.
        let mut stdout_pipe = child.stdout.take()?;
        let reader_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + UIA_POWERSHELL_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let pid = child.id();
                        let _ = std::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break None,
            }
        };

        let bytes = reader_handle.join().ok()?;
        let status = status?;
        if !status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&bytes);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return None;
        }
        serde_json::from_str::<Vec<UiTreeNode>>(trimmed).ok()
    }

    fn inspect_win32_child_tree(hwnd: HWND, max_nodes: usize) -> Vec<UiTreeNode> {
        struct Collector {
            nodes: Vec<UiTreeNode>,
            max_nodes: usize,
        }
        unsafe extern "system" fn enum_child_proc(child: HWND, lparam: LPARAM) -> BOOL {
            let state = unsafe { &mut *(lparam as *mut Collector) };
            if state.nodes.len() >= state.max_nodes {
                return FALSE;
            }
            if unsafe { IsWindowVisible(child) } == 0 {
                return TRUE;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                let _ = GetWindowRect(child, &mut rect);
            }
            let title = read_window_text(child);
            let class_name = read_window_class(child);
            let enabled = unsafe { IsWindowEnabled(child) != 0 };
            let idx = state.nodes.len() + 1;
            state.nodes.push(UiTreeNode {
                id: format!("w{idx}"),
                control_type: class_name,
                name: title,
                automation_id: format!("0x{:x}", child as usize),
                value: String::new(),
                enabled,
                x: rect.left,
                y: rect.top,
                width: (rect.right - rect.left).max(0),
                height: (rect.bottom - rect.top).max(0),
                depth: 1,
            });
            TRUE
        }

        let mut collector = Collector {
            nodes: Vec::new(),
            max_nodes,
        };
        unsafe {
            let _ = EnumChildWindows(
                hwnd,
                Some(enum_child_proc),
                (&mut collector as *mut Collector) as LPARAM,
            );
        }
        collector.nodes
    }

    impl DesktopBackend for WindowsDesktopBackend {
        fn backend_name(&self) -> &'static str {
            "windows_win32_uia"
        }

        fn is_available(&self) -> (bool, Option<String>) {
            (
                true,
                Some("Windows native Win32 + UI Automation desktop backend ready".to_string()),
            )
        }

        fn anti_self_approval(&self) -> &AntiSelfApprovalGuard {
            &self.guard
        }

        fn capture_screenshot(
            &self,
            region: Option<ScreenRect>,
            max_width: Option<u32>,
        ) -> Result<DesktopCapture, String> {
            let (vx, vy, vw, vh) = virtual_screen_bounds();
            let (src_x, src_y, cap_w, cap_h) = match region {
                Some(r) => (
                    r.x,
                    r.y,
                    r.width.clamp(1, vw as u32) as i32,
                    r.height.clamp(1, vh as u32) as i32,
                ),
                None => (vx, vy, vw, vh),
            };

            let bgra = unsafe {
                let screen_dc = GetDC(null_mut());
                if screen_dc.is_null() {
                    return Err("Win32 GetDC(NULL) failed".to_string());
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    let _ = ReleaseDC(null_mut(), screen_dc);
                    return Err("Win32 CreateCompatibleDC failed".to_string());
                }
                let bitmap = CreateCompatibleBitmap(screen_dc, cap_w, cap_h);
                if bitmap.is_null() {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(null_mut(), screen_dc);
                    return Err("Win32 CreateCompatibleBitmap failed".to_string());
                }

                let old_obj = SelectObject(mem_dc, bitmap);
                let blit_ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    cap_w,
                    cap_h,
                    screen_dc,
                    src_x,
                    src_y,
                    SRCCOPY | CAPTUREBLT,
                );

                let mut bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: cap_w,
                        biHeight: -cap_h, // Top-down DIB
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        biSizeImage: 0,
                        biXPelsPerMeter: 0,
                        biYPelsPerMeter: 0,
                        biClrUsed: 0,
                        biClrImportant: 0,
                    },
                    bmiColors: [std::mem::zeroed()],
                };

                let mut pixels = vec![0u8; (cap_w as usize) * (cap_h as usize) * 4];
                let lines = if blit_ok != 0 {
                    GetDIBits(
                        mem_dc,
                        bitmap,
                        0,
                        cap_h as u32,
                        pixels.as_mut_ptr().cast(),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    )
                } else {
                    0
                };

                let _ = SelectObject(mem_dc, old_obj);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(null_mut(), screen_dc);

                if blit_ok == 0 || lines == 0 {
                    return Err("Win32 BitBlt/GetDIBits screenshot capture failed".to_string());
                }
                pixels
            };

            let (img_w, img_h, rgb) =
                downscale_bgra_to_rgb(&bgra, cap_w as u32, cap_h as u32, max_width);
            let png_bytes = encode_rgb_png(img_w, img_h, &rgb)?;
            Ok(DesktopCapture {
                png_bytes,
                image_width: img_w,
                image_height: img_h,
                virtual_x: src_x,
                virtual_y: src_y,
                virtual_width: cap_w as u32,
                virtual_height: cap_h as u32,
            })
        }

        fn list_windows(&self) -> Result<Vec<DesktopWindowInfo>, String> {
            struct EnumState<'a> {
                guard: &'a AntiSelfApprovalGuard,
                fg: HWND,
                out: Vec<DesktopWindowInfo>,
            }

            unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
                let state = unsafe { &mut *(lparam as *mut EnumState<'_>) };
                if unsafe { IsWindowVisible(hwnd) } == 0 {
                    return TRUE;
                }
                let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
                if (ex_style & WS_EX_TOOLWINDOW) != 0 {
                    return TRUE;
                }
                let title = read_window_text(hwnd);
                if title.trim().is_empty() {
                    return TRUE;
                }
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut rect);
                }
                let width = rect.right - rect.left;
                let height = rect.bottom - rect.top;
                if width <= 0 || height <= 0 {
                    return TRUE;
                }

                let mut pid = 0u32;
                unsafe {
                    GetWindowThreadProcessId(hwnd, &mut pid);
                }
                let class_name = read_window_class(hwnd);
                let exe = query_process_image_name(pid).ok();
                let is_protected = state
                    .guard
                    .check_target_metadata(pid, exe.as_deref(), &class_name, &title)
                    .is_err();

                state.out.push(DesktopWindowInfo {
                    hwnd: hwnd as usize as u64,
                    pid,
                    title,
                    class_name,
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    is_foreground: hwnd == state.fg,
                    is_protected,
                });
                TRUE
            }

            let fg = unsafe { GetForegroundWindow() };
            let mut state = EnumState {
                guard: &self.guard,
                fg,
                out: Vec::new(),
            };
            unsafe {
                let _ = EnumWindows(
                    Some(enum_proc),
                    (&mut state as *mut EnumState<'_>) as LPARAM,
                );
            }
            Ok(state.out)
        }

        fn inspect_ui_tree(
            &self,
            hwnd: Option<u64>,
            max_depth: usize,
            max_nodes: usize,
        ) -> Result<UiTreeSnapshot, String> {
            let target_hwnd: HWND = match hwnd {
                Some(h) if h != 0 => h as usize as HWND,
                _ => unsafe { GetForegroundWindow() },
            };
            if target_hwnd.is_null() {
                return Err("no target window handle found for desktop_ui_tree".to_string());
            }
            let window_title = read_window_text(target_hwnd);
            let hwnd_u64 = target_hwnd as usize as u64;
            let depth = max_depth.clamp(1, 8);
            let limit = max_nodes.clamp(10, 250);

            if let Some(nodes) = inspect_uia_tree_powershell(hwnd_u64, depth, limit)
                && !nodes.is_empty()
            {
                return Ok(UiTreeSnapshot {
                    source: "windows_ui_automation".to_string(),
                    hwnd: hwnd_u64,
                    window_title,
                    nodes,
                });
            }

            let nodes = inspect_win32_child_tree(target_hwnd, limit);
            Ok(UiTreeSnapshot {
                source: "win32_child_windows".to_string(),
                hwnd: hwnd_u64,
                window_title,
                nodes,
            })
        }

        fn click(
            &self,
            x: i32,
            y: i32,
            button: DesktopMouseButton,
            clicks: u8,
        ) -> Result<(), String> {
            self.check_point_allowed(x, y)?;
            let (nx, ny) = normalize_virtual_coords(x, y);
            let (down_flag, up_flag) = match button {
                DesktopMouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                DesktopMouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                DesktopMouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            };

            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let mut batch = Vec::with_capacity(1 + usize::from(clicks.clamp(1, 3)) * 2);
            batch.push(mouse_input(nx, ny, 0, move_flags));
            for _ in 0..clicks.clamp(1, 3) {
                batch.push(mouse_input(nx, ny, 0, down_flag | move_flags));
                batch.push(mouse_input(nx, ny, 0, up_flag | move_flags));
            }
            send_inputs(&batch)
        }

        fn drag(
            &self,
            from_x: i32,
            from_y: i32,
            to_x: i32,
            to_y: i32,
            button: DesktopMouseButton,
            steps: u8,
        ) -> Result<(), String> {
            self.check_point_allowed(from_x, from_y)?;
            self.check_point_allowed(to_x, to_y)?;

            let (down_flag, up_flag) = match button {
                DesktopMouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                DesktopMouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                DesktopMouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            };
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let (sx, sy) = normalize_virtual_coords(from_x, from_y);
            send_inputs(&[
                mouse_input(sx, sy, 0, move_flags),
                mouse_input(sx, sy, 0, down_flag | move_flags),
            ])?;

            let total_steps = steps.clamp(2, 30);
            for step in 1..=total_steps {
                let ix = from_x + ((to_x - from_x) * i32::from(step)) / i32::from(total_steps);
                let iy = from_y + ((to_y - from_y) * i32::from(step)) / i32::from(total_steps);
                if let Err(err) = self.check_point_allowed(ix, iy) {
                    let (cx, cy) = normalize_virtual_coords(ix, iy);
                    let _ = send_inputs(&[mouse_input(cx, cy, 0, up_flag | move_flags)]);
                    return Err(err);
                }
                let (nx, ny) = normalize_virtual_coords(ix, iy);
                send_inputs(&[mouse_input(nx, ny, 0, move_flags)])?;
                std::thread::sleep(Duration::from_millis(8));
            }

            let (ex, ey) = normalize_virtual_coords(to_x, to_y);
            send_inputs(&[mouse_input(ex, ey, 0, up_flag | move_flags)])
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            self.check_foreground_allowed()?;
            let mut batch = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                batch.push(key_input(0, unit, KEYEVENTF_UNICODE));
                batch.push(key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
            send_inputs(&batch)
        }

        fn hotkey(&self, keys: &[String]) -> Result<(), String> {
            if keys.is_empty() {
                return Err("desktop_hotkey requires at least one key".to_string());
            }
            let normalized: Vec<String> =
                keys.iter().map(|k| k.trim().to_ascii_lowercase()).collect();
            let has_ctrl = normalized.iter().any(|k| k == "ctrl" || k == "control");
            let has_alt = normalized.iter().any(|k| k == "alt" || k == "menu");
            let has_esc = normalized.iter().any(|k| k == "esc" || k == "escape");
            let has_del = normalized.iter().any(|k| k == "del" || k == "delete");
            if has_ctrl && has_alt && (has_esc || has_del) {
                return Err(
                    "desktop_hotkey refuses reserved system/emergency-stop combinations (Ctrl+Alt+Esc / Ctrl+Alt+Del)"
                        .to_string(),
                );
            }

            self.check_foreground_allowed()?;

            let mut mapped = Vec::with_capacity(keys.len());
            for k in keys {
                mapped.push(map_key_name_to_vk(k)?);
            }

            let mut batch = Vec::with_capacity(mapped.len() * 2);
            for &(vk, ext) in &mapped {
                let flags = if ext { KEYEVENTF_EXTENDEDKEY } else { 0 };
                batch.push(key_input(vk, 0, flags));
            }
            for &(vk, ext) in mapped.iter().rev() {
                let flags = KEYEVENTF_KEYUP | if ext { KEYEVENTF_EXTENDEDKEY } else { 0 };
                batch.push(key_input(vk, 0, flags));
            }
            send_inputs(&batch)
        }

        fn scroll(
            &self,
            x: Option<i32>,
            y: Option<i32>,
            delta_x: i32,
            delta_y: i32,
        ) -> Result<(), String> {
            let mut batch = Vec::new();
            if let (Some(px), Some(py)) = (x, y) {
                self.check_point_allowed(px, py)?;
                let (nx, ny) = normalize_virtual_coords(px, py);
                batch.push(mouse_input(
                    nx,
                    ny,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
            } else {
                self.check_foreground_allowed()?;
            }

            if delta_y != 0 {
                let wheel = delta_y.clamp(-20, 20) * (WHEEL_DELTA as i32);
                batch.push(mouse_input(0, 0, wheel as u32, MOUSEEVENTF_WHEEL));
            }
            if delta_x != 0 {
                let wheel = delta_x.clamp(-20, 20) * (WHEEL_DELTA as i32);
                batch.push(mouse_input(0, 0, wheel as u32, MOUSEEVENTF_HWHEEL));
            }
            send_inputs(&batch)
        }

        fn focus_window(&self, hwnd: u64) -> Result<(), String> {
            if hwnd == 0 {
                return Err("hwnd must be a non-zero window handle".to_string());
            }
            let handle = hwnd as usize as HWND;
            self.check_hwnd_allowed(handle)?;
            unsafe {
                if IsIconic(handle) != 0 {
                    let _ = ShowWindow(handle, SW_RESTORE);
                }
                let ok = SetForegroundWindow(handle);
                if ok == 0 {
                    return Err(format!(
                        "Win32 SetForegroundWindow failed for hwnd 0x{hwnd:x} (OS focus lock or invalid window)"
                    ));
                }
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_backend::EmergencyStopHotkeyGuard;
#[cfg(windows)]
pub use windows_backend::WindowsDesktopBackend;
