use std::borrow::Cow;
use std::collections::HashSet;

use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::params;

use crate::error::StorageResult;

/// Match semantics for compiling a user query into an FTS5 `MATCH` expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtsMatchMode {
    /// Every normalized query group must match (high precision).
    StrictAnd,
    /// Any normalized query token may match (high recall fallback).
    RelaxedOr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenGroup<'a> {
    /// Contiguous CJK run stored as a source slice, avoiding one `String` per bigram.
    Cjk(&'a str),
    /// Code identifier slices are split lazily when normalization or query compilation needs them.
    CodeIdent { raw: &'a str },
    /// Generic non-ASCII non-CJK alphanumeric token (lowercased).
    UnicodeWord(String),
}

/// Returns true if `c` belongs to CJK ideographs, Hiragana, Katakana, or Hangul syllables.
#[inline]
pub fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0x20000..=0x323AF // CJK Extensions B..G
    )
}

/// Lazily splits an ASCII / code identifier along `snake_case` (`_`) and `camelCase` /
/// `ACRONYMWord` boundaries without allocating an intermediate token vector.
struct CodePartIter<'a> {
    segments: std::str::Split<'a, char>,
    current: Option<&'a str>,
    start: usize,
}

impl<'a> CodePartIter<'a> {
    fn new(ident: &'a str) -> Self {
        Self {
            segments: ident.split('_'),
            current: None,
            start: 0,
        }
    }
}

impl<'a> Iterator for CodePartIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(segment) = self.current {
                let bytes = segment.as_bytes();
                for index in self.start.saturating_add(1)..bytes.len() {
                    let previous = bytes[index - 1];
                    let current = bytes[index];
                    let next = bytes.get(index + 1).copied();

                    let lower_or_digit_to_upper = (previous.is_ascii_lowercase()
                        || previous.is_ascii_digit())
                        && current.is_ascii_uppercase();
                    let acronym_end = previous.is_ascii_uppercase()
                        && current.is_ascii_uppercase()
                        && next.is_some_and(|next| next.is_ascii_lowercase());

                    if lower_or_digit_to_upper || acronym_end {
                        let start = self.start;
                        self.start = index;
                        return Some(&segment[start..index]);
                    }
                }

                if self.start < bytes.len() {
                    let start = self.start;
                    self.current = None;
                    self.start = 0;
                    return Some(&segment[start..]);
                }

                self.current = None;
                self.start = 0;
            }

            self.current = self.segments.find(|segment| !segment.is_empty());
            self.current?;
        }
    }
}

fn code_parts(ident: &str) -> CodePartIter<'_> {
    CodePartIter::new(ident)
}

fn tokenize_groups(input: &str) -> Vec<TokenGroup<'_>> {
    let mut groups = Vec::new();
    let mut chars = input.char_indices().peekable();

    while let Some((start, c)) = chars.next() {
        if is_cjk_char(c) {
            let mut end = start + c.len_utf8();
            while let Some((next_start, next)) = chars.peek().copied() {
                if !is_cjk_char(next) {
                    break;
                }
                end = next_start + next.len_utf8();
                chars.next();
            }
            groups.push(TokenGroup::Cjk(&input[start..end]));
        } else if c.is_ascii_alphanumeric() || c == '_' {
            let mut end = start + c.len_utf8();
            while let Some((next_start, next)) = chars.peek().copied() {
                if !(next.is_ascii_alphanumeric() || next == '_') {
                    break;
                }
                end = next_start + next.len_utf8();
                chars.next();
            }
            let raw = &input[start..end];
            if !raw.trim_matches('_').is_empty() {
                groups.push(TokenGroup::CodeIdent { raw });
            }
        } else if c.is_alphabetic() || c.is_numeric() {
            let mut end = start + c.len_utf8();
            while let Some((next_start, next)) = chars.peek().copied() {
                if is_cjk_char(next)
                    || next.is_ascii_alphanumeric()
                    || next == '_'
                    || !(next.is_alphabetic() || next.is_numeric())
                {
                    break;
                }
                end = next_start + next.len_utf8();
                chars.next();
            }
            let word: String = input[start..end]
                .chars()
                .flat_map(|ch| ch.to_lowercase())
                .collect();
            if !word.is_empty() {
                groups.push(TokenGroup::UnicodeWord(word));
            }
        }
    }

    groups
}

/// Iterates CJK unigram/bigram slices without allocating token strings.
struct CjkTokenIter<'a> {
    run: &'a str,
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
    emitted: bool,
}

impl<'a> CjkTokenIter<'a> {
    fn new(run: &'a str) -> Self {
        Self {
            run,
            chars: run.char_indices().peekable(),
            emitted: false,
        }
    }
}

impl<'a> Iterator for CjkTokenIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let (start, _) = self.chars.next()?;
        if let Some((next_start, next_char)) = self.chars.peek().copied() {
            self.emitted = true;
            Some(&self.run[start..next_start + next_char.len_utf8()])
        } else if !self.emitted {
            self.emitted = true;
            Some(&self.run[start..])
        } else {
            None
        }
    }
}

fn cjk_tokens(run: &str) -> CjkTokenIter<'_> {
    CjkTokenIter::new(run)
}

#[inline]
fn push_ascii_lower_token(buf: &mut String, token: &str) {
    if token.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push(' ');
    }
    for byte in token.bytes() {
        buf.push(byte.to_ascii_lowercase() as char);
    }
}

fn quote_ascii_token(token: &str) -> String {
    let mut out = String::with_capacity(token.len() + 2);
    push_quoted_ascii_token(&mut out, token);
    out
}

fn push_quoted_ascii_token(out: &mut String, token: &str) {
    out.push('"');
    for byte in token.bytes() {
        let ch = byte.to_ascii_lowercase() as char;
        if ch != '"' {
            out.push(ch);
        }
    }
    out.push('"');
}

fn compile_code_ident_strict(raw: &str) -> String {
    let mut parts = code_parts(raw);
    let Some(first) = parts.next() else {
        return String::new();
    };
    let Some(second) = parts.next() else {
        return quote_ascii_token(first);
    };

    let mut seen_parts = Vec::new();
    let mut sub_expression = String::new();
    for part in std::iter::once(first)
        .chain(std::iter::once(second))
        .chain(parts)
    {
        if seen_parts
            .iter()
            .any(|seen: &&str| seen.eq_ignore_ascii_case(part))
        {
            continue;
        }
        if !sub_expression.is_empty() {
            sub_expression.push_str(" AND ");
        }
        push_quoted_ascii_token(&mut sub_expression, part);
        seen_parts.push(part);
    }

    let full = raw.trim_matches('_');
    let mut expression = String::with_capacity(full.len() + sub_expression.len() + 9);
    expression.push('(');
    push_quoted_ascii_token(&mut expression, full);
    expression.push_str(" OR (");
    expression.push_str(&sub_expression);
    expression.push_str("))");
    expression
}

fn lowercase_ascii_cow(token: &str) -> Cow<'_, str> {
    if token.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(token.to_ascii_lowercase())
    } else {
        Cow::Borrowed(token)
    }
}

/// Pure Rust normalizer applied at **index time** for the single hybrid CJK + Code FTS5 table.
///
/// - Contiguous CJK runs of length >= 2 emit bigrams only (preventing unigram flood).
/// - Isolated single CJK characters emit as unigrams so single-char terms remain searchable.
/// - ASCII / code identifiers emit both their full lowercased form (when compound) and their
///   `snake_case` + `camelCase` lowercased subtokens.
pub fn normalize_for_fts_index(input: &str) -> String {
    let groups = tokenize_groups(input);
    let mut out = String::with_capacity(input.len().saturating_mul(2));

    let push_tok = |buf: &mut String, tok: &str| {
        if tok.is_empty() {
            return;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(tok);
    };

    for group in groups {
        match group {
            TokenGroup::Cjk(run) => {
                for token in cjk_tokens(run) {
                    push_tok(&mut out, token);
                }
            }
            TokenGroup::CodeIdent { raw } => {
                let mut parts = code_parts(raw);
                if let Some(first) = parts.next() {
                    if let Some(second) = parts.next() {
                        push_ascii_lower_token(&mut out, raw.trim_matches('_'));
                        push_ascii_lower_token(&mut out, first);
                        push_ascii_lower_token(&mut out, second);
                        for part in parts {
                            push_ascii_lower_token(&mut out, part);
                        }
                    } else {
                        push_ascii_lower_token(&mut out, first);
                    }
                }
            }
            TokenGroup::UnicodeWord(word) => push_tok(&mut out, &word),
        }
    }

    out
}

/// Quotes a single normalized token for FTS5, neutralizing any FTS5 syntax metacharacters.
fn quote_fts_token(tok: &str) -> String {
    let mut out = String::with_capacity(tok.len() + 2);
    out.push('"');
    for c in tok.chars() {
        if c != '"' {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// Pure Rust query compiler using the **exact same normalizer** as index time.
///
/// Returns `None` if the input contains no searchable tokens.
pub fn compile_fts_query(raw_query: &str, mode: FtsMatchMode) -> Option<String> {
    let groups = tokenize_groups(raw_query);
    if groups.is_empty() {
        return None;
    }

    match mode {
        FtsMatchMode::StrictAnd => {
            let mut clauses = Vec::with_capacity(groups.len());
            let mut seen_clauses = HashSet::new();

            for group in groups {
                let clause = match group {
                    TokenGroup::Cjk(run) => {
                        let mut seen = HashSet::new();
                        let mut quoted = Vec::new();
                        for token in cjk_tokens(run) {
                            if seen.insert(token) {
                                quoted.push(quote_fts_token(token));
                            }
                        }
                        if quoted.is_empty() {
                            continue;
                        }
                        if quoted.len() == 1 {
                            quoted.into_iter().next().unwrap_or_default()
                        } else {
                            format!("({})", quoted.join(" AND "))
                        }
                    }
                    TokenGroup::CodeIdent { raw } => compile_code_ident_strict(raw),
                    TokenGroup::UnicodeWord(word) => quote_fts_token(&word),
                };

                if !clause.is_empty() && seen_clauses.insert(clause.clone()) {
                    clauses.push(clause);
                }
            }

            if clauses.is_empty() {
                None
            } else {
                Some(clauses.join(" AND "))
            }
        }
        FtsMatchMode::RelaxedOr => {
            let mut seen: HashSet<Cow<'_, str>> = HashSet::new();
            let mut terms = Vec::new();
            for group in &groups {
                match group {
                    TokenGroup::Cjk(run) => {
                        for token in cjk_tokens(run) {
                            if seen.insert(Cow::Borrowed(token)) {
                                terms.push(quote_fts_token(token));
                            }
                        }
                    }
                    TokenGroup::CodeIdent { raw } => {
                        let mut parts = code_parts(raw);
                        if let Some(first) = parts.next() {
                            if let Some(second) = parts.next() {
                                let full = raw.trim_matches('_');
                                if seen.insert(lowercase_ascii_cow(full)) {
                                    terms.push(quote_ascii_token(full));
                                }
                                for part in std::iter::once(first)
                                    .chain(std::iter::once(second))
                                    .chain(parts)
                                {
                                    if seen.insert(lowercase_ascii_cow(part)) {
                                        terms.push(quote_ascii_token(part));
                                    }
                                }
                            } else if seen.insert(lowercase_ascii_cow(first)) {
                                terms.push(quote_ascii_token(first));
                            }
                        }
                    }
                    TokenGroup::UnicodeWord(word) => {
                        if seen.insert(Cow::Borrowed(word.as_str())) {
                            terms.push(quote_fts_token(word));
                        }
                    }
                }
            }
            if terms.is_empty() {
                None
            } else {
                Some(terms.join(" OR "))
            }
        }
    }
}

/// Inserts or replaces a document in `search_fts` in $O(\log N)$ time using `search_fts_map`
/// (avoiding full-table virtual table scans on UNINDEXED columns).
pub fn upsert_fts_document(
    conn: &Connection,
    entity_kind: &str,
    entity_id: &str,
    scope_id: &str,
    layer: &str,
    title: &str,
    body: &str,
) -> StorageResult<()> {
    delete_fts_document(conn, entity_kind, entity_id)?;

    let title_norm = normalize_for_fts_index(title);
    let body_norm = normalize_for_fts_index(body);
    if title_norm.is_empty() && body_norm.is_empty() {
        return Ok(());
    }

    conn.execute(
        "INSERT INTO search_fts (entity_kind, entity_id, scope_id, layer, title_norm, body_norm)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            entity_kind,
            entity_id,
            scope_id,
            layer,
            title_norm,
            body_norm
        ],
    )?;
    let rowid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO search_fts_map (entity_kind, entity_id, fts_rowid)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(entity_kind, entity_id) DO UPDATE SET fts_rowid = excluded.fts_rowid",
        params![entity_kind, entity_id, rowid],
    )?;
    Ok(())
}

/// Deletes a document from `search_fts` via $O(\log N)$ primary key lookup on `search_fts_map`.
pub fn delete_fts_document(
    conn: &Connection,
    entity_kind: &str,
    entity_id: &str,
) -> StorageResult<()> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT fts_rowid FROM search_fts_map WHERE entity_kind = ?1 AND entity_id = ?2",
            params![entity_kind, entity_id],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(rowid) = existing {
        conn.execute("DELETE FROM search_fts WHERE rowid = ?1", params![rowid])?;
        conn.execute(
            "DELETE FROM search_fts_map WHERE entity_kind = ?1 AND entity_id = ?2",
            params![entity_kind, entity_id],
        )?;
    }
    Ok(())
}

/// Converts a SQLite FTS5 `bm25(...)` score (where more negative is better) into a
/// deterministic, non-float relevance score in basis points (`0..=10000`, higher = better).
pub fn bm25_to_relevance_bps(bm25_raw: f64) -> u16 {
    if !bm25_raw.is_finite() {
        return 0;
    }
    // FTS5 bm25 returns negative numbers; magnitude grows with relevance.
    let mag = (-bm25_raw).max(0.0);
    // Smooth saturating map: mag / (mag + 4.0) in [0, 1).
    let normalized = mag / (mag + 4.0);
    let bps = (normalized * 10_000.0).round();
    if bps <= 0.0 {
        0
    } else if bps >= 10_000.0 {
        10_000
    } else {
        bps as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_preserves_cjk_bigrams_and_identifier_boundaries() {
        assert_eq!(normalize_for_fts_index("中文搜索"), "中文 文搜 搜索");
        assert_eq!(normalize_for_fts_index("a中文"), "a 中文");
        assert_eq!(
            normalize_for_fts_index("HTTPServer userID2Value"),
            "httpserver http server userid2value user id2 value"
        );
        assert_eq!(
            normalize_for_fts_index("snake__Case"),
            "snake__case snake case"
        );
        assert_eq!(normalize_for_fts_index("___"), "");
        assert_eq!(normalize_for_fts_index("ß CAFÉ"), "ß caf é");
    }

    #[test]
    fn fts_query_preserves_cjk_dedup_and_code_escaping() {
        assert_eq!(
            compile_fts_query("中中 文文", FtsMatchMode::StrictAnd).as_deref(),
            Some("\"中中\" AND \"文文\"")
        );
        assert_eq!(
            compile_fts_query("x_y", FtsMatchMode::StrictAnd).as_deref(),
            Some("(\"x_y\" OR (\"x\" AND \"y\"))")
        );
        assert_eq!(
            compile_fts_query("HTTPServer", FtsMatchMode::RelaxedOr).as_deref(),
            Some("\"httpserver\" OR \"http\" OR \"server\"")
        );
        assert_eq!(
            compile_fts_query("foo_FOO", FtsMatchMode::StrictAnd).as_deref(),
            Some("(\"foo_foo\" OR (\"foo\"))")
        );
        assert_eq!(
            compile_fts_query("Foo foo", FtsMatchMode::RelaxedOr).as_deref(),
            Some("\"foo\"")
        );
        assert_eq!(compile_fts_query("___ !!!", FtsMatchMode::StrictAnd), None);
    }

    #[test]
    fn tokenize_large_cjk_run_keeps_one_group() {
        let input = "中".repeat(100_000);
        let groups = tokenize_groups(&input);
        assert_eq!(groups.len(), 1);
        assert!(matches!(groups[0], TokenGroup::Cjk(run) if run.len() == input.len()));
        assert_eq!(normalize_for_fts_index("汉"), "汉");
    }

    #[test]
    fn cjk_tokens_emit_bigrams_and_single_character_unigrams() {
        assert_eq!(cjk_tokens("汉").collect::<Vec<_>>(), ["汉"]);
        assert_eq!(cjk_tokens("中文").collect::<Vec<_>>(), ["中文"]);
        assert_eq!(
            cjk_tokens("中文搜索").collect::<Vec<_>>(),
            ["中文", "文搜", "搜索"]
        );
        assert_eq!(cjk_tokens("漢かな").collect::<Vec<_>>(), ["漢か", "かな"]);
    }
}
