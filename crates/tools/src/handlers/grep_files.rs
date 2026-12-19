use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use globset::Glob;
use globset::GlobMatcher;
use ignore::WalkBuilder;
use ignore::WalkState;
use openo1_protocol::CapabilityKind;
use openo1_protocol::take_bytes_at_char_boundary;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const MAX_LINE_PREVIEW_BYTES: usize = 200;
const BINARY_CHECK_BYTES: usize = 4096;
const MAX_GREP_FILE_BYTES: u64 = 16 * 1024 * 1024;
const STREAM_BUF_CAPACITY: usize = 16 * 1024;

pub struct GrepFilesHandler;

#[derive(Deserialize)]
struct GrepFilesArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

fn parse_args(payload: &ToolPayload) -> Result<GrepFilesArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "grep_files expects JSON function arguments".to_string(),
        ));
    };
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse grep_files arguments: {err}"))
    })
}

#[derive(Debug)]
struct GrepMatch {
    rel_path: String,
    line_no: usize,
    formatted: String,
}

fn search_file_streaming(
    file_path: &Path,
    display_path: &str,
    regex: &Regex,
    local_matches: &mut Vec<GrepMatch>,
    global_count: &AtomicUsize,
    max_collect: usize,
    line_buf: &mut Vec<u8>,
) {
    if global_count.load(Ordering::Relaxed) >= max_collect {
        return;
    }

    let Ok(mut file) = File::open(file_path) else {
        return;
    };
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_GREP_FILE_BYTES
    {
        return;
    }

    let mut probe = [0u8; BINARY_CHECK_BYTES];
    let Ok(probe_len) = file.read(&mut probe) else {
        return;
    };
    if probe_len == 0 || probe[..probe_len].contains(&0) {
        return;
    }
    if file.seek(SeekFrom::Start(0)).is_err() {
        return;
    }

    let mut reader = BufReader::with_capacity(STREAM_BUF_CAPACITY, file);
    let mut line_no = 0usize;
    loop {
        if global_count.load(Ordering::Relaxed) >= max_collect {
            break;
        }
        line_buf.clear();
        let Ok(n) = reader.read_until(b'\n', line_buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        line_no += 1;

        let Ok(line) = std::str::from_utf8(line_buf) else {
            // Skip invalid UTF-8 files early to preserve strict text semantics.
            return;
        };
        let trimmed = line.trim_end_matches(['\r', '\n']).trim_end();
        if regex.is_match(trimmed) {
            let preview = take_bytes_at_char_boundary(trimmed, MAX_LINE_PREVIEW_BYTES);
            let suffix = if preview.len() < trimmed.len() {
                "…"
            } else {
                ""
            };
            local_matches.push(GrepMatch {
                rel_path: display_path.to_string(),
                line_no,
                formatted: format!("{display_path}:{line_no}: {preview}{suffix}"),
            });
            if global_count.fetch_add(1, Ordering::Relaxed) + 1 >= max_collect {
                break;
            }
        }
    }
}

#[async_trait]
impl ToolHandler for GrepFilesHandler {
    fn name(&self) -> &'static str {
        "grep_files"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Workspace)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "grep_files".to_string(),
            description: "Searches text files using a regular expression, respecting .gitignore."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression pattern to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Relative directory or file to search (defaults to `.`)."
                    },
                    "include": {
                        "type": "string",
                        "description": "Optional glob filter for file names/paths (e.g., `*.rs`)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIMIT,
                        "description": "Maximum matching lines to return (default 100, max 500)."
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        match parse_args(&invocation.payload) {
            Ok(args) => {
                let raw = args.path.as_deref().unwrap_or(".");
                let target = invocation.context.resolve_path(raw);
                if target.is_file() {
                    MutationDomain::ReadOnly(vec![target])
                } else {
                    MutationDomain::ReadOnly(Vec::new())
                }
            }
            Err(_) => MutationDomain::ReadOnly(Vec::new()),
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let raw = args.path.as_deref().unwrap_or(".");
        let path = invocation.context.resolve_path(raw);
        if !invocation.context.is_read_allowed(&path) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: format!("grep_files path '{}' is outside workspace", path.display()),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let regex = Arc::new(Regex::new(&args.pattern).map_err(|err| {
            ToolError::RespondToModel(format!("invalid regex pattern '{}': {err}", args.pattern))
        })?);
        let glob_matcher: Option<Arc<GlobMatcher>> = match &args.include {
            Some(glob_str) => Some(Arc::new(
                Glob::new(glob_str)
                    .map_err(|err| {
                        ToolError::RespondToModel(format!(
                            "invalid include glob '{glob_str}': {err}"
                        ))
                    })?
                    .compile_matcher(),
            )),
            None => None,
        };

        let raw_path = args.path.clone().unwrap_or_else(|| ".".to_string());
        let target = invocation.context.resolve_path(&raw_path);
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let cancel = invocation.context.cancel_token.clone();

        let results = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            if !target.exists() {
                return Err(format!("path does not exist: {}", target.display()));
            }
            if target.is_file() {
                let name = target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&raw_path);
                let mut matches = Vec::new();
                let count = AtomicUsize::new(0);
                let mut line_buf = Vec::with_capacity(512);
                if glob_matcher
                    .as_ref()
                    .is_none_or(|m| m.is_match(name) || m.is_match(&target))
                {
                    search_file_streaming(
                        &target,
                        &raw_path,
                        &regex,
                        &mut matches,
                        &count,
                        limit,
                        &mut line_buf,
                    );
                }
                return Ok(matches.into_iter().map(|m| m.formatted).collect());
            }

            let threads = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4);
            let max_collect = (limit.saturating_mul(8)).clamp(1024, 4096);
            let global_count = Arc::new(AtomicUsize::new(0));
            let collected: Arc<Mutex<Vec<GrepMatch>>> = Arc::new(Mutex::new(Vec::new()));
            let target_arc = Arc::new(target);

            let walker = WalkBuilder::new(target_arc.as_ref())
                .hidden(true)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .threads(threads)
                .build_parallel();

            walker.run(|| {
                let regex = Arc::clone(&regex);
                let glob_matcher = glob_matcher.clone();
                let global_count = Arc::clone(&global_count);
                let collected = Arc::clone(&collected);
                let target_arc = Arc::clone(&target_arc);
                let cancel = cancel.clone();
                let mut line_buf: Vec<u8> = Vec::with_capacity(512);

                struct FlushGuard {
                    collected: Arc<Mutex<Vec<GrepMatch>>>,
                    local: Vec<GrepMatch>,
                }
                impl Drop for FlushGuard {
                    fn drop(&mut self) {
                        if !self.local.is_empty() {
                            let mut guard = self
                                .collected
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.append(&mut self.local);
                        }
                    }
                }

                // Keep a thread-local buffer flushed once per worker drop to minimize lock contention.
                let mut guard = FlushGuard {
                    collected,
                    local: Vec::new(),
                };

                Box::new(move |entry_res| {
                    if cancel.is_cancelled() || global_count.load(Ordering::Relaxed) >= max_collect
                    {
                        return WalkState::Quit;
                    }
                    let Ok(entry) = entry_res else {
                        return WalkState::Continue;
                    };
                    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                        return WalkState::Continue;
                    }
                    let p = entry.path();
                    let rel = p.strip_prefix(target_arc.as_ref()).unwrap_or(p);
                    let rel_slash = rel.to_string_lossy().replace('\\', "/");
                    if let Some(matcher) = &glob_matcher {
                        let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if !matcher.is_match(&rel_slash) && !matcher.is_match(file_name) {
                            return WalkState::Continue;
                        }
                    }
                    search_file_streaming(
                        p,
                        &rel_slash,
                        &regex,
                        &mut guard.local,
                        &global_count,
                        max_collect,
                        &mut line_buf,
                    );
                    if global_count.load(Ordering::Relaxed) >= max_collect {
                        WalkState::Quit
                    } else {
                        WalkState::Continue
                    }
                })
            });

            let mut all = collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            all.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.line_no.cmp(&b.line_no)));
            all.truncate(limit);
            Ok(all.drain(..).map(|m| m.formatted).collect())
        })
        .await
        .map_err(|err| ToolError::Fatal(format!("grep_files task panicked: {err}")))?
        .map_err(ToolError::RespondToModel)?;

        if results.is_empty() {
            Ok(ToolResult::ok("No matches found."))
        } else {
            Ok(ToolResult::ok(results.join("\n")))
        }
    }
}
