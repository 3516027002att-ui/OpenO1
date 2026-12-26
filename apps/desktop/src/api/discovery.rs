//! Daemon discovery via `<OPENO1_HOME>/daemon.json` (API §1).
//!
//! The client never scans the disk for other discovery files and never sends
//! the token anywhere except the validated loopback base URL.

use std::env;
use std::fs;
use std::path::PathBuf;

use crate::api::dto::DaemonInfo;
use crate::api::error::{ApiError, ConnectionIssue};

/// Validated daemon endpoint. The token lives only in this process's memory.
#[derive(Clone)]
pub struct Endpoint {
    pub base_url: String,
    pub token: String,
    pub pid: u32,
    pub started_at_ms: u64,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("pid", &self.pid)
            .field("started_at_ms", &self.started_at_ms)
            .finish_non_exhaustive()
    }
}

/// Only the regular Windows launcher sets this for its new desktop process.
/// Never interpret the environment value itself as text for the user.
pub fn startup_issue() -> Option<ConnectionIssue> {
    match env::var("OPENO1_STARTUP_ISSUE").as_deref() {
        Ok("migration") => Some(ConnectionIssue::Migration),
        Ok("storage") => Some(ConnectionIssue::Storage),
        Ok("startup") => Some(ConnectionIssue::Startup),
        _ => None,
    }
}

/// `<OPENO1_HOME>` resolution, matching `openo1d` (API §1.1) minus `--home`,
/// which the launcher must mirror by setting `OPENO1_HOME` for the desktop app.
pub fn home_dir() -> Result<PathBuf, ApiError> {
    if let Some(v) = env::var_os("OPENO1_HOME") {
        if !v.is_empty() {
            return Ok(PathBuf::from(v));
        }
    }
    #[cfg(windows)]
    let base = env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let base = env::var_os("HOME");

    match base {
        Some(b) if !b.is_empty() => Ok(PathBuf::from(b).join(".openo1")),
        _ => Err(ApiError::Discovery(ConnectionIssue::DataDirectory)),
    }
}

pub fn discovery_path() -> Result<PathBuf, ApiError> {
    Ok(home_dir()?.join("daemon.json"))
}

/// Read and validate `daemon.json`.
pub fn discover() -> Result<Endpoint, ApiError> {
    let path = discovery_path()?;
    let raw = fs::read_to_string(&path).map_err(|err| {
        ApiError::Discovery(match err.kind() {
            std::io::ErrorKind::NotFound => ConnectionIssue::Missing,
            std::io::ErrorKind::InvalidData => ConnectionIssue::InvalidDiscovery,
            _ => ConnectionIssue::Unreadable,
        })
    })?;
    discover_from_str(&raw)
}

/// Validate already-read discovery JSON (also used by dev scenes).
pub fn discover_from_str(raw: &str) -> Result<Endpoint, ApiError> {
    let info: DaemonInfo = serde_json::from_str(raw)
        .map_err(|_| ApiError::Discovery(ConnectionIssue::InvalidDiscovery))?;

    if info.api_version != "v1" {
        return Err(ApiError::Discovery(ConnectionIssue::Incompatible));
    }
    let base_url = validate_base_url(&info.base_url)?;
    if info.token.trim().is_empty() {
        return Err(ApiError::Discovery(ConnectionIssue::InvalidDiscovery));
    }

    Ok(Endpoint {
        base_url,
        token: info.token,
        pid: info.pid,
        started_at_ms: info.started_at_ms,
    })
}

/// Accept exactly `http://127.0.0.1:<port>` (one optional trailing slash).
///
/// Rejects any other host, userinfo, path, query or fragment, so the token can
/// never be sent to a non-loopback address.
pub fn validate_base_url(raw: &str) -> Result<String, ApiError> {
    let s = raw.trim();
    let invalid = || ApiError::Discovery(ConnectionIssue::InvalidDiscovery);
    let rest = s.strip_prefix("http://127.0.0.1:").ok_or_else(invalid)?;
    let port_part = rest.strip_suffix('/').unwrap_or(rest);
    if port_part.is_empty() || port_part.len() > 5 || !port_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let port: u16 = port_part.parse().map_err(|_| invalid())?;
    if port == 0 {
        return Err(invalid());
    }
    Ok(format!("http://127.0.0.1:{port}"))
}
