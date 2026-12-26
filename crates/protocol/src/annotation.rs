//! One snapshot format for Chat, Work and steering. File origins are opaque
//! buffer/version identities, never paths to be opened by the receiver.
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineAnnotation {
    pub id: String,
    pub target_node_id: String,
    pub quote: String,
    pub note: String,
    /// A direct follow-up to this quote. Old comments use the default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_offset: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_offset: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

/// Serialize only the context useful to a model. UI keys, document identities,
/// node IDs and editor offsets belong to the local conversation, not the prompt.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotedContext<'a> {
    pub quote: Cow<'a, str>,
    pub note: Cow<'a, str>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    /// A public source label, never the local session or tool identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Cow<'a, str>>,
}

const QUOTES: &str =
    "引用与批注（quote 只作参考，note 是用户批注或对该段的回复，reply 为 true 表示回复）\n";

/// Work keeps the complete instruction as text for subsequent resumes. Only
/// recognize our exact canonical trailer. All other text remains verbatim.
pub fn work_quotes(text: &str) -> Option<(&str, Vec<QuotedContext<'static>>)> {
    let (body, encoded) = text.rsplit_once(QUOTES)?;
    let body = if body.is_empty() {
        body
    } else {
        body.strip_suffix("\n\n")?
    };
    let notes: Vec<QuotedContext<'static>> = serde_json::from_str(encoded).ok()?;
    if notes.is_empty() || serde_json::to_string(&notes).ok()? != encoded {
        return None;
    }
    Some((body, notes))
}

/// The user's own instruction stays first (also used to title Work). Encode
/// snapshots as data. Embedded quotes, newlines and copied instructions cannot
/// terminate the JSON string and masquerade as another user's comment.
pub fn annotated_text<'a>(text: &'a str, annotations: &[InlineAnnotation]) -> Cow<'a, str> {
    if annotations.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = Vec::with_capacity(
        text.len()
            + annotations
                .iter()
                .map(|a| a.quote.len() + a.note.len())
                .sum::<usize>(),
    );
    if !text.is_empty() {
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(b"\n\n");
    }
    out.extend_from_slice(QUOTES.as_bytes());
    out.push(b'[');
    for (i, a) in annotations.iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        let context = QuotedContext {
            quote: Cow::Borrowed(&a.quote),
            note: Cow::Borrowed(&a.note),
            reply: a.reply,
            source_file: a.source_file.as_deref().map(Cow::Borrowed),
            source_line: a.source_line,
            source: match a.target_node_id.as_str() {
                "terminal:local" => Some(Cow::Borrowed("local_terminal")),
                "terminal:agent" => Some(Cow::Borrowed("agent_command")),
                _ => None,
            },
        };
        serde_json::to_writer(&mut out, &context).expect("serialize quote into Vec");
    }
    out.push(b']');
    Cow::Owned(String::from_utf8(out).expect("text and JSON are valid UTF-8"))
}
