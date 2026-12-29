//! Protocol marker stripping and prose/OpenUI Lang splitting.
//!
//! Used across Dream, FTS5, title generation, message previews, and LLM replay
//! paths to guarantee zero `]]>openui:*` trailers or raw OpenUI DSL fences ever
//! leak into human prose or model conversation history.

use std::borrow::Cow;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenUiSplit {
    /// Human-readable prose with OpenUI fences & cloud markers stripped.
    pub prose: String,
    /// Extracted OpenUI Lang DSL bodies (without surrounding ```openui fences).
    pub blocks: Vec<String>,
    /// True if the input ended inside an unclosed `openui` / `openui-lang` fence.
    pub has_unclosed_block: bool,
}

/// Fast-path stripper returning `Cow::Borrowed` when no OpenUI markers or fences exist.
pub fn strip_protocol_markers(input: &str) -> Cow<'_, str> {
    if !input.contains("```") && !input.contains("]]>openui:") {
        return Cow::Borrowed(input);
    }
    let split = extract_readable_text(input);
    Cow::Owned(split.prose)
}

/// Splits an assistant response into human-readable prose and extracted OpenUI Lang blocks.
///
/// - ```` ```openui ```` and ```` ```openui-lang ```` blocks are extracted into `blocks`.
/// - ```` ```openui-js ```` blocks are **dropped** (zero JS execution).
/// - `]]>openui:scripts` (and any other `]]>openui:*` trailer) is truncated immediately.
/// - All other fenced code blocks (e.g., ```` ```rust ````) are preserved verbatim in `prose`.
pub fn extract_readable_text(input: &str) -> OpenUiSplit {
    let mut prose = String::with_capacity(input.len());
    let mut blocks: Vec<String> = Vec::new();
    let mut current_block = String::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Prose,
        OtherFence(usize),
        OpenUiFence(usize),
        DroppedJsFence(usize),
    }

    let mut state = State::Prose;
    let mut pos = 0usize;

    while pos < input.len() {
        let line_end = input[pos..].find('\n').map(|i| pos + i);
        let (line, has_nl, next_pos) = match line_end {
            Some(end) => (&input[pos..end], true, end + 1),
            None => (&input[pos..], false, input.len()),
        };

        // Cut any Cloud Bundle trailer immediately.
        let line = if let Some(marker) = line.find("]]>openui:") {
            let before = &line[..marker];
            if state == State::Prose {
                prose.push_str(before);
            } else if matches!(state, State::OpenUiFence(_)) && !before.trim().is_empty() {
                current_block.push_str(before);
                blocks.push(std::mem::take(&mut current_block));
                state = State::Prose;
            }
            break;
        } else {
            line
        };

        let trimmed_start = line.trim_start();
        let ticks = trimmed_start.bytes().take_while(|&b| b == b'`').count();

        match state {
            State::Prose => {
                if ticks >= 3 {
                    let after = trimmed_start[ticks..].trim_start();
                    let lang_end = after.find(|c: char| c.is_whitespace()).unwrap_or(after.len());
                    let lang = after[..lang_end].to_ascii_lowercase();
                    let rest = after[lang_end..].trim_start();
                    if matches!(lang.as_str(), "openui" | "openui-lang") {
                        state = State::OpenUiFence(ticks);
                        if !rest.is_empty() {
                            current_block.push_str(rest);
                            if has_nl {
                                current_block.push('\n');
                            }
                        }
                    } else if lang == "openui-js" {
                        state = State::DroppedJsFence(ticks);
                    } else {
                        state = State::OtherFence(ticks);
                        prose.push_str(line);
                        if has_nl {
                            prose.push('\n');
                        }
                    }
                } else {
                    prose.push_str(line);
                    if has_nl {
                        prose.push('\n');
                    }
                }
            }
            State::OtherFence(open_ticks) => {
                prose.push_str(line);
                if has_nl {
                    prose.push('\n');
                }
                if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                    state = State::Prose;
                }
            }
            State::DroppedJsFence(open_ticks) => {
                if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                    state = State::Prose;
                }
            }
            State::OpenUiFence(open_ticks) => {
                if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                    let trimmed = current_block.trim();
                    if !trimmed.is_empty() {
                        blocks.push(trimmed.to_owned());
                    }
                    current_block.clear();
                    state = State::Prose;
                } else {
                    current_block.push_str(line);
                    if has_nl {
                        current_block.push('\n');
                    }
                }
            }
        }

        pos = next_pos;
    }

    let has_unclosed_block = matches!(state, State::OpenUiFence(_));
    if has_unclosed_block {
        let trimmed = current_block.trim();
        if !trimmed.is_empty() {
            blocks.push(trimmed.to_owned());
        }
    }

    let cleaned_prose = prose.trim().to_owned();
    OpenUiSplit {
        prose: cleaned_prose,
        blocks,
        has_unclosed_block,
    }
}
