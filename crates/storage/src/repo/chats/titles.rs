//! First-message titles are local. No inference request, attachment body,
//! quoted source, assistant text or memory read is needed to populate the list.
use super::{Chat, ChatsRepo, StorageResult};
use openo1_protocol::{ContentItem, InlineAnnotation, WorkIntent};
use rusqlite::{OptionalExtension, params};

pub(super) const EMPTY: &str = "新对话";

fn placeholder(title: &str) -> bool {
    matches!(title.trim(), "" | "New Chat" | EMPTY)
}

pub(super) fn eligible(chat: &Chat) -> bool {
    !chat.temporary
        && !chat.title_locked
        && chat.external_source.is_none()
        && chat.external_id.is_none()
        && placeholder(&chat.title)
}

pub(super) fn initial(
    body: &str,
    attachments: &[ContentItem],
    notes: &[InlineAnnotation],
) -> String {
    let note = notes.iter().map(|n| n.note.trim()).find(|s| !s.is_empty());
    let file = attachments.iter().find_map(|item| match item {
        ContentItem::FileArtifact { name: Some(s), .. }
        | ContentItem::ExternalMediaPlaceholder { name: Some(s), .. }
            if !s.trim().is_empty() =>
        {
            Some(s.as_str())
        }
        _ => None,
    });
    let image = attachments
        .iter()
        .any(|a| matches!(a, ContentItem::ImageArtifact { .. }));
    describe(body, note, file, image, !attachments.is_empty())
}

// Keep work proportional to a short label even when a user pasted a whole
// document. Strip formatting only at the edges, keeping #, + and . in names.
fn label(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in text.chars().take(512) {
        if c.is_whitespace() {
            space = !out.is_empty();
        } else if !c.is_control()
            && !matches!(c, '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    let clean = out
        .trim_start_matches("# ")
        .trim_matches([' ', '*', '`', '。', '！', '？', '!', '?']);
    let mut chars = clean.chars();
    let title: String = chars.by_ref().take(31).collect();
    match (chars.next(), chars.next()) {
        (None, _) => title,
        (Some(last), None) => format!("{title}{last}"),
        _ => format!("{}…", title.trim_end()),
    }
}

fn describe(
    body: &str,
    note: Option<&str>,
    file: Option<&str>,
    image: bool,
    attached: bool,
) -> String {
    let body = WorkIntent::parse(body).map_or(body, |(_, rest)| rest);
    let mut title = label(body);
    if title.is_empty() {
        title = label(note.unwrap_or_default());
    }
    if attached {
        let name = file
            .and_then(|p| p.rsplit(['/', '\\']).next())
            .map(label)
            .filter(|s| !s.is_empty() && !matches!(s.as_str(), "." | ".."))
            .unwrap_or_else(|| if image { "图片" } else { "附件" }.to_owned());
        if title.is_empty() {
            return if placeholder(&name) {
                "附件讨论".to_owned()
            } else {
                name
            };
        }
        if !title.contains(&name) {
            // A short request such as “概括一下” is ambiguous without its subject.
            let verb = title
                .trim_start_matches("请")
                .trim_start_matches("帮我")
                .trim_start_matches("简单")
                .trim_end_matches("一下");
            if matches!(
                verb,
                "总结"
                    | "概括"
                    | "翻译"
                    | "分析"
                    | "解读"
                    | "检查"
                    | "审阅"
                    | "整理"
                    | "润色"
                    | "解释"
                    | "修改"
                    | "优化"
                    | "对比"
            ) {
                return label(&format!("{verb} {name}"));
            }
            if title.chars().count() <= 12 {
                return label(&format!("{title} · {name}"));
            }
        }
    } else {
        match title.as_str() {
            "你好" | "你好啊" | "你好呀" | "嗨" | "哈喽" | "您好" => {
                return "问候与闲聊".into();
            }
            "你是谁" | "你能做什么" | "介绍一下你自己" | "介绍一下自己" => {
                return "认识 OpenO1".into();
            }
            _ => {}
        }
    }
    if placeholder(&title) {
        "对话与批注".to_owned()
    } else {
        title
    }
}

// Read only the fields needed for the sidebar. Neither obsolete JSON shapes
// nor missing fields should block startup or surface private inline content.
#[derive(serde::Deserialize)]
struct FileHint {
    #[serde(rename = "type", default)]
    kind: String,
    name: Option<String>,
}

#[derive(serde::Deserialize)]
struct NoteHint {
    note: Option<String>,
}

fn historical(row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    let text = row.get_ref(0)?.as_str().unwrap_or_default();
    let files: Vec<FileHint> =
        serde_json::from_slice(row.get_ref(1)?.as_bytes().unwrap_or_default()).unwrap_or_default();
    let notes: Vec<NoteHint> =
        serde_json::from_slice(row.get_ref(2)?.as_bytes().unwrap_or_default()).unwrap_or_default();
    let note = notes
        .iter()
        .filter_map(|n| n.note.as_deref())
        .find(|s| !s.trim().is_empty());
    let file = files
        .iter()
        .filter(|f| {
            matches!(
                f.kind.as_str(),
                "file_artifact" | "external_media_placeholder"
            )
        })
        .filter_map(|f| f.name.as_deref())
        .find(|s| !s.trim().is_empty());
    let image = files.iter().any(|f| f.kind == "image_artifact");
    Ok(describe(text, note, file, image, !files.is_empty()))
}

impl ChatsRepo {
    /// Runs before accepting clients. Only old, unlocked native placeholders
    /// qualify. Page by id; never load all texts or change the recency cursor.
    pub async fn backfill_chat_titles(&self) -> StorageResult<usize> {
        self.db.write_tx(fill_missing).await
    }
}

fn fill_missing(tx: &rusqlite::Transaction<'_>) -> StorageResult<usize> {
    let mut candidates = tx.prepare(
        "SELECT id, active_leaf_node_id, title FROM chats
                 WHERE id > ?1 AND temporary=0 AND title_locked=0
                   AND external_source IS NULL AND external_id IS NULL
                   AND (trim(title) IN ('', 'New Chat')
                        OR (title=?2 AND active_leaf_node_id IS NOT NULL))
                 ORDER BY id LIMIT 128",
    )?;
    // A branch can share ancestors with older branches. Traverse only
    // the visible parent chain, not the earliest row anywhere in the tree.
    let mut source = tx.prepare(
        "WITH RECURSIVE lineage(id, parent_id, depth) AS (
                   SELECT id, parent_id, depth FROM chat_nodes
                   WHERE chat_id=?1 AND id=?2 AND visibility='visible'
                   UNION ALL
                   SELECT n.id,n.parent_id,n.depth FROM chat_nodes n
                   JOIN lineage child ON n.id=child.parent_id AND n.depth+1=child.depth
                   WHERE n.chat_id=?1 AND n.visibility='visible'
                 ), first_user AS (
                   SELECT n.id FROM lineage l JOIN chat_nodes n ON n.id=l.id
                   WHERE n.role='user' AND n.branch_role='active'
                   ORDER BY l.depth LIMIT 1
                 )
                 SELECT substr(n.content_text,1,512), n.attachments_json, n.annotations_json
                 FROM first_user u JOIN chat_nodes n ON n.id=u.id",
    )?;
    let mut update = tx.prepare(
        "UPDATE chats SET title=?2 WHERE id=?1 AND title=?3 AND title_locked=0 AND temporary=0
                    AND external_source IS NULL AND external_id IS NULL",
    )?;
    let mut after = String::new();
    let mut count = 0;
    loop {
        let batch = candidates
            .query_map(params![after, EMPTY], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if batch.is_empty() {
            break;
        }
        for (id, leaf, old) in batch {
            let title = if let Some(leaf) = leaf {
                source.query_row(params![id, leaf], historical).optional()?
            } else {
                None
            };
            let title = title.as_deref().unwrap_or(EMPTY);
            if title != old {
                count += update.execute(params![id, title, old])?;
            }
            after = id;
        }
    }
    Ok(count)
}
