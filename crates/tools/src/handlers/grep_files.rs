use std::collections::VecDeque;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use openo1_protocol::CapabilityKind;
use openo1_protocol::take_bytes_at_char_boundary;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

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
// Beyond this size a scanner borrows the query's one large-line slot.
const REUSABLE_LINE_BYTES: usize = 1024 * 1024;
const CURSOR_HEADER_BYTES: usize = 32;
const CURSOR_PREFIX_BYTES: usize = 128;
const CURSOR_LABEL: &str = "\nnext_cursor=";
// Two notices with u64 counts, the label and the fixed-width cursor.
const FOOTER_RESERVE: usize = 160;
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
    #[serde(default)]
    cursor: Option<String>,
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

fn digest(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn stale_cursor() -> ToolError {
    ToolError::RespondToModel(
        "Invalid or stale grep_files cursor. Restart with the same path, pattern and include, without cursor.".into(),
    )
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::Aborted("turn interrupted".into()))
    } else {
        Ok(())
    }
}

// The prefix only prunes earlier subtrees. Always obtain the real file from
// the regular, ignore-aware walk. Never open a path supplied by the cursor.
struct Cursor {
    path_id: u64,
    line: u64,
    offset: u64,
    check: u64,
    prefix: PathBuf,
}

impl Cursor {
    fn decode(raw: &str) -> Result<Self, ToolError> {
        if raw.len() > (CURSOR_HEADER_BYTES + CURSOR_PREFIX_BYTES).div_ceil(3) * 4 {
            return Err(stale_cursor());
        }
        let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| stale_cursor())?;
        let (fields, suffix) = bytes
            .split_at_checked(CURSOR_HEADER_BYTES)
            .ok_or_else(stale_cursor)?;
        let word = |start: usize| {
            u64::from_le_bytes(
                fields[start..start + 8]
                    .try_into()
                    .expect("fixed cursor field"),
            )
        };
        let prefix = std::str::from_utf8(suffix).map_err(|_| stale_cursor())?;
        Ok(Self {
            path_id: word(0),
            line: word(8),
            offset: word(16),
            check: word(24),
            prefix: PathBuf::from(prefix),
        })
    }

    fn encode(relative: &Path, hit: &Hit, revision: u64, available: usize) -> String {
        // Retain as much of the native path as fits, including with a small
        // tool-output budget. The full native name participates in the ID.
        let path_id = digest(relative);
        let check = digest((revision, path_id, hit.line, hit.offset));
        let mut bytes = Vec::with_capacity(CURSOR_HEADER_BYTES + CURSOR_PREFIX_BYTES);
        for field in [path_id, hit.line, hit.offset, check] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        let keep = (available.saturating_mul(3) / 4)
            .saturating_sub(CURSOR_HEADER_BYTES)
            .min(CURSOR_PREFIX_BYTES);
        let prefix = take_bytes_at_char_boundary(relative.to_str().unwrap_or_default(), keep);
        bytes.extend_from_slice(prefix.as_bytes());
        URL_SAFE_NO_PAD.encode(bytes)
    }
}

#[derive(Default, Clone, Copy)]
struct Skipped {
    invalid: u64,
    unreadable: u64,
}

impl Skipped {
    fn add(&mut self, other: Self) {
        self.invalid += other.invalid;
        self.unreadable += other.unreadable;
    }

    fn notice(&self) -> String {
        let mut notice = String::new();
        if self.invalid != 0 {
            notice.push_str(&format!("\nSkipped invalid UTF-8 lines: {}", self.invalid));
        }
        if self.unreadable != 0 {
            notice.push_str(&format!("\nUnreadable entries: {}", self.unreadable));
        }
        notice
    }
}

struct Hit {
    line: u64,
    offset: u64,
    preview: String,
    skipped_before: Skipped,
}

#[derive(Default)]
struct Scan {
    revision: u64,
    hits: Vec<Hit>,
    skipped: Skipped,
}

struct Scanner {
    project_root: Option<Arc<crate::project_file::ReadRoot>>,
    regex: Regex,
    query: u64,
    limit: usize,
    cancel: CancellationToken,
    line: Vec<u8>,
    large_line: Arc<Mutex<()>>,
}

// Returns false only at the handoff to the large-line path. Reserve before
// read_until so it never needs an infallible allocation for a giant line.
fn read_line_part(
    reader: &mut BufReader<File>,
    bytes: &mut Vec<u8>,
    until_cancel_check: &mut usize,
    cancel: &CancellationToken,
    stop_at: Option<usize>,
) -> io::Result<bool> {
    loop {
        if *until_cancel_check == 0 {
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            *until_cancel_check = STREAM_BUF_CAPACITY;
        }
        let mut chunk = *until_cancel_check;
        if let Some(stop) = stop_at {
            chunk = chunk.min(stop - bytes.len());
            if chunk == 0 {
                return Ok(false);
            }
        }
        if chunk > bytes.capacity() - bytes.len() {
            // Don't double a full buffer just to discover EOF or append
            // the last newline. Otherwise grow geometrically for linear cost.
            let block = reader.fill_buf()?;
            if block.is_empty() {
                return Ok(true);
            }
            chunk = chunk.min(block.len());
            let growth = if stop_at.is_some() {
                let target = (bytes.len() + chunk)
                    .next_power_of_two()
                    .max(STREAM_BUF_CAPACITY);
                bytes.try_reserve_exact(target - bytes.len())
            } else if let Some(end) = block[..chunk].iter().position(|&b| b == b'\n') {
                chunk = end + 1;
                bytes.try_reserve_exact(chunk)
            } else {
                bytes.try_reserve(chunk)
            };
            growth
                .or_else(|_| bytes.try_reserve_exact(chunk))
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        let n = reader
            .by_ref()
            .take(chunk as u64)
            .read_until(b'\n', bytes)?;
        *until_cancel_check -= n;
        if n == 0 || bytes.last() == Some(&b'\n') {
            return Ok(true);
        }
    }
}

fn matching_preview(regex: &Regex, text: &str) -> Option<String> {
    let text = text.trim_end();
    if text.len() <= MAX_LINE_PREVIEW_BYTES {
        return regex.is_match(text).then(|| text.to_owned());
    }
    let hit = regex.find(text)?;
    // Keep the original leading preview if the whole match fits. Otherwise
    // center the first match, leaving useful context on either side.
    let start = if hit.end() <= MAX_LINE_PREVIEW_BYTES {
        0
    } else {
        let before = MAX_LINE_PREVIEW_BYTES.saturating_sub(hit.len()) / 2;
        let start = hit
            .start()
            .saturating_sub(before)
            .min(text.len() - MAX_LINE_PREVIEW_BYTES);
        text.ceil_char_boundary(start)
    };
    let body = take_bytes_at_char_boundary(&text[start..], MAX_LINE_PREVIEW_BYTES);
    let mut preview = String::with_capacity(body.len() + 2 * '…'.len_utf8());
    if start != 0 {
        preview.push('…');
    }
    preview.push_str(body);
    if start + body.len() < text.len() {
        preview.push('…');
    }
    Some(preview)
}

impl Scanner {
    fn scan(&mut self, path: &Path, resume: Option<&Cursor>) -> Result<Scan, ToolError> {
        check_cancel(&self.cancel)?;
        let mut scan = Scan::default();
        if let Err(err) = self.read_file(path, resume, &mut scan) {
            check_cancel(&self.cancel)?;
            if err.kind() == io::ErrorKind::OutOfMemory {
                return Err(ToolError::RespondToModel(format!(
                    "grep_files could not allocate enough memory for a complete line in {}. Search incomplete.",
                    path.display()
                )));
            }
            if resume.is_some() {
                return Err(stale_cursor());
            }
            scan.skipped.unreadable += 1;
        }
        if let Some(cursor) = resume
            && !scan
                .hits
                .first()
                .is_some_and(|hit| hit.offset == cursor.offset && hit.line == cursor.line)
        {
            return Err(stale_cursor());
        }
        Ok(scan)
    }

    fn read_file(
        &mut self,
        path: &Path,
        resume: Option<&Cursor>,
        scan: &mut Scan,
    ) -> io::Result<()> {
        let file = match self.project_root.as_deref() {
            Some(root) => root.open(path)?,
            None => File::open(path)?,
        };
        let meta = file.metadata()?;
        scan.revision = digest((self.query, meta.len(), meta.modified().ok()));
        let mut reader = BufReader::with_capacity(STREAM_BUF_CAPACITY, file);
        let probe = reader.fill_buf()?;
        if probe[..probe.len().min(BINARY_CHECK_BYTES)].contains(&0) {
            return Ok(());
        }

        let (mut line, mut offset) = (1u64, 0u64);
        if let Some(cursor) = resume {
            if cursor.check != digest((scan.revision, cursor.path_id, cursor.line, cursor.offset))
                || cursor.offset >= meta.len()
                || cursor.line == 0
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            reader.seek(SeekFrom::Start(cursor.offset))?;
            line = cursor.line;
            offset = cursor.offset;
        }

        let mut until_cancel_check = STREAM_BUF_CAPACITY;
        loop {
            self.line.clear();
            // Declaration order guarantees the oversized Vec is released
            // before the lock, even on cancellation, early return or unwind.
            // Only line reading and matching hold the lock, never a channel
            // operation or the ordered merge.
            let _permit;
            let mut large;
            let bytes = if read_line_part(
                &mut reader,
                &mut self.line,
                &mut until_cancel_check,
                &self.cancel,
                Some(REUSABLE_LINE_BYTES),
            )? {
                &self.line
            } else {
                _permit = self
                    .large_line
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                until_cancel_check = 0;
                large = std::mem::take(&mut self.line);
                read_line_part(
                    &mut reader,
                    &mut large,
                    &mut until_cancel_check,
                    &self.cancel,
                    None,
                )?;
                if self.cancel.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                &large
            };
            if bytes.is_empty() {
                break;
            }
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    if let Some(preview) = matching_preview(&self.regex, text) {
                        scan.hits.push(Hit {
                            line,
                            offset,
                            preview,
                            skipped_before: std::mem::take(&mut scan.skipped),
                        });
                        // A single lookahead identifies the first omitted match.
                        if scan.hits.len() > self.limit {
                            break;
                        }
                    }
                }
                Err(_) => scan.skipped.invalid += 1,
            }
            offset += bytes.len() as u64;
            line += 1;
        }
        Ok(())
    }
}

struct Page {
    limit: usize,
    budget: usize,
    text: String,
    count: usize,
    skipped: Skipped,
    next: Option<String>,
    first_header_len: usize,
}

impl Page {
    fn merge(&mut self, relative: &Path, display: &str, scan: Scan) -> bool {
        let body_limit = self.budget.saturating_sub(FOOTER_RESERVE);
        for hit in scan.hits {
            self.skipped.add(hit.skipped_before);
            let header = format!("{display}:{}: ", hit.line);
            let needed = self.text.len() + 1 + header.len() + hit.preview.len();
            if self.count >= self.limit || (self.count > 0 && needed > body_limit) {
                let available = self.budget.saturating_sub(
                    self.text.len() + self.skipped.notice().len() + CURSOR_LABEL.len(),
                );
                self.next = Some(Cursor::encode(relative, &hit, scan.revision, available));
                return true;
            }
            if self.count != 0 {
                self.text.push('\n');
            }
            if self.count == 0 {
                self.first_header_len = header.len();
            }
            self.text.push_str(&header);
            self.text.push_str(&hit.preview);
            self.count += 1;
        }
        self.skipped.add(scan.skipped);
        false
    }

    fn finish(mut self) -> Result<ToolResult, ToolError> {
        let mut footer = self.skipped.notice();
        if let Some(next) = &self.next {
            footer.push_str(CURSOR_LABEL);
            footer.push_str(next);
        }
        if self.count == 0 {
            self.text.push_str(if footer.is_empty() {
                "No matches found."
            } else {
                "No matches in scanned text."
            });
        }
        let available = self.budget.saturating_sub(footer.len());
        if self.text.len() > available {
            // Only possible for a single long first match or a tiny budget.
            // Preserve the path and line number; never emit a broken token.
            let keep = self
                .text
                .floor_char_boundary(available.saturating_sub('…'.len_utf8()));
            if self.count != 1 || keep < self.first_header_len {
                return Err(ToolError::RespondToModel(
                    "grep_files output budget too small for the path and continuation. Narrow the search path.".into(),
                ));
            }
            self.text.truncate(keep);
            self.text.push('…');
        }
        self.text.push_str(&footer);
        Ok(match self.next {
            Some(next) => ToolResult::ok_with_metadata(self.text, json!({"next_cursor": next})),
            None => ToolResult::ok(self.text),
        })
    }
}

struct Worker {
    errors_before: u64,
    send: mpsc::SyncSender<PathBuf>,
    receive: mpsc::Receiver<(PathBuf, Result<Scan, ToolError>)>,
}

fn worker_error<T>(_: T) -> ToolError {
    ToolError::Fatal("grep_files worker stopped unexpectedly".into())
}

impl Worker {
    fn start<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        mut scanner: Scanner,
    ) -> Result<Self, ToolError> {
        let (send, jobs) = mpsc::sync_channel::<PathBuf>(1);
        let (done, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn_scoped(scope, move || {
                while let Ok(path) = jobs.recv() {
                    let scan = scanner.scan(&path, None);
                    if done.send((path, scan)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|err| ToolError::Fatal(format!("cannot start grep_files worker: {err}")))?;
        Ok(Self {
            send,
            receive,
            errors_before: 0,
        })
    }

    fn merge(&self, root: &Path, page: &mut Page) -> Result<bool, ToolError> {
        let (path, scan) = self.receive.recv().map_err(worker_error)?;
        page.skipped.unreadable += self.errors_before;
        let scan = scan?;
        if scan.hits.is_empty() {
            page.skipped.add(scan.skipped);
            return Ok(false);
        }
        let relative = path.strip_prefix(root).expect("walked descendant");
        Ok(page.merge(
            relative,
            &relative.to_string_lossy().replace('\\', "/"),
            scan,
        ))
    }
}

impl Scanner {
    fn directory(
        &mut self,
        root: &Path,
        matcher: Option<&GlobMatcher>,
        mut resume: Option<Cursor>,
        page: &mut Page,
    ) -> Result<(), ToolError> {
        let mut builder = WalkBuilder::new(root);
        builder
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .follow_links(false)
            .sort_by_file_name(std::ffi::OsStr::cmp);
        if resume.is_some() || self.project_root.is_some() {
            let restricted = self.project_root.is_some();
            let prefix = resume.as_ref().map(|c| c.prefix.clone());
            let base = root.to_owned();
            if restricted {
                builder.parents(false).git_global(false).git_exclude(false);
            }
            // Path ordering compares components, matching the walker's sorted
            // siblings even in the presence of names like "a" and "a.rs".
            builder.filter_entry(move |entry| {
                #[cfg(windows)]
                if restricted && entry.file_type().is_some_and(|kind| kind.is_dir())
                    && !entry.metadata().is_ok_and(|meta| !crate::project_file::linked(&meta))
                {
                    return false;
                }
                let rel = entry.path().strip_prefix(&base).unwrap_or(entry.path());
                prefix.as_ref().is_none_or(|p| rel >= p.as_path() || p.starts_with(rel))
            });
        }
        let concurrency = thread::available_parallelism().map_or(2, |n| n.get().min(4));
        thread::scope(|scope| {
            // One outstanding file per worker. The queue is in submission
            // order, so a fast later match can never displace an earlier one.
            let mut queue = VecDeque::<Worker>::new();
            let workers_cancel = self.cancel.child_token();
            let _stop = workers_cancel.clone().drop_guard();
            let mut pending_errors = 0;
            for entry in builder.build() {
                check_cancel(&self.cancel)?;
                let Ok(entry) = entry else {
                    if resume.is_none() {
                        pending_errors += 1;
                    }
                    continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let path = entry.path();
                let relative = path.strip_prefix(root).expect("walked descendant");
                if let Some(cursor) = &resume
                    && digest(relative) != cursor.path_id
                {
                    continue;
                }
                if let Some(matcher) = matcher
                    && !matcher.is_match(relative)
                    && !matcher.is_match(entry.file_name())
                {
                    continue;
                }
                if let Some(cursor) = resume.take() {
                    // Dense matches in a large file resume directly by byte
                    // offset, without repeatedly prefetching unrelated files.
                    let scan = self.scan(path, Some(&cursor))?;
                    if page.merge(
                        relative,
                        &relative.to_string_lossy().replace('\\', "/"),
                        scan,
                    ) {
                        return Ok(());
                    }
                    continue;
                }

                let mut worker = if queue.len() < concurrency {
                    Worker::start(
                        scope,
                        Scanner {
                            project_root: self.project_root.clone(),
                            regex: self.regex.clone(),
                            query: self.query,
                            limit: self.limit,
                            cancel: workers_cancel.child_token(),
                            line: Vec::new(),
                            large_line: Arc::clone(&self.large_line),
                        },
                    )?
                } else {
                    let worker = queue.pop_front().expect("full queue");
                    if worker.merge(root, page)? {
                        return Ok(());
                    }
                    worker
                };
                worker.errors_before = std::mem::take(&mut pending_errors);
                worker.send.send(entry.into_path()).map_err(worker_error)?;
                queue.push_back(worker);
            }
            if resume.is_some() {
                return Err(stale_cursor());
            }
            for worker in queue {
                if worker.merge(root, page)? {
                    return Ok(());
                }
            }
            page.skipped.unreadable += pending_errors;
            check_cancel(&self.cancel)
        })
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
            description: "Search UTF-8 text by regex in path-component and line order, respecting .gitignore. If next_cursor is present, pass it as cursor with the same search to continue."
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
                        "description": "Maximum matching lines per page (default 100, max 500)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Opaque next_cursor from the previous page. Keep pattern, path and include unchanged."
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

    fn replay_class(&self, _invocation: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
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
        let raw = args.path.as_deref().unwrap_or(".").to_owned();
        let target = invocation.context.resolve_path(&raw);
        if !invocation.context.is_read_allowed(&target) {
            return Err(ToolError::RespondToModel("检索目录已不在授权范围。".into()));
        }
        let project_root = invocation.context.restricted_project_root().map(Path::to_owned);
        let budget = invocation.context.truncation_policy.byte_budget();
        let cancel = invocation.context.cancel_token.clone();
        tokio::task::spawn_blocking(move || {
            check_cancel(&cancel)?;
            let project_root = project_root.as_deref()
                .map(crate::project_file::ReadRoot::pin)
                .transpose()
                .map_err(|_| ToolError::RespondToModel("项目目录已变更，无法检索。".into()))?
                .map(Arc::new);
            if !target.exists() {
                return Err(ToolError::RespondToModel(format!(
                    "path does not exist: {}",
                    target.display()
                )));
            }
            let regex = Regex::new(&args.pattern).map_err(|err| {
                ToolError::RespondToModel(format!(
                    "invalid regex pattern '{}': {err}",
                    args.pattern
                ))
            })?;
            let matcher = args
                .include
                .as_deref()
                .map(Glob::new)
                .transpose()
                .map_err(|err| ToolError::RespondToModel(format!("invalid include glob: {err}")))?
                .map(|glob| glob.compile_matcher());
            let resume = args.cursor.as_deref().map(Cursor::decode).transpose()?;
            let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
            let mut scanner = Scanner {
                project_root,
                regex,
                query: digest((&target, &args.pattern, &args.include)),
                limit,
                cancel,
                line: Vec::new(),
                large_line: Arc::new(Mutex::new(())),
            };
            let mut page = Page {
                limit,
                budget,
                text: String::new(),
                count: 0,
                skipped: Skipped::default(),
                next: None,
                first_header_len: 0,
            };

            if target.is_file() {
                let relative = Path::new("");
                if resume
                    .as_ref()
                    .is_some_and(|cursor| cursor.path_id != digest(relative))
                {
                    return Err(stale_cursor());
                }
                if matcher.as_ref().is_none_or(|m| {
                    m.is_match(&target)
                        || m.is_match(&raw)
                        || target.file_name().is_some_and(|name| m.is_match(name))
                }) {
                    let scan = scanner.scan(&target, resume.as_ref())?;
                    page.merge(relative, &raw, scan);
                } else if resume.is_some() {
                    return Err(stale_cursor());
                }
            } else if target.is_dir() {
                scanner.directory(&target, matcher.as_ref(), resume, &mut page)?;
            } else {
                return Err(ToolError::RespondToModel(
                    "grep_files requires a regular file or directory".into(),
                ));
            }
            check_cancel(&scanner.cancel)?;
            page.finish()
        })
        .await
        .map_err(|err| ToolError::Fatal(format!("grep_files task panicked: {err}")))?
    }
}
