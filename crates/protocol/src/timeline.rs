use std::borrow::Cow;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// Maximum Unicode scalar characters for short unconfirmed/interim narration.
pub const MAX_INTERIM_NOTE_CHARS: usize = 280;

/// Role tag stored optionally under `"r"` on `"k": "text"` entries in `metadata.timeline`.
/// Unknown `"r"` values degrade gracefully to `Body`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineTextRole {
    #[default]
    Body,
    Note,
    Milestone,
    Answer,
}

impl TimelineTextRole {
    pub fn parse_opt(raw: Option<&str>) -> Self {
        match raw {
            Some("note") => Self::Note,
            Some("milestone") => Self::Milestone,
            Some("answer") => Self::Answer,
            _ => Self::Body,
        }
    }

    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Body => None,
            Self::Note => Some("note"),
            Self::Milestone => Some("milestone"),
            Self::Answer => Some("answer"),
        }
    }
}

/// Fast single-pass, zero-allocation classifier for short unstructured narration
/// (e.g. "我先查一下…" / "没查到我再核对…"). Returns `false` for empty text,
/// multi-paragraph content, Markdown headings/lists/tables/quotes, code fences,
/// OpenUI markers, or text exceeding `MAX_INTERIM_NOTE_CHARS`.
pub fn is_interim_note_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("```") || trimmed.contains("]]>openui:") {
        return false;
    }
    let mut non_empty_lines = 0usize;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        if non_empty_lines > 2 {
            return false;
        }
        if l.starts_with('#')
            || l.starts_with('>')
            || l.starts_with('|')
            || l.starts_with("- ")
            || l.starts_with("* ")
            || l.starts_with("+ ")
        {
            return false;
        }
        let bytes = l.as_bytes();
        let mut digits = 0usize;
        while digits < bytes.len() && bytes[digits].is_ascii_digit() {
            digits += 1;
        }
        if digits > 0
            && digits + 1 < bytes.len()
            && matches!(bytes[digits], b'.' | b')')
            && bytes[digits + 1] == b' '
        {
            return false;
        }
    }
    if non_empty_lines == 0 {
        return false;
    }
    let mut chars = 0usize;
    for _ in trimmed.chars() {
        chars += 1;
        if chars > MAX_INTERIM_NOTE_CHARS {
            return false;
        }
    }
    true
}

/// Validates `metadata.timeline` and extracts sorted, non-overlapping UTF-8 byte ranges
/// for `"k": "text"` entries explicitly tagged `"r": "note"`.
/// Returns `None` if `metadata.timeline` is absent, empty, or structurally invalid.
pub fn timeline_note_ranges(content_text: &str, metadata: &Value) -> Option<Vec<(usize, usize)>> {
    let raw = metadata.get("timeline")?.as_array()?;
    if raw.is_empty() {
        return None;
    }
    let text_len = content_text.len();
    let mut prev_text_end = 0usize;
    let mut notes = Vec::new();
    for item in raw {
        let kind = item.get("k").and_then(Value::as_str)?;
        match kind {
            "text" => {
                let start = usize::try_from(item.get("s").and_then(Value::as_u64)?).ok()?;
                let end = usize::try_from(item.get("e").and_then(Value::as_u64)?).ok()?;
                if start >= end
                    || end > text_len
                    || start < prev_text_end
                    || !content_text.is_char_boundary(start)
                    || !content_text.is_char_boundary(end)
                {
                    return None;
                }
                prev_text_end = end;
                if item.get("r").and_then(Value::as_str) == Some("note") {
                    notes.push((start, end));
                }
            }
            "tools" => {
                let start = usize::try_from(item.get("s").and_then(Value::as_u64)?).ok()?;
                let end = usize::try_from(item.get("e").and_then(Value::as_u64)?).ok()?;
                if start >= end {
                    return None;
                }
            }
            "openui" => {
                let _ = usize::try_from(item.get("i").and_then(Value::as_u64)?).ok()?;
            }
            _ => return None,
        }
    }
    Some(notes)
}

/// Zero-copy fast-path helper for SQLite rows carrying raw `metadata_json`.
pub fn timeline_note_ranges_from_json(content_text: &str, metadata_json: &str) -> Vec<(usize, usize)> {
    if !metadata_json.contains("\"timeline\"") || !metadata_json.contains("\"note\"") {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(metadata_json) else {
        return Vec::new();
    };
    timeline_note_ranges(content_text, &val).unwrap_or_default()
}

/// Strips `"r": "note"` spans from `content_text` using validated `metadata.timeline` ranges.
/// Borrows `content_text` with zero allocations when no note spans exist or timeline is absent/invalid.
pub fn strip_timeline_notes<'a>(content_text: &'a str, metadata: &Value) -> Cow<'a, str> {
    let Some(notes) = timeline_note_ranges(content_text, metadata) else {
        return Cow::Borrowed(content_text);
    };
    strip_byte_ranges(content_text, &notes)
}

/// Zero-parse fast-path variant of [`strip_timeline_notes`] for raw `metadata_json` strings.
pub fn strip_timeline_notes_json<'a>(content_text: &'a str, metadata_json: &str) -> Cow<'a, str> {
    if !metadata_json.contains("\"timeline\"") || !metadata_json.contains("\"note\"") {
        return Cow::Borrowed(content_text);
    }
    let Ok(val) = serde_json::from_str::<Value>(metadata_json) else {
        return Cow::Borrowed(content_text);
    };
    strip_timeline_notes(content_text, &val)
}

/// Returns `true` if `content_text` retains any non-whitespace content after excluding
/// `"r": "note"` timeline spans.
pub fn has_non_note_content(content_text: &str, metadata: &Value) -> bool {
    !strip_timeline_notes(content_text, metadata).trim().is_empty()
}

/// Strips sorted, non-overlapping UTF-8 byte ranges from `text`, collapsing blank separators
/// left behind at removed span boundaries.
pub fn strip_byte_ranges<'a>(text: &'a str, ranges: &[(usize, usize)]) -> Cow<'a, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for &(start, end) in ranges {
        if start > cursor && end <= text.len() {
            append_gap_segment(&mut out, &text[cursor..start]);
        }
        cursor = end.min(text.len());
    }
    if cursor < text.len() {
        append_gap_segment(&mut out, &text[cursor..]);
    }
    Cow::Owned(out)
}

fn append_gap_segment(out: &mut String, seg: &str) {
    let trimmed = seg.trim_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(trimmed);
}
