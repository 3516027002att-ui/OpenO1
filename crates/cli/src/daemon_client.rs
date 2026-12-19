use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const DISCOVERY_FILE_NAME: &str = "daemon.json";
const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed subset of `~/.openo1/daemon.json`.
#[derive(Debug, Clone)]
pub struct DiscoveryInfo {
    pub pid: u64,
    pub base_url: String,
    pub token: String,
    pub api_version: String,
    pub started_at_ms: u64,
    pub path: PathBuf,
}

pub fn resolve_home_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if let Some(home) = std::env::var_os("OPENO1_HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && !profile.is_empty()
        {
            return PathBuf::from(profile).join(".openo1");
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".openo1");
    }
    PathBuf::from(".openo1")
}

pub fn read_discovery_info(home_dir: &Path) -> anyhow::Result<DiscoveryInfo> {
    let path = home_dir.join(DISCOVERY_FILE_NAME);
    let raw = fs::read_to_string(&path).with_context(|| {
        format!(
            "openo1d does not appear to be running (could not read {})",
            path.display()
        )
    })?;
    let val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;

    let pid = val
        .get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("missing numeric `pid` in {}", path.display()))?;
    let base_url = val
        .get("base_url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing string `base_url` in {}", path.display()))?
        .to_string();
    let token = val
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing string `token` in {}", path.display()))?
        .to_string();
    let api_version = val
        .get("api_version")
        .and_then(Value::as_str)
        .unwrap_or("v1")
        .to_string();
    let started_at_ms = val
        .get("started_at_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Ok(DiscoveryInfo {
        pid,
        base_url,
        token,
        api_version,
        started_at_ms,
        path,
    })
}

pub struct DaemonLaunchOptions {
    pub home: Option<PathBuf>,
    pub port: u16,
    pub allow_origins: Vec<String>,
    pub no_dream: bool,
    pub no_hotkey: bool,
}

/// Locates the sibling `openo1d` binary (falling back to `PATH`) and runs it in the foreground.
pub async fn launch_daemon_process(opts: DaemonLaunchOptions) -> anyhow::Result<ExitCode> {
    let bin = resolve_openo1d_binary();
    let mut cmd = tokio::process::Command::new(&bin);
    if opts.port != 0 {
        cmd.arg("--port").arg(opts.port.to_string());
    }
    if let Some(ref home) = opts.home {
        cmd.arg("--home").arg(home);
    }
    for origin in &opts.allow_origins {
        cmd.arg("--allow-origin").arg(origin);
    }
    if opts.no_dream {
        cmd.arg("--no-dream");
    }
    if opts.no_hotkey {
        cmd.arg("--no-hotkey");
    }

    let status = cmd.status().await.with_context(|| {
        format!(
            "failed to launch daemon binary '{}'; ensure `openo1d` is built or on PATH",
            bin.display()
        )
    })?;
    if status.success() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(
            status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(1),
        ))
    }
}

fn resolve_openo1d_binary() -> PathBuf {
    let bin_name = if cfg!(windows) {
        "openo1d.exe"
    } else {
        "openo1d"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(bin_name)
}

pub struct LoopbackHttpResponse {
    pub status: u16,
    pub body: Value,
}

/// Executes a single authenticated loopback HTTP/1.1 JSON request against `openo1d`.
pub async fn request_daemon_json(
    discovery: &DiscoveryInfo,
    method: &str,
    path: &str,
    json_body: Option<&Value>,
) -> anyhow::Result<LoopbackHttpResponse> {
    let (connect_addr, host_header) = parse_loopback_base_url(&discovery.base_url)?;
    let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&connect_addr))
        .await
        .with_context(|| format!("timed out connecting to openo1d at {connect_addr}"))?
        .with_context(|| {
            format!(
                "failed to connect to openo1d at {connect_addr} (stale {}?)",
                discovery.path.display()
            )
        })?;

    let payload_bytes = match json_body {
        Some(v) => serde_json::to_vec(v).context("failed to encode JSON request body")?,
        None => Vec::new(),
    };

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\n",
        discovery.token
    );
    if !payload_bytes.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload_bytes.len()));
    }
    req.push_str("\r\n");

    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        if !payload_bytes.is_empty() {
            stream.write_all(&payload_bytes).await?;
        }
        stream.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .context("timed out sending HTTP request to openo1d")?
    .context("failed sending HTTP request to openo1d")?;

    let mut raw = Vec::new();
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut buf = [0u8; 8192];
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if raw.len().saturating_add(n) > MAX_HTTP_RESPONSE_BYTES {
                return Err(std::io::Error::other(
                    "HTTP response exceeded maximum size limit",
                ));
            }
            raw.extend_from_slice(&buf[..n]);
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .context("timed out reading HTTP response from openo1d")?
    .context("failed reading HTTP response from openo1d")?;

    parse_http_json_response(&raw)
}

fn parse_loopback_base_url(base_url: &str) -> anyhow::Result<(String, String)> {
    let rest = base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("unsupported daemon base_url '{base_url}': expected http://"))?;
    if rest.contains('/') || rest.contains('@') {
        bail!("invalid daemon base_url '{base_url}'");
    }

    let (host, port) = if rest.starts_with('[') {
        let close = rest
            .find(']')
            .ok_or_else(|| anyhow!("malformed IPv6 host in '{base_url}'"))?;
        let host = &rest[..=close];
        let port_str = rest[close + 1..]
            .strip_prefix(':')
            .ok_or_else(|| anyhow!("missing port in daemon base_url '{base_url}'"))?;
        let port: u16 = port_str
            .parse()
            .with_context(|| format!("invalid port in '{base_url}'"))?;
        (host, port)
    } else {
        let (host, port_str) = rest
            .split_once(':')
            .ok_or_else(|| anyhow!("missing port in daemon base_url '{base_url}'"))?;
        let port: u16 = port_str
            .parse()
            .with_context(|| format!("invalid port in '{base_url}'"))?;
        (host, port)
    };

    let host_lower = host.to_ascii_lowercase();
    if !matches!(host_lower.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        bail!("refusing to connect to non-loopback daemon host '{host}'");
    }

    let addr = format!("{host_lower}:{port}");
    Ok((addr.clone(), addr))
}

fn parse_http_json_response(raw: &[u8]) -> anyhow::Result<LoopbackHttpResponse> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response: missing header terminator"))?;
    let header_text = std::str::from_utf8(&raw[..header_end])
        .context("HTTP response headers are not valid UTF-8")?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("empty HTTP response status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line '{status_line}'"))?
        .parse()
        .with_context(|| format!("invalid HTTP status code in '{status_line}'"))?;

    let mut is_chunked = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        }
    }

    let body_slice = &raw[header_end + 4..];
    let decoded_body = if is_chunked {
        decode_chunked_body(body_slice)?
    } else {
        body_slice.to_vec()
    };

    let body: Value = if decoded_body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&decoded_body)
            .context("failed to parse JSON response from openo1d")?
    };

    Ok(LoopbackHttpResponse { status, body })
}

fn decode_chunked_body(mut slice: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = slice
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("malformed chunked HTTP body: missing size line"))?;
        let size_line =
            std::str::from_utf8(&slice[..crlf]).context("invalid UTF-8 in HTTP chunk size")?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid HTTP chunk length '{size_hex}'"))?;
        slice = &slice[crlf + 2..];
        if chunk_len == 0 {
            break;
        }
        let Some(needed) = chunk_len.checked_add(2) else {
            bail!("HTTP chunk length overflow");
        };
        if slice.len() < needed {
            bail!("truncated chunked HTTP body");
        }
        if &slice[chunk_len..needed] != b"\r\n" {
            bail!("malformed chunked HTTP body: missing chunk CRLF terminator");
        }
        out.extend_from_slice(&slice[..chunk_len]);
        slice = &slice[needed..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loopback_base_urls_and_rejects_remote_hosts() {
        let (addr, host) = parse_loopback_base_url("http://127.0.0.1:54321").unwrap();
        assert_eq!(addr, "127.0.0.1:54321");
        assert_eq!(host, "127.0.0.1:54321");

        let (v6_addr, _) = parse_loopback_base_url("http://[::1]:18765/").unwrap();
        assert_eq!(v6_addr, "[::1]:18765");

        assert!(parse_loopback_base_url("http://evil.example.com:8080").is_err());
        assert!(parse_loopback_base_url("https://127.0.0.1:8080").is_err());
    }

    #[test]
    fn parses_plain_and_chunked_http_json_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}";
        let resp = parse_http_json_response(plain).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body["status"], "ok");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"ok\":t\r\n5\r\nrue}\n\r\n0\r\n\r\n";
        let resp2 = parse_http_json_response(chunked).unwrap();
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body["ok"], true);
    }
}
