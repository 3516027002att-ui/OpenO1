use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinSet;
use url::Url;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;
use crate::web::DEFAULT_MAX_BODY_BYTES;
use crate::web::DEFAULT_WEB_TIMEOUT_MS;
use crate::web::MAX_ALLOWED_BODY_BYTES;
use crate::web::MAX_WEB_TIMEOUT_MS;
use crate::web::SearchProvider;
use crate::web::SearchProviderConfig;
use crate::web::SearchQuery;
use crate::web::SearchResponse;
use crate::web::SsrfGuard;
use crate::web::build_search_provider;
use crate::web::canonical_url_dedup_key;
use crate::web::safe_http_fetch;
use crate::web::sanitize_url_for_display;

const MAX_BATCH_QUERIES: usize = 8;

pub struct WebSearchHandler {
    provider: Arc<dyn SearchProvider>,
}

impl WebSearchHandler {
    pub fn new(provider: Arc<dyn SearchProvider>) -> Self {
        Self { provider }
    }

    pub fn from_env_or_fallback() -> Self {
        Self::new(build_search_provider(
            SearchProviderConfig::from_env_or_fallback(),
        ))
    }

    pub fn provider(&self) -> &Arc<dyn SearchProvider> {
        &self.provider
    }
}

#[derive(Deserialize)]
struct WebSearchArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    queries: Vec<String>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    include_domains: Vec<String>,
    #[serde(default)]
    exclude_domains: Vec<String>,
}

fn parse_search_args(payload: &ToolPayload) -> Result<(Vec<String>, WebSearchArgs), ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "web_search expects JSON function arguments".to_string(),
        ));
    };
    let args: WebSearchArgs = serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse web_search arguments: {err}"))
    })?;
    let mut queries = Vec::new();
    if let Some(q) = &args.query {
        let trimmed = q.trim();
        if !trimmed.is_empty() {
            queries.push(trimmed.to_string());
        }
    }
    for q in &args.queries {
        let trimmed = q.trim();
        if !trimmed.is_empty() && !queries.iter().any(|existing| existing == trimmed) {
            queries.push(trimmed.to_string());
        }
    }
    if queries.is_empty() {
        return Err(ToolError::RespondToModel(
            "web_search requires a non-empty `query` or `queries` array".to_string(),
        ));
    }
    if queries.len() > MAX_BATCH_QUERIES {
        queries.truncate(MAX_BATCH_QUERIES);
    }
    Ok((queries, args))
}

#[async_trait]
impl ToolHandler for WebSearchHandler {
    fn name(&self) -> &'static str {
        "web_search"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Web)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "web_search".to_string(),
            description: "Searches the web using the configured SearchProvider. Supports either a single `query` or a parallel multi-query batch via `queries` (up to 8 queries).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Single search query string."
                    },
                    "queries": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": MAX_BATCH_QUERIES,
                        "description": "Optional batch of search queries executed concurrently."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 15,
                        "description": "Maximum results per query (default 5, max 15)."
                    },
                    "topic": {
                        "type": "string",
                        "description": "Optional topic hint (e.g. `general`, `news`)."
                    },
                    "objective": {
                        "type": "string",
                        "maxLength": 1000,
                        "description": "Optional ranking hint used by providers like Keenable. Do not include secrets or private context."
                    },
                    "include_domains": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional domain allowlist for results."
                    },
                    "exclude_domains": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional domain denylist for results."
                    }
                },
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _invocation: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
    }

    fn mutation_domain(&self, _invocation: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        // Multi-query fan-out acquires per-subquery NetworkReadOnly permits inside `handle`
        // to avoid holding an outer permit across spawned sub-queries.
        match parse_search_args(&invocation.payload) {
            Ok((queries, _)) if queries.len() == 1 => ConcurrencyDomain::NetworkReadOnly {
                host: self.provider.active_endpoint_host(),
                dedup_key: Some(format!(
                    "search:{}:{}",
                    self.provider.active_provider_name(),
                    queries[0]
                )),
            },
            _ => ConcurrencyDomain::InternalStateOnly,
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let _ = parse_search_args(&invocation.payload)?;
        if !invocation.context.capability_policy.allow_web_read {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "web_search is disabled because capability_policy.allow_web_read is false"
                    .to_string(),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let (queries, args) = parse_search_args(&invocation.payload)?;
        let max_results = args.max_results.unwrap_or(5).clamp(1, 15);
        let guard = SsrfGuard::from_policy(
            &invocation.context.capability_policy,
            invocation.context.daemon_loopback_port,
        );

        let responses: Vec<Result<SearchResponse, ToolError>> = if queries.len() == 1 {
            let sq = SearchQuery {
                query: queries[0].clone(),
                max_results,
                topic: args.topic.clone(),
                objective: args.objective.clone(),
                include_domains: args.include_domains.clone(),
                exclude_domains: args.exclude_domains.clone(),
            };
            match self
                .provider
                .search(&sq, &guard, &invocation.context.cancel_token)
                .await
            {
                Ok(resp) => vec![Ok(resp)],
                Err(ToolError::Aborted(msg)) => return Err(ToolError::Aborted(msg)),
                Err(err) => return Err(err),
            }
        } else {
            let coordinator = Arc::clone(invocation.context.resource_coordinator());
            let priority = invocation.context.resource_priority;
            let cancel = invocation.context.cancel_token.clone();
            let mut join_set: JoinSet<(usize, Result<SearchResponse, ToolError>)> = JoinSet::new();

            for (idx, q) in queries.iter().enumerate() {
                let provider = Arc::clone(&self.provider);
                let coordinator = Arc::clone(&coordinator);
                let guard = guard.clone();
                let cancel = cancel.clone();
                let sq = SearchQuery {
                    query: q.clone(),
                    max_results,
                    topic: args.topic.clone(),
                    objective: args.objective.clone(),
                    include_domains: args.include_domains.clone(),
                    exclude_domains: args.exclude_domains.clone(),
                };
                join_set.spawn(async move {
                    let domain = ConcurrencyDomain::NetworkReadOnly {
                        host: provider.active_endpoint_host(),
                        dedup_key: Some(format!(
                            "search:{}:{}",
                            provider.active_provider_name(),
                            sq.query
                        )),
                    };
                    let _permit = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            return (idx, Err(ToolError::Aborted("web_search cancelled".to_string())));
                        }
                        g = coordinator.acquire(domain, priority) => g,
                    };
                    let res = provider.search(&sq, &guard, &cancel).await;
                    (idx, res)
                });
            }

            let mut ordered: Vec<Option<Result<SearchResponse, ToolError>>> =
                (0..queries.len()).map(|_| None).collect();
            while let Some(joined) = join_set.join_next().await {
                if let Ok((idx, res)) = joined
                    && idx < ordered.len()
                {
                    if let Err(ToolError::Aborted(msg)) = &res {
                        return Err(ToolError::Aborted(msg.clone()));
                    }
                    ordered[idx] = Some(res);
                }
            }
            ordered
                .into_iter()
                .map(|slot| {
                    slot.unwrap_or_else(|| {
                        Err(ToolError::RespondToModel("search subtask failed".to_string()))
                    })
                })
                .collect()
        };

        let mut rendered = String::new();
        let mut all_citations = Vec::new();
        let mut per_query_stats = Vec::with_capacity(queries.len());
        let mut seen_urls = std::collections::HashSet::new();
        let mut duplicate_urls_removed = 0usize;
        let mut any_ok = false;
        let mut providers_used: Vec<String> = Vec::new();
        let mut all_fallback_attempts = Vec::new();

        for (idx, res) in responses.into_iter().enumerate() {
            let query = &queries[idx];
            match res {
                Ok(resp) => {
                    any_ok = true;
                    if !providers_used.iter().any(|p| p == &resp.provider) {
                        providers_used.push(resp.provider.clone());
                    }
                    let has_attempt_issues = resp
                        .fallback_attempts
                        .iter()
                        .any(|a| a.status != "empty");
                    let fallback_note = if has_attempt_issues {
                        let summary: Vec<String> = resp
                            .fallback_attempts
                            .iter()
                            .map(|a| match &a.detail {
                                Some(d) => format!("{}: {} ({d})", a.provider, a.status),
                                None => format!("{}: {}", a.provider, a.status),
                            })
                            .collect();
                        Some(summary.join("; "))
                    } else {
                        None
                    };
                    if !resp.fallback_attempts.is_empty() {
                        for attempt in &resp.fallback_attempts {
                            all_fallback_attempts.push(json!({
                                "query": resp.query,
                                "provider": attempt.provider,
                                "endpoint_host": attempt.endpoint_host,
                                "status": attempt.status,
                                "detail": attempt.detail,
                                "cooldown_remaining_secs": attempt.cooldown_remaining_secs,
                            }));
                        }
                    }
                    let raw_count = resp.results.len();
                    let mut unique_items = Vec::with_capacity(raw_count);
                    let mut query_dups = 0usize;
                    let mut domains: Vec<String> = Vec::new();
                    for item in resp.results {
                        let clean_url = sanitize_url_for_display(&item.url);
                        let dedup_key = canonical_url_dedup_key(&clean_url);
                        if !seen_urls.insert(dedup_key) {
                            query_dups += 1;
                            duplicate_urls_removed += 1;
                            continue;
                        }
                        if domains.len() < 6
                            && let Ok(parsed) = Url::parse(&clean_url)
                            && let Some(host) = parsed.host_str()
                        {
                            let h = host.trim_start_matches("www.").to_ascii_lowercase();
                            if !domains.iter().any(|d| d == &h) {
                                domains.push(h);
                            }
                        }
                        unique_items.push((item, clean_url));
                    }

                    if query_dups > 0 {
                        rendered.push_str(&format!(
                            "## Search: `{}` (provider: {}, {} unique / {} total)\n",
                            resp.query,
                            resp.provider,
                            unique_items.len(),
                            raw_count
                        ));
                    } else {
                        rendered.push_str(&format!(
                            "## Search: `{}` (provider: {}, {} results)\n",
                            resp.query,
                            resp.provider,
                            unique_items.len()
                        ));
                    }
                    if let Some(note) = &fallback_note {
                        rendered.push_str(&format!("Fallback attempts: {note}\n"));
                    }
                    if unique_items.is_empty() {
                        if query_dups > 0 {
                            rendered.push_str(&format!(
                                "All {query_dups} result(s) already listed above.\n\n"
                            ));
                        } else if fallback_note.is_some() {
                            rendered.push_str(
                                "No results found (note: one or more fallback providers failed; see fallback attempts above).\n\n",
                            );
                        } else {
                            rendered.push_str("No results found.\n\n");
                        }
                    } else {
                        for (i, (item, clean_url)) in unique_items.iter().enumerate() {
                            let safe_title = sanitize_md_link_label(&item.title);
                            rendered.push_str(&format!(
                                "{}. [{}]({})\n",
                                i + 1,
                                safe_title,
                                clean_url
                            ));
                            if !item.snippet.is_empty() {
                                rendered.push_str(&format!("   {}\n", item.snippet));
                            }
                            all_citations.push(json!({
                                "query": resp.query,
                                "provider": resp.provider,
                                "title": item.title,
                                "url": clean_url,
                                "snippet": item.snippet,
                                "published_date": item.published_date,
                                "fetched_at_ms": resp.fetched_at_ms,
                            }));
                        }
                        if query_dups > 0 {
                            rendered.push_str(&format!(
                                "({query_dups} duplicate result(s) already listed above.)\n"
                            ));
                        }
                        rendered.push('\n');
                    }
                    per_query_stats.push(json!({
                        "query": resp.query,
                        "provider": resp.provider,
                        "count": unique_items.len(),
                        "raw_count": raw_count,
                        "duplicates": query_dups,
                        "domains": domains,
                    }));
                }
                Err(err) => {
                    rendered.push_str(&format!("## Search: `{query}` (failed)\nError: {err}\n\n"));
                    per_query_stats.push(json!({
                        "query": query,
                        "count": 0,
                        "raw_count": 0,
                        "duplicates": 0,
                        "failed": true,
                        "domains": [],
                    }));
                }
            }
        }

        let primary_provider = providers_used
            .first()
            .cloned()
            .unwrap_or_else(|| self.provider.active_provider_name());
        let mut metadata = json!({
            "provider": primary_provider,
            "queries": queries,
            "citation_kind": "web_citation",
            "duplicate_urls_removed": duplicate_urls_removed,
            "per_query": per_query_stats,
            "results": all_citations,
        });
        if providers_used.len() > 1 {
            metadata["providers_used"] = json!(providers_used);
        }
        if !all_fallback_attempts.is_empty() {
            metadata["fallback_attempts"] = json!(all_fallback_attempts);
        }

        if any_ok {
            Ok(ToolResult::ok_with_metadata(
                rendered.trim_end().to_string(),
                metadata,
            ))
        } else {
            Ok(ToolResult {
                content: rendered.trim_end().to_string(),
                success: false,
                metadata,
                attachments: Vec::new(),
            })
        }
    }
}

pub struct WebFetchHandler;

#[derive(Deserialize)]
struct WebFetchArgs {
    url: String,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    bypass_cache: Option<bool>,
}

fn parse_fetch_args(payload: &ToolPayload) -> Result<WebFetchArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "web_fetch expects JSON function arguments".to_string(),
        ));
    };
    let args: WebFetchArgs = serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse web_fetch arguments: {err}"))
    })?;
    if args.url.trim().is_empty() {
        return Err(ToolError::RespondToModel(
            "web_fetch `url` must not be empty".to_string(),
        ));
    }
    Ok(args)
}

#[async_trait]
impl ToolHandler for WebFetchHandler {
    fn name(&self) -> &'static str {
        "web_fetch"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Web)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "web_fetch".to_string(),
            description: "Fetches a public HTTP/HTTPS webpage or document with post-DNS IP SSRF protection, HTML-to-Markdown extraction, URL singleflight deduplication, and citation receipt recording.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Public HTTP or HTTPS URL to fetch."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1024,
                        "maximum": MAX_ALLOWED_BODY_BYTES,
                        "description": "Maximum response body bytes to read (default 2 MiB)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1000,
                        "maximum": MAX_WEB_TIMEOUT_MS,
                        "description": "Request timeout in milliseconds (default 20000, max 60000)."
                    },
                    "bypass_cache": {
                        "type": "boolean",
                        "description": "If true, bypasses the short TTL singleflight cache."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _invocation: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
    }

    fn mutation_domain(&self, _invocation: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let (host, dedup_key) = parse_fetch_args(&invocation.payload)
            .ok()
            .and_then(|args| {
                let parsed = Url::parse(args.url.trim()).ok()?;
                let host = parsed.host_str()?.to_string();
                Some((host, Some(parsed.to_string())))
            })
            .unwrap_or_else(|| ("_invalid_host_".to_string(), None));
        ConcurrencyDomain::NetworkReadOnly { host, dedup_key }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_fetch_args(&invocation.payload)?;
        if !invocation.context.capability_policy.allow_web_read {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "web_fetch is disabled because capability_policy.allow_web_read is false"
                    .to_string(),
            });
        }
        let parsed = Url::parse(args.url.trim()).map_err(|err| {
            ToolError::RespondToModel(format!("invalid URL '{}': {err}", args.url))
        })?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Ok(ApprovalRequirement::Forbidden {
                reason: format!("blocked URL scheme '{scheme}': only http/https are permitted"),
            });
        }
        let Some(host) = parsed.host_str() else {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "URL is missing a host".to_string(),
            });
        };
        if !invocation.context.capability_policy.is_domain_allowed(host) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: format!("domain '{host}' is blocked by CapabilityPolicy"),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_fetch_args(&invocation.payload)?;
        let canonical_url = Url::parse(args.url.trim())
            .map(|u| u.to_string())
            .unwrap_or_else(|_| args.url.trim().to_string());
        let max_bytes = args
            .max_bytes
            .unwrap_or(DEFAULT_MAX_BODY_BYTES)
            .clamp(1024, MAX_ALLOWED_BODY_BYTES);
        let timeout = Duration::from_millis(
            args.timeout_ms
                .unwrap_or(DEFAULT_WEB_TIMEOUT_MS)
                .clamp(1000, MAX_WEB_TIMEOUT_MS),
        );
        let guard = SsrfGuard::from_policy(
            &invocation.context.capability_policy,
            invocation.context.daemon_loopback_port,
        );
        let cancel = invocation.context.cancel_token.clone();

        // Never share relaxed (non-SSRF-enforced) private-network fetches in the daemon cache.
        let use_shared_cache = args.bypass_cache != Some(true) && guard.enforce_private_block;
        let (fetched, singleflight_hit) = if !use_shared_cache {
            let (mut resp, raw_bytes) =
                safe_http_fetch(&canonical_url, &guard, max_bytes, timeout, &cancel)
                    .await
                    .map_err(ToolError::RespondToModel)?;
            resp.fetched_artifact_id =
                maybe_persist_web_blob(&invocation, &raw_bytes, &resp.content_type).await;
            (Arc::new(resp), false)
        } else {
            let singleflight = Arc::clone(
                invocation
                    .context
                    .resource_coordinator()
                    .network_singleflight(),
            );
            let cache_key = format!("fetch:ssrf:{canonical_url}:{max_bytes}");
            let inv_clone = invocation.clone();
            let loader_cancel = cancel.clone();
            let loader_guard = guard.clone();

            let (resp, hit) = singleflight
                .get_or_load(
                    &cache_key,
                    &cancel,
                    |r| r.approx_bytes(),
                    move || {
                        let canonical_url = canonical_url.clone();
                        let guard = loader_guard.clone();
                        let cancel = loader_cancel.clone();
                        let inv = inv_clone.clone();
                        async move {
                            let (mut cached, raw_bytes) = safe_http_fetch(
                                &canonical_url,
                                &guard,
                                max_bytes,
                                timeout,
                                &cancel,
                            )
                            .await?;
                            cached.fetched_artifact_id =
                                maybe_persist_web_blob(&inv, &raw_bytes, &cached.content_type)
                                    .await;
                            Ok(cached)
                        }
                    },
                )
                .await
                .map_err(ToolError::RespondToModel)?;

            // Re-validate final destination URL and resolved IPs against caller's domain/SSRF policy on hit.
            if hit {
                guard
                    .check_url_and_resolved_addrs(&resp.final_url, &resp.resolved_addrs)
                    .map_err(ToolError::RespondToModel)?;
            }
            (resp, hit)
        };
        let persisted_artifact_id = fetched.fetched_artifact_id.clone();

        let mut content = String::new();
        content.push_str(&format!("URL: {}\n", fetched.final_url));
        if let Some(title) = &fetched.title {
            content.push_str(&format!("Title: {title}\n"));
        }
        content.push_str(&format!(
            "HTTP Status: {} | Content-Type: {} | SHA-256: {}\n\n",
            fetched.status_code, fetched.content_type, fetched.content_sha256
        ));
        content.push_str(&fetched.extracted_text);

        let mut metadata = json!({
            "citation_kind": "web_citation",
            "url": fetched.url,
            "final_url": fetched.final_url,
            "status_code": fetched.status_code,
            "content_type": fetched.content_type,
            "title": fetched.title,
            "content_sha256": fetched.content_sha256,
            "raw_body_bytes": fetched.raw_bytes_len,
            "fetched_at_ms": fetched.fetched_at_ms,
            "singleflight_hit": singleflight_hit,
        });
        if let Some(art_id) = persisted_artifact_id {
            metadata["fetched_artifact_id"] = json!(art_id);
        }

        let success = (200..400).contains(&fetched.status_code);
        Ok(ToolResult {
            content,
            success,
            metadata,
            attachments: Vec::new(),
        })
    }
}

async fn maybe_persist_web_blob(
    invocation: &ToolInvocation,
    raw_bytes: &[u8],
    content_type: &str,
) -> Option<String> {
    let writer = invocation.context.binary_artifact_writer.as_ref()?;
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("text/plain")
        .trim();
    writer
        .write_binary_artifact(raw_bytes, mime, Some("web_fetch"), None, None)
        .await
        .ok()
        .map(|art| art.artifact_id)
}

fn sanitize_md_link_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
            continue;
        }
        prev_ws = false;
        match ch {
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            other => out.push(other),
        }
    }
    out.trim().to_string()
}
