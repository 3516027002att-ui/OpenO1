//! Preserve the language of a selected code block without passing a model's
//! suggested file name, path or command through to the host.
use crate::api::dto::InlineAnnotation;
use crate::ui::Root;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};

pub(super) fn source<'a>(root: &'a Root, id: &str, work: Option<&str>) -> Option<&'a str> {
    let app = &root.app;
    if let Some(work_id) = work {
        let current = app.selected_work().filter(|w| w.id == work_id)?;
        let suffix = id.strip_prefix("work:")?.strip_prefix(work_id)?;
        return if suffix.is_empty() {
            current.summary.as_deref()
        } else if suffix.starts_with("/message/") || suffix == "/stream" {
            crate::ui::workdesk::conversation::source(root, current, suffix)
        } else {
            app.works
                .workers
                .get(suffix.strip_prefix('/')?)?
                .summary
                .as_deref()
        };
    }
    if id.starts_with("terminal:") {
        return None;
    }
    if let Some(turn) = id.strip_prefix("turn:") {
        if let Some(reply) = app.chat.stopped.as_ref().filter(|s| s.turn_id == turn) {
            return Some(&reply.message);
        }
        let live = app.visible_live()?;
        return (live.turn_id.as_deref().unwrap_or("live") == turn).then_some(&live.message);
    }
    Some(&app.chat.node(id)?.content_text)
}

// Only parse on Open, never per frame, per token, or per selection change.
// The selected text must still match the original UTF-8 interval inside
// exactly one code block. Ambiguous or mixed selections remain plain notes.
fn fenced_name(root: &Root, a: &InlineAnnotation) -> Option<&'static str> {
    let q = root.ui.pending_quote.as_ref()?;
    let src = source(root, &a.target_node_id, q.work.as_deref())?;
    let selected = a.start_offset? as usize..a.end_offset? as usize;
    if src.get(selected.clone())? != a.quote {
        return None;
    }
    for (event, span) in Parser::new(src).into_offset_iter() {
        if span.start > selected.start {
            break;
        }
        if span.end < selected.end {
            continue;
        }
        let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = event else {
            continue;
        };
        let language = info.split_ascii_whitespace().next()?;
        if language.len() > 24 {
            return None;
        }
        return match language.to_ascii_lowercase().as_str() {
            "html" | "htm" => Some("回复.html"),
            "js" | "javascript" => Some("回复.js"),
            "mjs" | "module" => Some("回复.mjs"),
            "cjs" => Some("回复.cjs"),
            "css" => Some("回复.css"),
            "ts" | "typescript" => Some("回复.ts"),
            "tsx" => Some("回复.tsx"),
            "jsx" => Some("回复.jsx"),
            "json" => Some("回复.json"),
            "rs" | "rust" => Some("回复.rs"),
            "py" | "python" | "python3" => Some("回复.py"),
            "rb" | "ruby" => Some("回复.rb"),
            "php" => Some("回复.php"),
            "powershell" | "pwsh" | "ps1" => Some("回复.ps1"),
            "bash" | "sh" | "shell" => Some("回复.sh"),
            "sql" => Some("回复.sql"),
            "toml" => Some("回复.toml"),
            "yml" | "yaml" => Some("回复.yaml"),
            "xml" => Some("回复.xml"),
            "cpp" | "c++" => Some("回复.cpp"),
            "c" => Some("回复.c"),
            "java" => Some("回复.java"),
            "go" => Some("回复.go"),
            _ => None,
        };
    }
    None
}

pub(super) fn name(root: &Root, a: &InlineAnnotation) -> &'static str {
    if let Some(name) = fenced_name(root, a) {
        return name;
    }
    let start = a.quote.trim_start();
    if ["<!doctype html", "<html"].iter().any(|tag| {
        start
            .get(..tag.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(tag))
    }) {
        "回复.html"
    } else {
        "回复.md"
    }
}
