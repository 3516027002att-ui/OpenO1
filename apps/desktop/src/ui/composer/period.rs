//! Context-aware period normalization for prose chat inputs (Chat and Work steering).
//!
//! Never mutates text on send (WYSIWYG). Runs only on single-character committed typing
//! via `TextEdit::amend_text`, so undo history, IME composition, marks, and multi-caret
//! offsets stay intact.

use rune::{KeyEvent, TextEdit};

const CN_PERIOD: &str = "。";
const CN_PERIOD_LEN: usize = CN_PERIOD.len(); // 3 UTF-8 bytes
const MAX_SENTENCE_LOOKBACK: usize = 512;
const MAX_FENCE_LOOKBACK: usize = 16 * 1024;

#[derive(Default)]
pub(in crate::ui) struct Guard {
    last_len: usize,
    ignore_next: bool,
    last_converted_at: Option<usize>,
    suppressed_at: Option<usize>,
}

impl Guard {
    pub(in crate::ui) fn note_paste(&mut self) {
        self.ignore_next = true;
    }

    pub(in crate::ui) fn note_key(&mut self, event: &KeyEvent) {
        if event.is_command('z') || event.is_command('y') {
            self.ignore_next = true;
            if event.is_command('z') && self.last_converted_at.is_some() {
                self.suppressed_at = self.last_converted_at;
            }
        }
    }
}

pub(in crate::ui) fn apply(edit: &mut TextEdit, guard: &mut Guard, enabled: bool) {
    let cur_len = edit.text.len();
    let prev_len = guard.last_len;
    let skip = std::mem::take(&mut guard.ignore_next);
    guard.last_len = cur_len;

    if edit.is_composing() {
        return;
    }
    if cur_len == 0 {
        guard.last_converted_at = None;
        guard.suppressed_at = None;
        return;
    }
    if !enabled || skip || edit.anchor != edit.focus || !edit.text.is_char_boundary(edit.focus) {
        return;
    }
    if let Some(pos) = guard.suppressed_at
        && (edit.focus < pos || edit.focus > pos.saturating_add(8))
    {
        guard.suppressed_at = None;
    }

    let delta = cur_len as isize - prev_len as isize;
    let Some(dot_pos) = detect_period_to_replace(&edit.text, edit.focus, delta) else {
        return;
    };
    if guard.suppressed_at == Some(dot_pos) {
        return;
    }

    let before = &edit.text[..dot_pos];
    if in_code_context(before) {
        return;
    }

    let mut next = String::with_capacity(cur_len - (CN_PERIOD_LEN - 1));
    next.push_str(before);
    next.push('.');
    next.push_str(&edit.text[dot_pos + CN_PERIOD_LEN..]);
    edit.amend_text(next);
    guard.last_len = edit.text.len();
    guard.last_converted_at = Some(dot_pos);
}

fn detect_period_to_replace(text: &str, focus: usize, delta: isize) -> Option<usize> {
    let before = &text[..focus];
    match delta {
        1 => {
            let last = before.bytes().last()?;
            if last.is_ascii_alphanumeric() {
                // Rule A: `[a-zA-Z0-9]。[a-zA-Z0-9]` -> replace `。` with `.`
                let head = before.get(..focus - 1)?;
                let dot_pos = head.len().checked_sub(CN_PERIOD_LEN)?;
                if head.get(dot_pos..)? != CN_PERIOD {
                    return None;
                }
                let prev = head[..dot_pos].bytes().last()?;
                prev.is_ascii_alphanumeric().then_some(dot_pos)
            } else if last == b' ' {
                // Rule C: line-start ordered list `^[ \t]*\d+。 ` -> replace `。` with `.`
                let head = before.get(..focus - 1)?;
                let dot_pos = head.len().checked_sub(CN_PERIOD_LEN)?;
                if head.get(dot_pos..)? != CN_PERIOD {
                    return None;
                }
                let line_start = head[..dot_pos].rfind('\n').map_or(0, |i| i + 1);
                let digits = head[line_start..dot_pos].trim_start_matches([' ', '\t']);
                (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                    .then_some(dot_pos)
            } else {
                None
            }
        }
        3 => {
            // Rule B: pure-ASCII English sentence with >= 2 alphabetic words ending in `。`
            let dot_pos = focus.checked_sub(CN_PERIOD_LEN)?;
            if before.get(dot_pos..)? != CN_PERIOD {
                return None;
            }
            is_english_sentence_before(&before[..dot_pos]).then_some(dot_pos)
        }
        _ => None,
    }
}

/// Checks the bounded clause immediately before a newly typed `。`.
/// Matches only when every character is ASCII (no CJK or fullwidth punctuation)
/// and at least 2 whitespace-separated tokens contain an ASCII letter.
fn is_english_sentence_before(prefix: &str) -> bool {
    let floor = prefix.floor_char_boundary(prefix.len().saturating_sub(MAX_SENTENCE_LOOKBACK));
    let tail = &prefix[floor..];
    let bytes = tail.as_bytes();
    let mut start = 0usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        let b = bytes[i];
        if b == b'\n' || b == b'!' || b == b'?' {
            start = i + 1;
            break;
        }
        if b == b'.' && bytes.get(i + 1).is_some_and(|next| next.is_ascii_whitespace()) {
            start = i + 1;
            break;
        }
        // Stop right after a CJK sentence delimiter (UTF-8 3-byte punctuation).
        if b >= 0x80 && tail.is_char_boundary(i) {
            let ch = tail[i..].chars().next();
            if matches!(ch, Some('。' | '！' | '？' | '；')) {
                start = i + ch.map_or(0, char::len_utf8);
                break;
            }
        }
    }
    let clause = tail[start..].trim();
    if clause.is_empty() || !clause.is_ascii() {
        return false;
    }
    let mut alpha_words = 0usize;
    for token in clause.split_whitespace() {
        if token.bytes().any(|b| b.is_ascii_alphabetic()) {
            alpha_words += 1;
            if alpha_words >= 2 {
                return true;
            }
        }
    }
    false
}

/// Returns true if `before` ends inside an unclosed fenced code block (```` ``` ```` / `~~~`)
/// or an unclosed inline backtick span on the current line.
fn in_code_context(before: &str) -> bool {
    let floor = before.floor_char_boundary(before.len().saturating_sub(MAX_FENCE_LOOKBACK));
    let scan = &before[floor..];
    let mut fence: Option<(u8, usize)> = None;
    for line in scan.split('\n') {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() <= 3 {
            let b = trimmed.as_bytes();
            if let Some(&marker) = b.first().filter(|&&c| c == b'`' || c == b'~') {
                let run = b.iter().take_while(|&&c| c == marker).count();
                if run >= 3 {
                    match fence {
                        None => fence = Some((marker, run)),
                        Some((open_m, open_run)) if open_m == marker && run >= open_run => {
                            fence = None;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if fence.is_some() {
        return true;
    }
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let current_line = &before[line_start..];
    let mut backticks = 0usize;
    for b in current_line.bytes() {
        if b == b'`' {
            backticks += 1;
        }
    }
    backticks % 2 == 1
}
