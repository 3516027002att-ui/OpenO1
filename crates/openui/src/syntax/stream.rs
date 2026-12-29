//! Single-pass O(Δ) amortized incremental streaming fence & statement-boundary FSM.
//!
//! Improvements over `@openuidev/lang-core@1.4.2` `parser.ts`:
//! - Never re-runs preprocessing over the whole buffer on `push()`.
//! - Eliminates the dead `ternaryDepth > 0` branch inside `ternaryDepth <= 0`.
//! - Keeps unchanged completed statements as immutable `Arc<Stmt>` and only
//!   re-parses the actively growing tail statement into `pending`.
//! - Skips ```` ```openui-js ```` blocks and ignores `]]>openui:scripts` trailers.

use std::collections::HashMap;
use std::sync::Arc;

use crate::syntax::ast::{Stmt, StmtId};
use crate::syntax::parser::parse_statement;
use crate::{Diagnostic, ErrorCode, MAX_AST_NODES, MAX_SOURCE_BYTES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseMode {
    /// Input is pure OpenUI Lang source (no surrounding prose/fences required).
    OpenUiOnly,
    /// Input is a mixed LLM response stream containing fenced `openui` / `openui-lang` blocks.
    AutoFenced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrQuote {
    None,
    Single,
    Double,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentMode {
    None,
    Line,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FenceState {
    Outside,
    /// Currently parsing a ```openui / ```openui-lang block.
    InOpenUi { ticks: usize },
    /// Currently skipping a ```openui-js / non-openui fenced block.
    InSkipped { ticks: usize },
    /// Hit `]]>openui:scripts` (Cloud Bundle JS trailer) — ignore remainder.
    InCloudScripts,
}

pub struct StreamParser {
    mode: ParseMode,
    raw: String,
    raw_cursor: usize,
    line_buf: String,
    line_start_offset: usize,
    fence: FenceState,
    // Statement-boundary FSM state (maintained incrementally across chunks)
    stmt_buf: String,
    stmt_start_offset: usize,
    str_quote: StrQuote,
    escaped: bool,
    comment: CommentMode,
    paren_depth: usize,
    brace_depth: usize,
    bracket_depth: usize,
    /// Container `(paren, brace, bracket)` depths at each open `?` ternary operator
    /// so object-literal colons inside `{ k: v }` never close an outer ternary.
    ternary_stack: Vec<(usize, usize, usize)>,
    /// True once a top-level line has finished without a trailing continuation token,
    /// awaiting the next line's leading token to distinguish forward continuations
    /// (`.`, `||`, `&&`, `??`, `?`, `:`) from a brand-new statement.
    pending_line_break: bool,
    // Parsed statement store (immutable Arcs for settled statements)
    stmts: Vec<Arc<Stmt>>,
    by_name: HashMap<String, usize>,
    pending: Option<Arc<Stmt>>,
    diagnostics: Vec<Diagnostic>,
    total_nodes: usize,
    next_stmt_id: u32,
    budget_exceeded: bool,
    implicit_close_on_eof: bool,
}

impl StreamParser {
    pub fn new(mode: ParseMode) -> Self {
        Self {
            mode,
            raw: String::new(),
            raw_cursor: 0,
            line_buf: String::new(),
            line_start_offset: 0,
            fence: match mode {
                ParseMode::OpenUiOnly => FenceState::InOpenUi { ticks: 0 },
                ParseMode::AutoFenced => FenceState::Outside,
            },
            stmt_buf: String::new(),
            stmt_start_offset: 0,
            str_quote: StrQuote::None,
            escaped: false,
            comment: CommentMode::None,
            paren_depth: 0,
            brace_depth: 0,
            bracket_depth: 0,
            ternary_stack: Vec::new(),
            pending_line_break: false,
            stmts: Vec::new(),
            by_name: HashMap::new(),
            pending: None,
            diagnostics: Vec::new(),
            total_nodes: 0,
            next_stmt_id: 0,
            budget_exceeded: false,
            implicit_close_on_eof: false,
        }
    }

    /// Enables spec §4 rule 2 implicit closing (trailing escape + quote + brackets)
    /// when a stream finishes mid-token. Strict mode (`false`, default) preserves
    /// `parse-failed` errors for Edit Mode patch validation.
    pub fn set_implicit_close_on_eof(&mut self, enabled: bool) {
        self.implicit_close_on_eof = enabled;
    }

    pub fn raw_source(&self) -> &str {
        &self.raw
    }

    pub fn statements(&self) -> &[Arc<Stmt>] {
        &self.stmts
    }

    pub fn pending(&self) -> Option<&Arc<Stmt>> {
        self.pending.as_ref()
    }

    pub fn stmt_by_name(&self, name: &str) -> Option<&Arc<Stmt>> {
        if let Some(p) = &self.pending
            && p.name == name
        {
            return Some(p);
        }
        self.by_name.get(name).map(|&idx| &self.stmts[idx])
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn is_inside_openui_fence(&self) -> bool {
        matches!(self.fence, FenceState::InOpenUi { .. })
    }

    /// Replaces the entire source cleanly (convenience for non-streaming loads or CAS merges).
    pub fn set_source(&mut self, source: &str) {
        let mode = self.mode;
        let implicit = self.implicit_close_on_eof;
        *self = Self::new(mode);
        self.implicit_close_on_eof = implicit;
        self.push(source);
        self.finish();
    }

    /// Incrementally appends `chunk` in amortized O(chunk.len()) time.
    pub fn push(&mut self, chunk: &str) {
        if self.budget_exceeded || chunk.is_empty() {
            return;
        }
        if self.raw.len().saturating_add(chunk.len()) > MAX_SOURCE_BYTES {
            self.budget_exceeded = true;
            self.diagnostics.push(Diagnostic::error(
                ErrorCode::TooLarge,
                format!("OpenUI source exceeded {MAX_SOURCE_BYTES} bytes limit"),
            ));
            return;
        }
        self.raw.push_str(chunk);

        // Scan only newly appended bytes.
        while self.raw_cursor < self.raw.len() {
            let nl_rel = self.raw[self.raw_cursor..].find('\n');
            match nl_rel {
                Some(rel) => {
                    let end = self.raw_cursor + rel;
                    self.line_buf.push_str(&self.raw[self.raw_cursor..end]);
                    let line_start = self.line_start_offset;
                    self.raw_cursor = end + 1;
                    self.line_start_offset = self.raw_cursor;
                    let line = std::mem::take(&mut self.line_buf);
                    self.process_complete_line(&line, line_start, true);
                }
                None => {
                    let tail = &self.raw[self.raw_cursor..];
                    self.line_buf.push_str(tail);
                    self.raw_cursor = self.raw.len();
                    break;
                }
            }
        }
        self.update_pending_preview();
    }

    /// Flushes any trailing line or unclosed fence (handles mid-stream aborts cleanly).
    pub fn finish(&mut self) {
        if self.budget_exceeded {
            return;
        }
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            let start = self.line_start_offset;
            self.process_complete_line(&line, start, false);
        }
        if matches!(self.fence, FenceState::InOpenUi { .. }) {
            self.flush_stmt(true);
        }
        self.pending = None;
    }

    fn process_complete_line(&mut self, line: &str, line_start: usize, had_newline: bool) {
        if matches!(self.fence, FenceState::InCloudScripts) {
            return;
        }
        // Reject Cloud Bundle script trailer immediately (zero JS execution).
        if let Some(pos) = line.find("]]>openui:scripts") {
            let prefix = &line[..pos];
            if matches!(self.fence, FenceState::InOpenUi { .. }) {
                if !prefix.trim().is_empty() {
                    self.feed_openui_text(prefix, line_start, false);
                }
                self.flush_stmt(true);
            }
            self.fence = FenceState::InCloudScripts;
            self.diagnostics.push(Diagnostic::warning(
                ErrorCode::NotAllowed,
                "ignored disallowed `]]>openui:scripts` segment",
            ));
            return;
        }

        if self.mode == ParseMode::AutoFenced {
            let trimmed_start = line.trim_start();
            let leading_ws = line.len() - trimmed_start.len();
            let ticks = count_leading_backticks(trimmed_start);

            match self.fence.clone() {
                FenceState::Outside => {
                    if ticks >= 3 {
                        let after_ticks = &trimmed_start[ticks..];
                        let (lang, rest) = split_fence_header(after_ticks);
                        let lang_lower = lang.to_ascii_lowercase();
                        if matches!(lang_lower.as_str(), "openui" | "openui-lang") {
                            self.fence = FenceState::InOpenUi { ticks };
                            // Support code placed on the fence opening line itself.
                            if !rest.trim().is_empty() {
                                let code_off = line_start + leading_ws + ticks + lang.len()
                                    + (after_ticks.len() - lang.len() - rest.len());
                                self.feed_openui_text(rest, code_off, had_newline);
                            }
                        } else {
                            self.fence = FenceState::InSkipped { ticks };
                        }
                    }
                    return;
                }
                FenceState::InSkipped { ticks: open_ticks } => {
                    if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                        self.fence = FenceState::Outside;
                    }
                    return;
                }
                FenceState::InOpenUi { ticks: open_ticks } => {
                    if open_ticks >= 3
                        && ticks >= open_ticks
                        && trimmed_start[ticks..].trim().is_empty()
                    {
                        self.flush_stmt(true);
                        self.fence = FenceState::Outside;
                        return;
                    }
                }
                FenceState::InCloudScripts => return,
            }
        }

        // Resolve any held top-level line break before feeding the new line:
        // forward continuation lines (starting with `.`, `?`, `:`, `&&`, `||`, `??`)
        // attach to the previous statement instead of splitting it.
        if self.pending_line_break {
            let trimmed = line.trim_start();
            if !trimmed.is_empty() {
                if starts_with_continuation(trimmed) {
                    self.stmt_buf.push('\n');
                    self.pending_line_break = false;
                } else {
                    self.flush_stmt(true);
                }
            }
        }

        self.feed_openui_text(line, line_start, had_newline);
    }

    fn feed_openui_text(&mut self, text: &str, text_start: usize, had_newline: bool) {
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut seg_start = 0;

        while i < bytes.len() {
            let b = bytes[i];
            if self.comment == CommentMode::Line {
                i += 1;
                continue;
            }
            if self.comment == CommentMode::Block {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    self.comment = CommentMode::None;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if self.str_quote != StrQuote::None {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if (self.str_quote == StrQuote::Single && b == b'\'')
                    || (self.str_quote == StrQuote::Double && b == b'"')
                {
                    self.str_quote = StrQuote::None;
                }
                i += 1;
                continue;
            }

            // Outside string/comment.
            if b == b'#' {
                self.comment = CommentMode::Line;
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                self.comment = CommentMode::Line;
                i += 2;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                self.comment = CommentMode::Block;
                i += 2;
                continue;
            }
            match b {
                b'\'' => self.str_quote = StrQuote::Single,
                b'"' => self.str_quote = StrQuote::Double,
                b'(' => self.paren_depth += 1,
                b')' => self.paren_depth = self.paren_depth.saturating_sub(1),
                b'{' => self.brace_depth += 1,
                b'}' => self.brace_depth = self.brace_depth.saturating_sub(1),
                b'[' => self.bracket_depth += 1,
                b']' => self.bracket_depth = self.bracket_depth.saturating_sub(1),
                b'?' => {
                    if bytes.get(i + 1) == Some(&b'?') {
                        i += 1; // nullish `??`, not ternary
                    } else {
                        self.ternary_stack
                            .push((self.paren_depth, self.brace_depth, self.bracket_depth));
                    }
                }
                b':' => {
                    let cur = (self.paren_depth, self.brace_depth, self.bracket_depth);
                    if self.ternary_stack.last() == Some(&cur) {
                        self.ternary_stack.pop();
                    }
                }
                b';' if self.at_top_level() => {
                    self.append_stmt_slice(&text[seg_start..i], text_start + seg_start);
                    self.flush_stmt(true);
                    seg_start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }

        if seg_start < bytes.len() {
            self.append_stmt_slice(&text[seg_start..], text_start + seg_start);
        }

        if self.comment == CommentMode::Line {
            self.comment = CommentMode::None;
        }

        if had_newline {
            if self.at_top_level() && !self.stmt_buf.trim().is_empty() {
                if !ends_with_continuation(&self.stmt_buf) {
                    self.pending_line_break = true;
                } else {
                    self.stmt_buf.push('\n');
                    self.pending_line_break = false;
                }
            } else if !self.stmt_buf.is_empty() {
                self.stmt_buf.push('\n');
                self.pending_line_break = false;
            }
        }
    }

    #[inline]
    fn at_top_level(&self) -> bool {
        self.str_quote == StrQuote::None
            && self.comment == CommentMode::None
            && self.paren_depth == 0
            && self.brace_depth == 0
            && self.bracket_depth == 0
            && self.ternary_stack.is_empty()
    }

    fn append_stmt_slice(&mut self, slice: &str, abs_offset: usize) {
        if self.stmt_buf.is_empty() {
            self.stmt_start_offset = abs_offset;
        }
        self.stmt_buf.push_str(slice);
    }

    fn flush_stmt(&mut self, record_diag: bool) {
        let buf = std::mem::take(&mut self.stmt_buf);
        let start = self.stmt_start_offset;
        // Reset boundary flags for the next statement.
        self.str_quote = StrQuote::None;
        self.escaped = false;
        self.comment = CommentMode::None;
        self.paren_depth = 0;
        self.brace_depth = 0;
        self.bracket_depth = 0;
        self.ternary_stack.clear();
        self.pending_line_break = false;

        if buf.trim().is_empty() || is_comment_only(&buf) {
            return;
        }

        let remaining = MAX_AST_NODES.saturating_sub(self.total_nodes);
        let id = StmtId(self.next_stmt_id);
        let parse_res = parse_statement(
            id,
            &buf,
            u32::try_from(start).unwrap_or(u32::MAX),
            remaining,
        )
        .or_else(|orig_err| {
            if self.implicit_close_on_eof {
                let closed = close_implicit(&buf);
                parse_statement(
                    id,
                    &closed,
                    u32::try_from(start).unwrap_or(u32::MAX),
                    remaining,
                )
                .map_err(|_| orig_err)
            } else {
                Err(orig_err)
            }
        });
        match parse_res {
            Ok(stmt) => {
                self.next_stmt_id = self.next_stmt_id.saturating_add(1);
                self.total_nodes = self.total_nodes.saturating_add(stmt.arena.nodes.len());
                if let Some(&idx) = self.by_name.get(&stmt.name) {
                    self.stmts[idx] = stmt;
                } else {
                    let idx = self.stmts.len();
                    self.by_name.insert(stmt.name.clone(), idx);
                    self.stmts.push(stmt);
                }
            }
            Err(diag) => {
                if record_diag {
                    self.diagnostics.push(diag);
                }
            }
        }
    }

    fn update_pending_preview(&mut self) {
        if !matches!(self.fence, FenceState::InOpenUi { .. }) {
            self.pending = None;
            return;
        }
        // Avoid wasted reparses on every streamed byte while inside an open string/comment
        // or an unusually large single statement.
        if self.str_quote != StrQuote::None
            || self.comment != CommentMode::None
            || self.stmt_buf.len().saturating_add(self.line_buf.len()) > 32 * 1024
        {
            return;
        }
        let mut preview = self.stmt_buf.clone();
        if !self.line_buf.is_empty() {
            if !preview.is_empty() && !preview.ends_with('\n') {
                preview.push('\n');
            }
            preview.push_str(&self.line_buf);
        }
        if preview.trim().is_empty() {
            self.pending = None;
            return;
        }
        let start = if self.stmt_buf.is_empty() {
            self.line_start_offset
        } else {
            self.stmt_start_offset
        };
        let remaining = MAX_AST_NODES.saturating_sub(self.total_nodes);
        let preview_id = StmtId(self.next_stmt_id);
        let closed = close_implicit(&preview);
        self.pending = parse_statement(
            preview_id,
            &closed,
            u32::try_from(start).unwrap_or(u32::MAX),
            remaining,
        )
        .ok();
    }
}

/// Closes an unterminated string literal (escaping a dangling trailing `\`) and
/// any unclosed `(`, `[`, `{` delimiters in reverse order per spec §4 rule 2.
fn close_implicit(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut quote = StrQuote::None;
    let mut escaped = false;
    let mut comment = CommentMode::None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match comment {
            CommentMode::Line => {
                if b == b'\n' {
                    comment = CommentMode::None;
                }
                i += 1;
                continue;
            }
            CommentMode::Block => {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    comment = CommentMode::None;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            CommentMode::None => {}
        }
        if quote != StrQuote::None {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if (quote == StrQuote::Single && b == b'\'')
                || (quote == StrQuote::Double && b == b'"')
            {
                quote = StrQuote::None;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            comment = CommentMode::Line;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            comment = CommentMode::Line;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            comment = CommentMode::Block;
            i += 2;
            continue;
        }
        match b {
            b'\'' => quote = StrQuote::Single,
            b'"' => quote = StrQuote::Double,
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' if stack.last() == Some(&b) => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    let mut out = String::with_capacity(src.len() + stack.len() + 2);
    out.push_str(src);
    if quote != StrQuote::None {
        if escaped {
            out.push('\\');
        }
        out.push(if quote == StrQuote::Double { '"' } else { '\'' });
    }
    while let Some(close) = stack.pop() {
        out.push(close as char);
    }
    out
}

fn is_comment_only(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            return false;
        }
    }
    true
}

fn count_leading_backticks(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b'`').count()
}

fn split_fence_header(after_ticks: &str) -> (&str, &str) {
    let trimmed = after_ticks.trim_start();
    let end = trimmed
        .find(|c: char| c.is_whitespace())
        .unwrap_or(trimmed.len());
    let lang = &trimmed[..end];
    let rest = trimmed[end..].trim_start();
    (lang, rest)
}

fn starts_with_continuation(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    match bytes[0] {
        b'.' | b'?' | b':' => true,
        b'|' => bytes.get(1) == Some(&b'|'),
        b'&' => bytes.get(1) == Some(&b'&'),
        _ => false,
    }
}

fn strip_trailing_comments(s: &str) -> &str {
    // Strip trailing `// ...` and `/* ... */` outside strings so comments ending in `+`/`?`
    // do not prevent flushing a completed statement.
    let mut best = s.trim_end();
    loop {
        if let Some(last_nl) = best.rfind('\n') {
            let line = &best[last_nl + 1..];
            if let Some(pos) = find_unquoted_line_comment(line) {
                best = best[..last_nl + 1 + pos].trim_end();
                continue;
            }
        } else if let Some(pos) = find_unquoted_line_comment(best) {
            best = best[..pos].trim_end();
            continue;
        }
        if best.ends_with("*/")
            && let Some(open) = best.rfind("/*")
        {
            best = best[..open].trim_end();
            continue;
        }
        break;
    }
    best
}

fn find_unquoted_line_comment(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote = StrQuote::None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != StrQuote::None {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if (quote == StrQuote::Single && b == b'\'')
                || (quote == StrQuote::Double && b == b'"')
            {
                quote = StrQuote::None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            quote = StrQuote::Single;
        } else if b == b'"' {
            quote = StrQuote::Double;
        } else if b == b'#' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn ends_with_continuation(s: &str) -> bool {
    let trimmed = strip_trailing_comments(s);
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let last = bytes[bytes.len() - 1];
    matches!(last, b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b',' | b'?' | b':' | b'&' | b'|')
}
