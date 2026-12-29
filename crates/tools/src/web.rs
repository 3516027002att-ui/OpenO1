use std::collections::BTreeMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::take_bytes_at_char_boundary;
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::LOCATION;
use reqwest::header::USER_AGENT;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::context::ToolError;
use crate::locks::CachedNetworkResponse;
use crate::verification_policy::sha256_hex;

pub const DEFAULT_WEB_TIMEOUT_MS: u64 = 20_000;
pub const MAX_WEB_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ALLOWED_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_HTTP_REDIRECTS: usize = 5;
const OPENO1_USER_AGENT: &str = "OpenO1/0.1 (+https://openo1.local; Personal-Agent)";

/// Post-DNS IP-level SSRF guard blocking loopback, private networks, link-local / cloud IMDS,
/// ULA/multicast IPv6, IPv4-mapped IPv6 bypasses, and `openo1d`'s own daemon loopback port.
#[derive(Debug, Clone)]
pub struct SsrfGuard {
    pub enforce_private_block: bool,
    pub block_daemon_loopback: bool,
    pub daemon_loopback_port: Option<u16>,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
}

impl SsrfGuard {
    pub fn from_policy(policy: &CapabilityPolicy, daemon_loopback_port: Option<u16>) -> Self {
        Self {
            enforce_private_block: policy.enforce_ssrf_guard,
            block_daemon_loopback: policy.block_daemon_loopback,
            daemon_loopback_port,
            allowed_domains: policy.allowed_domains.clone(),
            denied_domains: policy.denied_domains.clone(),
        }
    }

    /// Parses `raw_url`, checks scheme/credentials/domain policy, resolves DNS,
    /// validates every resolved `SocketAddr`, and returns `(parsed_url, host, validated_addrs)`
    /// ready to pin directly into `reqwest::ClientBuilder::resolve_to_addrs` (eliminating DNS rebinding).
    pub async fn validate_and_resolve(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<(Url, String, Vec<SocketAddr>), String> {
        let parsed =
            Url::parse(raw_url.trim()).map_err(|err| format!("invalid URL '{raw_url}': {err}"))?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(format!(
                "blocked URL scheme '{scheme}': only http and https are permitted"
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("blocked URL containing embedded userinfo credentials".to_string());
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| "URL is missing a host".to_string())?
            .trim_matches(|c| c == '[' || c == ']')
            .to_string();
        if host.is_empty() {
            return Err("URL host is empty".to_string());
        }
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| "URL is missing a valid port".to_string())?;

        if !self.is_domain_permitted(&host) {
            return Err(format!("domain '{host}' is blocked by CapabilityPolicy"));
        }
        if self.enforce_private_block && is_blocked_hostname(&host) {
            return Err(format!("SSRF guard blocked internal hostname '{host}'"));
        }

        // Direct IP literal check before DNS lookup (handles IPv4, IPv6, IPv4-mapped IPv6).
        if let Ok(ip) = host.parse::<IpAddr>() {
            let addr = SocketAddr::new(ip, port);
            self.check_socket_addr(addr, &host)?;
            return Ok((parsed, host, vec![addr]));
        }

        let lookup_target = (host.as_str(), port);
        let addrs: Vec<SocketAddr> = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err("DNS resolution cancelled".to_string());
            }
            res = tokio::time::timeout(Duration::from_secs(10), tokio::net::lookup_host(lookup_target)) => {
                match res {
                    Ok(Ok(iter)) => iter.collect(),
                    Ok(Err(err)) => return Err(format!("DNS resolution failed for '{host}': {err}")),
                    Err(_) => return Err(format!("DNS resolution timed out for '{host}'")),
                }
            }
        };

        if addrs.is_empty() {
            return Err(format!("DNS resolution returned no addresses for '{host}'"));
        }

        for &addr in &addrs {
            self.check_socket_addr(addr, &host)?;
        }

        Ok((parsed, host, addrs))
    }

    fn is_domain_permitted(&self, host: &str) -> bool {
        let host_lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let matches_rule = |rule: &str| {
            let r = rule.trim().trim_end_matches('.').to_ascii_lowercase();
            !r.is_empty()
                && (host_lower == r
                    || (host_lower.len() > r.len()
                        && host_lower.ends_with(&r)
                        && host_lower.as_bytes()[host_lower.len() - r.len() - 1] == b'.'))
        };
        if self.denied_domains.iter().any(|r| matches_rule(r)) {
            return false;
        }
        if self.allowed_domains.is_empty() {
            return true;
        }
        self.allowed_domains.iter().any(|r| matches_rule(r))
    }

    pub fn check_url_and_resolved_addrs(
        &self,
        raw_url: &str,
        resolved_addrs: &[SocketAddr],
    ) -> Result<(), String> {
        let parsed =
            Url::parse(raw_url.trim()).map_err(|err| format!("invalid URL '{raw_url}': {err}"))?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(format!(
                "blocked URL scheme '{scheme}': only http and https are permitted"
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("blocked URL containing embedded userinfo credentials".to_string());
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| "URL is missing a host".to_string())?
            .trim_matches(|c| c == '[' || c == ']');
        if host.is_empty() {
            return Err("URL host is empty".to_string());
        }
        if !self.is_domain_permitted(host) {
            return Err(format!("domain '{host}' is blocked by CapabilityPolicy"));
        }
        if self.enforce_private_block && is_blocked_hostname(host) {
            return Err(format!("SSRF guard blocked internal hostname '{host}'"));
        }
        for &addr in resolved_addrs {
            self.check_socket_addr(addr, host)?;
        }
        Ok(())
    }

    pub fn check_socket_addr(&self, addr: SocketAddr, host: &str) -> Result<(), String> {
        let ip = addr.ip();
        if self.block_daemon_loopback
            && is_loopback_ip(ip)
            && self.daemon_loopback_port.is_some_and(|p| p == addr.port())
        {
            return Err(format!(
                "SSRF guard blocked access to OpenO1 daemon loopback port {} (host '{host}')",
                addr.port()
            ));
        }
        if self.enforce_private_block && is_forbidden_ip(ip) {
            return Err(format!(
                "SSRF guard blocked resolved non-public IP {ip} for host '{host}'"
            ));
        }
        Ok(())
    }
}

pub fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "localhost.localdomain"
        || lower == "ip6-localhost"
        || lower == "ip6-loopback"
        || lower == "metadata.google.internal"
        || lower == "metadata.internal"
        || lower == "instance-data"
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                || extract_nat64_ipv4(v6).is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Checks whether `ip` falls into any non-public / private / loopback / link-local / ULA /
/// multicast / reserved / IPv4-mapped-private range (RFC 1918, RFC 6598, RFC 4193, RFC 3927, etc.).
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    // 0.0.0.0/8 (unspecified / "this" network)
    if a == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918)
    if a == 10 {
        return true;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT)
    if a == 100 && (b & 0xc0) == 64 {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local & cloud metadata IMDS 169.254.169.254)
    if a == 169 && b == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918)
    if a == 172 && (b & 0xf0) == 16 {
        return true;
    }
    // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918)
    if a == 192 && b == 168 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking) & 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && ((b & 0xfe) == 18 || (b == 51 && c == 100)) {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return true;
    }
    // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved & broadcast 255.255.255.255)
    if a >= 224 {
        return true;
    }
    false
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
        return true;
    }
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_forbidden_ipv4(mapped);
    }
    if let Some(nat64) = extract_nat64_ipv4(v6) {
        return is_forbidden_ipv4(nat64);
    }
    let segs = v6.segments();
    // IPv4-compatible legacy ::a.b.c.d (all zeros in upper 96 bits)
    if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(embedded);
    }
    // fc00::/7 (Unique Local Address)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10 (Link-local) & fec0::/10 (Deprecated site-local)
    if (segs[0] & 0xffc0) == 0xfe80 || (segs[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // 2001:db8::/32 (Documentation)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return true;
    }
    false
}

fn extract_nat64_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        Some(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ))
    } else {
        None
    }
}

/// Fetches a URL with strict post-DNS IP SSRF validation on the initial request and every
/// redirect hop, pinned socket addresses (preventing DNS rebinding), and streaming body caps.
pub async fn safe_http_fetch(
    raw_url: &str,
    guard: &SsrfGuard,
    max_body_bytes: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(CachedNetworkResponse, Vec<u8>), String> {
    let mut current_url = raw_url.trim().to_string();
    let max_bytes = max_body_bytes.clamp(1024, MAX_ALLOWED_BODY_BYTES);

    for hop in 0..=MAX_HTTP_REDIRECTS {
        let (parsed, host, addrs) = guard.validate_and_resolve(&current_url, cancel).await?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))?;

        let send_fut = client
            .get(parsed.as_str())
            .header(USER_AGENT, OPENO1_USER_AGENT)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,text/markdown,text/plain,application/json;q=0.9,*/*;q=0.5",
            )
            .send();

        let mut resp = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err("web_fetch cancelled".to_string());
            }
            r = send_fut => r.map_err(|err| format!("HTTP request failed for '{current_url}': {err}"))?,
        };

        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_HTTP_REDIRECTS {
                return Err(format!(
                    "exceeded maximum HTTP redirect hops ({MAX_HTTP_REDIRECTS}) starting from '{raw_url}'"
                ));
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(format!(
                    "HTTP redirect {status} missing valid Location header"
                ));
            };
            let next = parsed
                .join(loc)
                .map_err(|err| format!("invalid redirect Location '{loc}': {err}"))?;
            current_url = next.to_string();
            continue;
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();

        if let Some(cl) = resp.content_length()
            && cl as usize > max_bytes
        {
            return Err(format!(
                "response Content-Length ({cl} bytes) exceeds max allowed {max_bytes} bytes"
            ));
        }

        let mut body = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err("web_fetch cancelled while reading body".to_string());
                }
                c = resp.chunk() => c.map_err(|err| format!("error reading response body: {err}"))?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            if body.len().saturating_add(bytes.len()) > max_bytes {
                let remaining = max_bytes.saturating_sub(body.len());
                body.extend_from_slice(&bytes[..remaining]);
                break;
            }
            body.extend_from_slice(&bytes);
        }

        let content_sha256 = sha256_hex(&body);
        let raw_text = String::from_utf8_lossy(&body);
        let lower_ct = content_type.to_ascii_lowercase();
        let (title, extracted_text) = if lower_ct.contains("html") || looks_like_html(&raw_text) {
            html_to_markdown(&raw_text)
        } else {
            (None, raw_text.into_owned())
        };

        let cached = CachedNetworkResponse {
            url: raw_url.trim().to_string(),
            final_url: current_url,
            resolved_addrs: addrs,
            status_code: status.as_u16(),
            content_type,
            title,
            extracted_text,
            raw_bytes_len: body.len(),
            content_sha256,
            fetched_at_ms: now_epoch_ms(),
            fetched_artifact_id: None,
        };
        return Ok((cached, body));
    }

    Err("redirect loop terminated unexpectedly".to_string())
}

fn looks_like_html(text: &str) -> bool {
    let head = text.trim_start();
    let prefix = take_bytes_at_char_boundary(head, 256).to_ascii_lowercase();
    prefix.starts_with("<!doctype html") || prefix.starts_with("<html") || prefix.contains("<body")
}

/// Fast single-pass pure-Rust HTML-to-Markdown/text extractor:
/// strips `<script>`, `<style>`, `<noscript>`, `<svg>`, `<template>`, and comments;
/// converts headings, paragraphs, list items, links, and code blocks; decodes HTML entities.
pub fn html_to_markdown(html: &str) -> (Option<String>, String) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let mut out = String::with_capacity((len / 2).min(128 * 1024));
    let mut title: Option<String> = None;
    let mut in_title = false;
    let mut title_buf = String::new();
    let mut skip_tag: Option<&'static str> = None;
    let mut in_pre = false;
    let mut active_link_href: Option<String> = None;
    let mut link_text_buf = String::new();

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment: <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }

            // Find tag end '>' respecting quotes.
            let Some(tag_end) = find_tag_end(bytes, i + 1) else {
                break;
            };
            let raw_tag = &html[i + 1..tag_end];
            i = tag_end + 1;

            let trimmed = raw_tag.trim();
            if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }

            let is_closing = trimmed.starts_with('/');
            let tag_body = trimmed.trim_start_matches('/').trim_end_matches('/').trim();
            let name_end = tag_body
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(tag_body.len());
            let tag_name = tag_body[..name_end].to_ascii_lowercase();
            let attrs = &tag_body[name_end..];

            if let Some(skip) = skip_tag {
                if is_closing && tag_name == skip {
                    skip_tag = None;
                }
                continue;
            }

            if !is_closing {
                match tag_name.as_str() {
                    "script" => {
                        skip_tag = Some("script");
                        continue;
                    }
                    "style" => {
                        skip_tag = Some("style");
                        continue;
                    }
                    "noscript" => {
                        skip_tag = Some("noscript");
                        continue;
                    }
                    "svg" => {
                        skip_tag = Some("svg");
                        continue;
                    }
                    "template" => {
                        skip_tag = Some("template");
                        continue;
                    }
                    "title" => {
                        in_title = true;
                        title_buf.clear();
                    }
                    "h1" => push_block_prefix(&mut out, "# "),
                    "h2" => push_block_prefix(&mut out, "## "),
                    "h3" => push_block_prefix(&mut out, "### "),
                    "h4" => push_block_prefix(&mut out, "#### "),
                    "h5" => push_block_prefix(&mut out, "##### "),
                    "h6" => push_block_prefix(&mut out, "###### "),
                    "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "tr"
                    | "blockquote" => push_newline(&mut out),
                    "br" => out.push('\n'),
                    "hr" => push_block_prefix(&mut out, "---\n"),
                    "li" => push_block_prefix(&mut out, "- "),
                    "td" | "th" => {
                        if !out.ends_with('\n') && !out.ends_with(' ') && !out.is_empty() {
                            out.push_str(" | ");
                        }
                    }
                    "pre" => {
                        in_pre = true;
                        push_block_prefix(&mut out, "```\n");
                    }
                    "code" if !in_pre => out.push('`'),
                    "a" => {
                        if let Some(href) = extract_html_attr(attrs, "href")
                            && (href.starts_with("http://") || href.starts_with("https://"))
                        {
                            active_link_href = Some(href);
                            link_text_buf.clear();
                        }
                    }
                    _ => {}
                }
            } else {
                match tag_name.as_str() {
                    "title" => {
                        in_title = false;
                        let cleaned = collapse_inline_ws(&decode_html_entities(&title_buf));
                        if !cleaned.is_empty() && title.is_none() {
                            title = Some(cleaned);
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section"
                    | "article" | "li" | "tr" | "blockquote" => push_newline(&mut out),
                    "pre" => {
                        in_pre = false;
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("```\n");
                    }
                    "code" if !in_pre => out.push('`'),
                    "a" => {
                        if let Some(href) = active_link_href.take() {
                            let label = collapse_inline_ws(&link_text_buf);
                            if !label.is_empty() && label != href {
                                out.push_str(&format!("[{label}]({href})"));
                            } else if !label.is_empty() {
                                out.push_str(&label);
                            }
                            link_text_buf.clear();
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        // Plain text slice up to next '<'
        let next_lt = html[i..].find('<').map_or(len, |pos| i + pos);
        let text_chunk = &html[i..next_lt];
        i = next_lt;

        if skip_tag.is_some() {
            continue;
        }

        let decoded = decode_html_entities(text_chunk);
        if in_title {
            title_buf.push_str(&decoded);
            continue;
        }
        if active_link_href.is_some() {
            link_text_buf.push_str(&decoded);
            continue;
        }
        if in_pre {
            out.push_str(&decoded);
        } else {
            append_collapsed_text(&mut out, &decoded);
        }
    }

    let cleaned = normalize_markdown_newlines(&out);
    (title, cleaned)
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn extract_html_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{name}=");
    let pos = lower.find(&needle)?;
    let rest = attrs[pos + needle.len()..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(decode_html_entities(&stripped[..end]))
    } else if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        Some(decode_html_entities(&stripped[..end]))
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(decode_html_entities(&rest[..end]))
    }
}

fn push_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_block_prefix(out: &mut String, prefix: &str) {
    push_newline(out);
    out.push_str(prefix);
}

fn append_collapsed_text(out: &mut String, text: &str) {
    let mut prev_ws = out.is_empty() || out.ends_with([' ', '\n', '\t']);
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
}

fn collapse_inline_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    append_collapsed_text(&mut out, text);
    out.trim().to_string()
}

fn normalize_markdown_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest[1..].find(';')
            && semi <= 12
        {
            let entity = &rest[1..1 + semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &rest[2 + semi..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        "mdash" => Some("—".to_string()),
        "ndash" => Some("–".to_string()),
        "hellip" => Some("…".to_string()),
        "copy" => Some("©".to_string()),
        s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        s if s.starts_with('#') => s[1..]
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        _ => None,
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ============================================================================
// Pluggable SearchProvider abstraction
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(default)]
    pub include_domains: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
}

fn default_max_results() -> usize {
    5
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultItem {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub provider: String,
    pub query: String,
    pub results: Vec<SearchResultItem>,
    pub fetched_at_ms: u64,
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    fn provider_name(&self) -> &str;

    /// Hostname used to partition per-host rate limiting in `ResourceCoordinator`.
    fn endpoint_host(&self) -> &str;

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError>;
}

/// Declarative configuration for building pluggable web search providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum SearchProviderConfig {
    Tavily {
        api_key: String,
        #[serde(default)]
        base_url: Option<String>,
    },
    Brave {
        api_key: String,
        #[serde(default)]
        base_url: Option<String>,
    },
    Exa {
        api_key: String,
        #[serde(default)]
        base_url: Option<String>,
    },
    Searxng {
        base_url: String,
        #[serde(default)]
        api_key: Option<String>,
    },
    /// Optional Keenable provider built strictly on OpenO1's `SsrfGuard`.
    /// Keyless `/v1/search/public` does NOT provide ZDR; never enable silently as default.
    Keenable {
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        disable_cards: Option<bool>,
    },
    GenericHttp {
        name: String,
        endpoint_url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        query_param: Option<String>,
        #[serde(default)]
        results_field: Option<String>,
    },
    DuckDuckGoHtml,
}

impl SearchProviderConfig {
    /// Detects a configured provider from standard environment variables,
    /// falling back to zero-key `DuckDuckGoHtml`.
    pub fn from_env_or_fallback() -> Self {
        if let Ok(key) = std::env::var("TAVILY_API_KEY")
            && !key.trim().is_empty()
        {
            return Self::Tavily {
                api_key: key.trim().to_string(),
                base_url: std::env::var("TAVILY_BASE_URL").ok(),
            };
        }
        if let Ok(key) = std::env::var("BRAVE_API_KEY")
            && !key.trim().is_empty()
        {
            return Self::Brave {
                api_key: key.trim().to_string(),
                base_url: std::env::var("BRAVE_BASE_URL").ok(),
            };
        }
        if let Ok(key) = std::env::var("EXA_API_KEY")
            && !key.trim().is_empty()
        {
            return Self::Exa {
                api_key: key.trim().to_string(),
                base_url: std::env::var("EXA_BASE_URL").ok(),
            };
        }
        if let Ok(base) = std::env::var("SEARXNG_BASE_URL")
            && !base.trim().is_empty()
        {
            return Self::Searxng {
                base_url: base.trim().to_string(),
                api_key: std::env::var("SEARXNG_API_KEY").ok(),
            };
        }
        if let Ok(key) = std::env::var("KEENABLE_API_KEY")
            && !key.trim().is_empty()
        {
            return Self::Keenable {
                api_key: Some(key.trim().to_string()),
                base_url: std::env::var("KEENABLE_BASE_URL").ok(),
                mode: std::env::var("KEENABLE_MODE").ok(),
                disable_cards: env_opt_bool("KEENABLE_DISABLE_CARDS"),
            };
        }
        if env_opt_bool("KEENABLE_PUBLIC_SEARCH") == Some(true) {
            return Self::Keenable {
                api_key: None,
                base_url: std::env::var("KEENABLE_BASE_URL").ok(),
                mode: std::env::var("KEENABLE_MODE").ok(),
                disable_cards: env_opt_bool("KEENABLE_DISABLE_CARDS"),
            };
        }
        Self::DuckDuckGoHtml
    }
}

fn env_opt_bool(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn build_search_provider(config: SearchProviderConfig) -> Arc<dyn SearchProvider> {
    match config {
        SearchProviderConfig::Tavily { api_key, base_url } => {
            Arc::new(TavilySearchProvider::new(api_key, base_url))
        }
        SearchProviderConfig::Brave { api_key, base_url } => {
            Arc::new(BraveSearchProvider::new(api_key, base_url))
        }
        SearchProviderConfig::Exa { api_key, base_url } => {
            Arc::new(ExaSearchProvider::new(api_key, base_url))
        }
        SearchProviderConfig::Searxng { base_url, api_key } => {
            Arc::new(SearxngSearchProvider::new(base_url, api_key))
        }
        SearchProviderConfig::Keenable {
            api_key,
            base_url,
            mode,
            disable_cards,
        } => Arc::new(KeenableSearchProvider::new(
            api_key,
            base_url,
            mode,
            disable_cards,
        )),
        SearchProviderConfig::GenericHttp {
            name,
            endpoint_url,
            method,
            headers,
            query_param,
            results_field,
        } => Arc::new(GenericHttpSearchProvider::new(
            name,
            endpoint_url,
            method,
            headers,
            query_param,
            results_field,
        )),
        SearchProviderConfig::DuckDuckGoHtml => Arc::new(DuckDuckGoHtmlProvider),
    }
}

fn host_from_url_or_default(url: &str, default: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| default.to_string())
}

async fn build_pinned_client(
    endpoint_url: &str,
    guard: &SsrfGuard,
    allow_configured_private: bool,
    cancel: &CancellationToken,
) -> Result<(Client, Url), ToolError> {
    let mut effective_guard = guard.clone();
    if allow_configured_private {
        // User-configured local SearXNG/proxy may live on LAN, but NEVER allow openo1d daemon port!
        effective_guard.enforce_private_block = false;
    }
    let (parsed, host, addrs) = effective_guard
        .validate_and_resolve(endpoint_url, cancel)
        .await
        .map_err(ToolError::RespondToModel)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(DEFAULT_WEB_TIMEOUT_MS))
        .connect_timeout(Duration::from_secs(10))
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|err| ToolError::RespondToModel(format!("failed to build HTTP client: {err}")))?;
    Ok((client, parsed))
}

pub struct TavilySearchProvider {
    api_key: String,
    endpoint: String,
    host: String,
}

impl TavilySearchProvider {
    pub fn new(api_key: String, base_url: Option<String>) -> Self {
        let base = base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://api.tavily.com".to_string());
        let endpoint = format!("{}/search", base.trim_end_matches('/'));
        let host = host_from_url_or_default(&endpoint, "api.tavily.com");
        Self {
            api_key,
            endpoint,
            host,
        }
    }
}

#[async_trait]
impl SearchProvider for TavilySearchProvider {
    fn provider_name(&self) -> &str {
        "tavily"
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, url) = build_pinned_client(&self.endpoint, guard, false, cancel).await?;
        let mut body = json!({
            "api_key": self.api_key,
            "query": req.query,
            "max_results": req.max_results.clamp(1, 15),
            "search_depth": "basic",
        });
        if let Some(topic) = &req.topic {
            body["topic"] = json!(topic);
        }
        if !req.include_domains.is_empty() {
            body["include_domains"] = json!(req.include_domains);
        }
        if !req.exclude_domains.is_empty() {
            body["exclude_domains"] = json!(req.exclude_domains);
        }

        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = client.post(url).header(USER_AGENT, OPENO1_USER_AGENT).json(&body).send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("tavily request failed: {e}")))?
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ToolError::RespondToModel(format!(
                "tavily search failed with HTTP {status}: {}",
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::RespondToModel(format!("invalid tavily JSON response: {e}")))?;
        let results = extract_generic_results(&val, "results", req.max_results);
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

pub struct BraveSearchProvider {
    api_key: String,
    endpoint: String,
    host: String,
}

impl BraveSearchProvider {
    pub fn new(api_key: String, base_url: Option<String>) -> Self {
        let base = base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://api.search.brave.com/res/v1/web/search".to_string());
        let host = host_from_url_or_default(&base, "api.search.brave.com");
        Self {
            api_key,
            endpoint: base,
            host,
        }
    }
}

#[async_trait]
impl SearchProvider for BraveSearchProvider {
    fn provider_name(&self) -> &str {
        "brave"
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, mut url) = build_pinned_client(&self.endpoint, guard, false, cancel).await?;
        url.query_pairs_mut()
            .append_pair("q", &req.query)
            .append_pair("count", &req.max_results.clamp(1, 15).to_string());

        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = client
                .get(url)
                .header(USER_AGENT, OPENO1_USER_AGENT)
                .header("Accept", "application/json")
                .header("X-Subscription-Token", &self.api_key)
                .send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("brave request failed: {e}")))?
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ToolError::RespondToModel(format!(
                "brave search failed with HTTP {status}: {}",
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::RespondToModel(format!("invalid brave JSON response: {e}")))?;
        let web_results = val.get("web").unwrap_or(&val);
        let results = extract_generic_results(web_results, "results", req.max_results);
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

pub struct ExaSearchProvider {
    api_key: String,
    endpoint: String,
    host: String,
}

impl ExaSearchProvider {
    pub fn new(api_key: String, base_url: Option<String>) -> Self {
        let base = base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://api.exa.ai".to_string());
        let endpoint = format!("{}/search", base.trim_end_matches('/'));
        let host = host_from_url_or_default(&endpoint, "api.exa.ai");
        Self {
            api_key,
            endpoint,
            host,
        }
    }
}

#[async_trait]
impl SearchProvider for ExaSearchProvider {
    fn provider_name(&self) -> &str {
        "exa"
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, url) = build_pinned_client(&self.endpoint, guard, false, cancel).await?;
        let mut body = json!({
            "query": req.query,
            "numResults": req.max_results.clamp(1, 15),
            "contents": { "highlights": true }
        });
        if !req.include_domains.is_empty() {
            body["includeDomains"] = json!(req.include_domains);
        }
        if !req.exclude_domains.is_empty() {
            body["excludeDomains"] = json!(req.exclude_domains);
        }

        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = client
                .post(url)
                .header(USER_AGENT, OPENO1_USER_AGENT)
                .header("x-api-key", &self.api_key)
                .json(&body)
                .send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("exa request failed: {e}")))?
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ToolError::RespondToModel(format!(
                "exa search failed with HTTP {status}: {}",
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::RespondToModel(format!("invalid exa JSON response: {e}")))?;
        let results = extract_generic_results(&val, "results", req.max_results);
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

pub struct SearxngSearchProvider {
    endpoint: String,
    api_key: Option<String>,
    host: String,
}

impl SearxngSearchProvider {
    pub fn new(base_url: String, api_key: Option<String>) -> Self {
        let trimmed = base_url.trim_end_matches('/');
        let endpoint = if trimmed.ends_with("/search") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/search")
        };
        let host = host_from_url_or_default(&endpoint, "searxng.local");
        Self {
            endpoint,
            api_key,
            host,
        }
    }
}

#[async_trait]
impl SearchProvider for SearxngSearchProvider {
    fn provider_name(&self) -> &str {
        "searxng"
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, mut url) = build_pinned_client(&self.endpoint, guard, true, cancel).await?;
        url.query_pairs_mut()
            .append_pair("q", &req.query)
            .append_pair("format", "json");
        let mut builder = client.get(url).header(USER_AGENT, OPENO1_USER_AGENT);
        if let Some(key) = &self.api_key {
            builder = builder.header("Authorization", format!("Bearer {key}"));
        }
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = builder.send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("searxng request failed: {e}")))?
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ToolError::RespondToModel(format!(
                "searxng search failed with HTTP {status}: {}",
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = resp.json().await.map_err(|e| {
            ToolError::RespondToModel(format!("invalid searxng JSON response: {e}"))
        })?;
        let results = extract_generic_results(&val, "results", req.max_results);
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

/// Lightweight Keenable search provider built strictly on OpenO1's `reqwest` + `SsrfGuard`.
/// Does not pull in the external `keenable` crate. Defaults to `mode: "realtime"` and
/// `disable_cards: true` to avoid the synthetic card-generation latency tail and expiring URLs.
pub struct KeenableSearchProvider {
    api_key: Option<String>,
    endpoint: String,
    host: String,
    mode: &'static str,
    disable_cards: bool,
}

impl KeenableSearchProvider {
    pub fn new(
        api_key: Option<String>,
        base_url: Option<String>,
        mode: Option<String>,
        disable_cards: Option<bool>,
    ) -> Self {
        let key = api_key.and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        let base = base_url
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.keenable.ai".to_string());
        let endpoint = if base.ends_with("/v1/search") || base.ends_with("/v1/search/public") {
            base
        } else if key.is_some() {
            format!("{base}/v1/search")
        } else {
            format!("{base}/v1/search/public")
        };
        let host = host_from_url_or_default(&endpoint, "api.keenable.ai");
        let mode = match mode.as_deref().map(str::trim) {
            Some("pro") => "pro",
            _ => "realtime",
        };
        Self {
            api_key: key,
            endpoint,
            host,
            mode,
            disable_cards: disable_cards.unwrap_or(true),
        }
    }
}

#[async_trait]
impl SearchProvider for KeenableSearchProvider {
    fn provider_name(&self) -> &str {
        "keenable"
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, url) = build_pinned_client(&self.endpoint, guard, false, cancel).await?;
        let mut body = json!({
            "query": req.query,
            "mode": self.mode,
            "disable_cards": self.disable_cards,
            "max_results": req.max_results.clamp(1, 15),
            "snippet_max_length": 500,
        });
        if let Some(obj) = req
            .objective
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["objective"] = json!(take_bytes_at_char_boundary(obj, 1000));
        }
        if req.include_domains.len() == 1 {
            let site = req.include_domains[0].trim();
            if !site.is_empty() {
                body["site"] = json!(site);
            }
        }
        if !req.exclude_domains.is_empty() {
            body["exclude_domains"] = json!(req.exclude_domains);
        }

        let mut builder = client
            .post(url)
            .header(USER_AGENT, OPENO1_USER_AGENT)
            .header("X-Keenable-Title", "OpenO1")
            .json(&body);
        if let Some(ref key) = self.api_key {
            builder = builder.header("X-API-Key", key);
        }

        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = builder.send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("keenable request failed: {e}")))?
            }
        };
        let status = resp.status();
        let raw_bytes = read_bounded_response(resp, DEFAULT_MAX_BODY_BYTES, cancel).await?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&raw_bytes);
            return Err(ToolError::RespondToModel(format!(
                "keenable search failed with HTTP {status}: {}",
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = serde_json::from_slice(&raw_bytes)
            .map_err(|e| ToolError::RespondToModel(format!("invalid keenable JSON response: {e}")))?;
        // Isolate untrusted metadata: only extract structured `results` items;
        // explicitly drop API `warnings`, `cards`, or any extra instruction-like fields.
        let mut results = extract_generic_results(&val, "results", req.max_results);
        if req.include_domains.iter().any(|d| !d.trim().is_empty()) {
            results.retain(|item| domain_matches_any(&item.url, &req.include_domains));
        }
        if !req.exclude_domains.is_empty() {
            results.retain(|item| !domain_matches_any(&item.url, &req.exclude_domains));
        }
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

async fn read_bounded_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolError> {
    if let Some(cl) = resp.content_length()
        && cl as usize > max_bytes
    {
        return Err(ToolError::RespondToModel(format!(
            "search response Content-Length ({cl} bytes) exceeds limit ({max_bytes} bytes)"
        )));
    }
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            c = resp.chunk() => c.map_err(|e| ToolError::RespondToModel(format!("failed reading search response: {e}")))?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        if body.len().saturating_add(bytes.len()) > max_bytes {
            return Err(ToolError::RespondToModel(format!(
                "search response exceeded {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

fn domain_matches_any(raw_url: &str, rules: &[String]) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    rules.iter().any(|rule| {
        let r = rule.trim().trim_end_matches('.').to_ascii_lowercase();
        !r.is_empty()
            && (host_lower == r
                || (host_lower.len() > r.len()
                    && host_lower.ends_with(&r)
                    && host_lower.as_bytes()[host_lower.len() - r.len() - 1] == b'.'))
    })
}

/// Strips indisputable ad-click/analytics tracking query parameters before display or citation.
pub fn sanitize_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return trimmed.to_string();
    }
    if parsed.query().is_none() {
        return trimmed.to_string();
    }
    let mut removed = false;
    let mut kept: Vec<(String, String)> = Vec::new();
    for (k, v) in parsed.query_pairs() {
        if is_tracking_query_param(&k) {
            removed = true;
        } else {
            kept.push((k.into_owned(), v.into_owned()));
        }
    }
    if !removed {
        return trimmed.to_string();
    }
    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
    }
    parsed.into()
}

/// Deterministic canonical key for cross-query URL deduplication (strips tracking params,
/// fragment, default ports, lowercases scheme/host, sorts remaining query params).
pub fn canonical_url_dedup_key(raw: &str) -> String {
    let cleaned = sanitize_url_for_display(raw);
    let Ok(mut parsed) = Url::parse(&cleaned) else {
        return cleaned.to_ascii_lowercase();
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return cleaned;
    }
    parsed.set_fragment(None);
    if let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) {
        let _ = parsed.set_host(Some(&host));
    }
    if let Some(port) = parsed.port()
        && ((parsed.scheme() == "http" && port == 80)
            || (parsed.scheme() == "https" && port == 443))
    {
        let _ = parsed.set_port(None);
    }
    let path = parsed.path().to_owned();
    if path.len() > 1 && path.ends_with('/') {
        parsed.set_path(path.trim_end_matches('/'));
    }
    if parsed.query().is_some() {
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        if pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut ser = parsed.query_pairs_mut();
            ser.clear();
            for (k, v) in pairs {
                ser.append_pair(&k, &v);
            }
        }
    }
    parsed.into()
}

fn is_tracking_query_param(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "utm_", "hsa_", "mtm_", "pk_", "mc_", "oly_", "vero_", "ga_",
    ];
    if PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    matches!(
        lower.as_str(),
        "clickid"
            | "click_id"
            | "gclid"
            | "gclsrc"
            | "fbclid"
            | "msclkid"
            | "dclid"
            | "yclid"
            | "wbraid"
            | "gbraid"
            | "ttclid"
            | "twclid"
            | "li_fat_id"
            | "igshid"
            | "spm"
            | "scm"
            | "rb_clickid"
            | "srsltid"
            | "_hsenc"
            | "_hsmi"
            | "mkt_tok"
            | "fb_action_ids"
            | "fb_action_types"
            | "fb_source"
    )
}

pub struct GenericHttpSearchProvider {
    name: String,
    endpoint_url: String,
    host: String,
    method: String,
    headers: BTreeMap<String, String>,
    query_param: String,
    results_field: String,
}

impl GenericHttpSearchProvider {
    pub fn new(
        name: String,
        endpoint_url: String,
        method: Option<String>,
        headers: BTreeMap<String, String>,
        query_param: Option<String>,
        results_field: Option<String>,
    ) -> Self {
        let host = host_from_url_or_default(&endpoint_url, "search.generic");
        Self {
            name,
            endpoint_url,
            host,
            method: method
                .unwrap_or_else(|| "GET".to_string())
                .to_ascii_uppercase(),
            headers,
            query_param: query_param.unwrap_or_else(|| "q".to_string()),
            results_field: results_field.unwrap_or_else(|| "results".to_string()),
        }
    }
}

#[async_trait]
impl SearchProvider for GenericHttpSearchProvider {
    fn provider_name(&self) -> &str {
        &self.name
    }

    fn endpoint_host(&self) -> &str {
        &self.host
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let (client, mut url) =
            build_pinned_client(&self.endpoint_url, guard, true, cancel).await?;
        let mut builder = if self.method == "POST" {
            client.post(url).json(&json!({
                &self.query_param: req.query,
                "max_results": req.max_results.clamp(1, 15),
            }))
        } else {
            url.query_pairs_mut()
                .append_pair(&self.query_param, &req.query);
            client.get(url)
        };
        builder = builder.header(USER_AGENT, OPENO1_USER_AGENT);
        for (k, v) in &self.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }

        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Aborted("web_search cancelled".into())),
            r = builder.send() => {
                r.map_err(|e| ToolError::RespondToModel(format!("generic search '{}' failed: {e}", self.name)))?
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ToolError::RespondToModel(format!(
                "generic search '{}' failed with HTTP {status}: {}",
                self.name,
                take_bytes_at_char_boundary(&text, 300)
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::RespondToModel(format!("invalid JSON search response: {e}")))?;
        let results = extract_generic_results(&val, &self.results_field, req.max_results);
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

/// Zero-key DuckDuckGo HTML search fallback (`https://html.duckduckgo.com/html/`).
pub struct DuckDuckGoHtmlProvider;

#[async_trait]
impl SearchProvider for DuckDuckGoHtmlProvider {
    fn provider_name(&self) -> &str {
        "duckduckgo_html"
    }

    fn endpoint_host(&self) -> &str {
        "html.duckduckgo.com"
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let mut url = Url::parse("https://html.duckduckgo.com/html/")
            .map_err(|e| ToolError::Fatal(e.to_string()))?;
        url.query_pairs_mut().append_pair("q", &req.query);
        let (cached, raw_bytes) = safe_http_fetch(
            url.as_str(),
            guard,
            512 * 1024,
            Duration::from_millis(DEFAULT_WEB_TIMEOUT_MS),
            cancel,
        )
        .await
        .map_err(ToolError::RespondToModel)?;

        let html = String::from_utf8_lossy(&raw_bytes);
        let results = parse_duckduckgo_html_results(&html, req.max_results.clamp(1, 15));
        let _ = cached.status_code;
        Ok(SearchResponse {
            provider: self.provider_name().to_string(),
            query: req.query.clone(),
            results,
            fetched_at_ms: now_epoch_ms(),
        })
    }
}

/// Tries a prioritized list of `SearchProvider`s until one succeeds.
pub struct FallbackSearchProvider {
    providers: Vec<Arc<dyn SearchProvider>>,
}

impl FallbackSearchProvider {
    pub fn new(providers: Vec<Arc<dyn SearchProvider>>) -> Self {
        Self { providers }
    }
}

#[async_trait]
impl SearchProvider for FallbackSearchProvider {
    fn provider_name(&self) -> &str {
        self.providers
            .first()
            .map_or("unconfigured", |p| p.provider_name())
    }

    fn endpoint_host(&self) -> &str {
        self.providers
            .first()
            .map_or("search.local", |p| p.endpoint_host())
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let mut last_err = None;
        for provider in &self.providers {
            match provider.search(req, guard, cancel).await {
                Ok(resp) => return Ok(resp),
                Err(ToolError::Aborted(msg)) => return Err(ToolError::Aborted(msg)),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            ToolError::RespondToModel("no web search provider is configured".to_string())
        }))
    }
}

fn extract_generic_results(root: &Value, field: &str, max_results: usize) -> Vec<SearchResultItem> {
    let Some(arr) = root.get(field).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len().min(max_results));
    for item in arr.iter().take(max_results.clamp(1, 15)) {
        let raw_url = item
            .get("url")
            .or_else(|| item.get("link"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if raw_url.is_empty()
            || (!raw_url.starts_with("http://") && !raw_url.starts_with("https://"))
        {
            continue;
        }
        let url = sanitize_url_for_display(raw_url);
        let raw_title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&url)
            .trim();
        let title = collapse_inline_ws(raw_title);
        let snippet = item
            .get("content")
            .or_else(|| item.get("snippet"))
            .or_else(|| item.get("description"))
            .or_else(|| item.get("text"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                item.get("highlights").and_then(Value::as_array).map(|hs| {
                    hs.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ... ")
                })
            })
            .unwrap_or_default();
        let published_date = item
            .get("published_date")
            .or_else(|| item.get("publishedDate"))
            .or_else(|| item.get("published_at"))
            .or_else(|| item.get("acquired_at"))
            .or_else(|| item.get("age"))
            .and_then(Value::as_str)
            .map(collapse_inline_ws)
            .filter(|s| !s.is_empty());
        out.push(SearchResultItem {
            title,
            url,
            snippet: collapse_inline_ws(&snippet),
            published_date,
        });
    }
    out
}

fn parse_duckduckgo_html_results(html: &str, max_results: usize) -> Vec<SearchResultItem> {
    let mut results = Vec::new();
    let marker = "class=\"result__a\"";
    let mut search_from = 0usize;

    while results.len() < max_results {
        let Some(rel_pos) = html[search_from..].find(marker) else {
            break;
        };
        let marker_pos = search_from + rel_pos;
        let tag_start = html[..marker_pos].rfind('<').unwrap_or(marker_pos);
        let Some(tag_end_rel) = html[marker_pos..].find('>') else {
            break;
        };
        let tag_end = marker_pos + tag_end_rel;
        let tag_attrs = &html[tag_start..tag_end];
        let Some(close_a_rel) = html[tag_end + 1..].find("</a>") else {
            break;
        };
        let close_a = tag_end + 1 + close_a_rel;
        let raw_title = &html[tag_end + 1..close_a];
        search_from = close_a + 4;

        let Some(raw_href) = extract_html_attr(tag_attrs, "href") else {
            continue;
        };
        let url = sanitize_url_for_display(&unwrap_ddg_redirect(&raw_href));
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        let (_, title_text) = html_to_markdown(raw_title);

        // Try to locate nearby result__snippet before next result marker.
        let window_end = html[search_from..]
            .find(marker)
            .map_or(html.len(), |p| search_from + p);
        let window = &html[search_from..window_end];
        let snippet = if let Some(s_pos) = window.find("result__snippet") {
            if let Some(gt) = window[s_pos..].find('>') {
                let body_start = s_pos + gt + 1;
                let body_end = window[body_start..]
                    .find("</a>")
                    .or_else(|| window[body_start..].find("</div>"))
                    .unwrap_or(window.len() - body_start);
                html_to_markdown(&window[body_start..body_start + body_end]).1
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        results.push(SearchResultItem {
            title: collapse_inline_ws(&title_text),
            url,
            snippet: collapse_inline_ws(&snippet),
            published_date: None,
        });
    }
    results
}

fn unwrap_ddg_redirect(href: &str) -> String {
    let normalized = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_string()
    };
    if let Ok(parsed) = Url::parse(&normalized) {
        for (k, v) in parsed.query_pairs() {
            if k == "uddg" && (v.starts_with("http://") || v.starts_with("https://")) {
                return v.into_owned();
            }
        }
    }
    normalized
}
