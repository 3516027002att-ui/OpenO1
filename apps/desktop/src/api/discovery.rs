//! Daemon discovery via `<OPENO1_HOME>/daemon.json` (API §1).
//!
//! The client never scans the disk for other discovery files and never sends
//! the token anywhere except the validated loopback base URL.

use std::env;
use std::fs;
use std::path::PathBuf;

use crate::api::dto::DaemonInfo;
use crate::api::error::ApiError;

/// Validated daemon endpoint. The token lives only in this process's memory.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub base_url: String,
    pub token: String,
    pub pid: u32,
    pub started_at_ms: u64,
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
        _ => Err(ApiError::Discovery(
            "无法解析主目录（USERPROFILE / OPENO1_HOME 均不可用）".into(),
        )),
    }
}

pub fn discovery_path() -> Result<PathBuf, ApiError> {
    Ok(home_dir()?.join("daemon.json"))
}

/// Read and validate `daemon.json`.
pub fn discover() -> Result<Endpoint, ApiError> {
    let path = discovery_path()?;
    let raw = fs::read_to_string(&path)
        .map_err(|e| ApiError::Discovery(format!("{}（{e}）", path.display())))?;
    discover_from_str(&raw)
}

/// Validate already-read discovery JSON (also used by dev scenes).
pub fn discover_from_str(raw: &str) -> Result<Endpoint, ApiError> {
    let info: DaemonInfo = serde_json::from_str(raw)
        .map_err(|e| ApiError::Discovery(format!("daemon.json 解析失败：{e}")))?;

    if info.api_version != "v1" {
        return Err(ApiError::Invalid(format!(
            "不支持的 API 版本 {:?}（仅支持 v1）",
            info.api_version
        )));
    }
    let base_url = validate_base_url(&info.base_url)?;
    if info.token.trim().is_empty() {
        return Err(ApiError::Invalid("daemon.json 缺少 token".into()));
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
    let rest = s.strip_prefix("http://127.0.0.1:").ok_or_else(|| {
        ApiError::Invalid(format!(
            "base_url 必须是 http://127.0.0.1:<port>，实际为 {s:?}"
        ))
    })?;
    let port_part = rest.strip_suffix('/').unwrap_or(rest);
    if port_part.is_empty() || port_part.len() > 5 || !port_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ApiError::Invalid(format!("base_url 端口非法：{s:?}")));
    }
    let port: u32 = port_part
        .parse()
        .map_err(|_| ApiError::Invalid(format!("base_url 端口非法：{s:?}")))?;
    if port == 0 || port > 65535 {
        return Err(ApiError::Invalid(format!("base_url 端口越界：{s:?}")));
    }
    Ok(format!("http://127.0.0.1:{port}"))
}
