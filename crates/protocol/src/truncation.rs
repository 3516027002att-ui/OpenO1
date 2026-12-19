use std::ops::Range;

use serde::Deserialize;
use serde::Serialize;

const APPROX_BYTES_PER_TOKEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "limit", rename_all = "snake_case")]
pub enum TruncationPolicy {
    Bytes(usize),
    Tokens(usize),
}

impl Default for TruncationPolicy {
    fn default() -> Self {
        Self::Tokens(10_000)
    }
}

impl TruncationPolicy {
    pub const fn byte_budget(self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Tokens(tokens) => approx_bytes_for_tokens(tokens),
        }
    }

    pub const fn token_budget(self) -> usize {
        match self {
            Self::Bytes(bytes) => {
                bytes.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
            }
            Self::Tokens(tokens) => tokens,
        }
    }
}

/// Replaces one UTF-8-aligned range with a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTruncation {
    pub removed: Range<usize>,
    pub marker: String,
}

impl TextTruncation {
    pub fn apply(&self, original: &str) -> String {
        assemble_truncated_output(
            &original[..self.removed.start],
            &original[self.removed.end..],
            &self.marker,
        )
    }
}

pub fn approx_token_count(text: &str) -> usize {
    let len = text.len();
    len.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
}

pub const fn approx_bytes_for_tokens(tokens: usize) -> usize {
    tokens.saturating_mul(APPROX_BYTES_PER_TOKEN)
}

pub fn approx_tokens_from_byte_count(bytes: usize) -> u64 {
    let bytes_u64 = bytes as u64;
    bytes_u64.saturating_add((APPROX_BYTES_PER_TOKEN as u64) - 1) / (APPROX_BYTES_PER_TOKEN as u64)
}

pub fn take_bytes_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let prefix_end = s.floor_char_boundary(max_bytes);
    &s[..prefix_end]
}

pub fn plan_token_truncation(s: &str, max_tokens: usize) -> Option<TextTruncation> {
    let max_bytes = approx_bytes_for_tokens(max_tokens);
    if s.len() <= max_bytes {
        return None;
    }
    let (left_budget, right_budget) = split_budget(max_bytes);
    let removed_start = s.floor_char_boundary(left_budget);
    let removed_end = s.ceil_char_boundary(s.len().saturating_sub(right_budget));
    let removed_end = removed_end.max(removed_start);
    let removed_tokens = approx_tokens_from_byte_count(s.len() - max_bytes);
    Some(TextTruncation {
        removed: removed_start..removed_end,
        marker: format!("…{removed_tokens} tokens truncated…"),
    })
}

pub fn truncate_middle_chars(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let (left_budget, right_budget) = split_budget(max_bytes);
    let (removed_chars, left, right) = split_string(s, left_budget, right_budget);
    assemble_truncated_output(left, right, &format!("…{removed_chars} chars truncated…"))
}

pub fn truncate_text(content: &str, policy: TruncationPolicy) -> String {
    match policy {
        TruncationPolicy::Bytes(bytes) => truncate_middle_chars(content, bytes),
        TruncationPolicy::Tokens(tokens) => match plan_token_truncation(content, tokens) {
            Some(edit) => edit.apply(content),
            None => content.to_owned(),
        },
    }
}

pub fn formatted_truncate_text(content: &str, policy: TruncationPolicy) -> String {
    if content.len() <= policy.byte_budget() {
        return content.to_string();
    }

    let original_token_count = approx_token_count(content);
    let total_lines = content.lines().count();
    let header = format!(
        "Warning: truncated output (original token count: {original_token_count})\nTotal output lines: {total_lines}\n\n"
    );
    let snippet = truncate_text(content, policy);
    header + &snippet
}

fn split_string(s: &str, beginning_bytes: usize, end_bytes: usize) -> (usize, &str, &str) {
    if s.is_empty() {
        return (0, "", "");
    }

    let len = s.len();
    let tail_start_target = len.saturating_sub(end_bytes);
    let mut prefix_end = 0usize;
    let mut suffix_start = len;
    let mut removed_chars = 0usize;
    let mut suffix_started = false;

    for (idx, ch) in s.char_indices() {
        let char_end = idx + ch.len_utf8();
        if char_end <= beginning_bytes {
            prefix_end = char_end;
            continue;
        }

        if idx >= tail_start_target {
            if !suffix_started {
                suffix_start = idx;
                suffix_started = true;
            }
            continue;
        }

        removed_chars = removed_chars.saturating_add(1);
    }

    if suffix_start < prefix_end {
        suffix_start = prefix_end;
    }

    (removed_chars, &s[..prefix_end], &s[suffix_start..])
}

fn split_budget(budget: usize) -> (usize, usize) {
    let left = budget / 2;
    (left, budget - left)
}

fn assemble_truncated_output(prefix: &str, suffix: &str, marker: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + marker.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(marker);
    out.push_str(suffix);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_bytes_preserves_utf8_cjk_boundaries() {
        let text = "中文测试前缀-中间需要被截断的内容非常长-中文测试后缀";
        let truncated = truncate_middle_chars(text, 24);
        assert!(truncated.contains("chars truncated…"));
        assert!(truncated.starts_with("中文"));
        assert!(truncated.ends_with("后缀"));
    }

    #[test]
    fn formatted_truncation_tokens_includes_warning_header() {
        let text = (0..100)
            .map(|i| format!("line-{i:03}: hello world"))
            .collect::<Vec<_>>()
            .join("\n");
        let truncated = formatted_truncate_text(&text, TruncationPolicy::Tokens(20));
        assert!(truncated.starts_with("Warning: truncated output (original token count:"));
        assert!(truncated.contains("Total output lines: 100"));
        assert!(truncated.contains("tokens truncated…"));
        assert!(truncated.contains("line-000"));
        assert!(truncated.contains("line-099"));
    }

    #[test]
    fn small_text_is_not_truncated() {
        let text = "short output";
        assert_eq!(
            formatted_truncate_text(text, TruncationPolicy::Tokens(10)),
            text
        );
        assert_eq!(
            formatted_truncate_text(text, TruncationPolicy::Bytes(64)),
            text
        );
    }
}
