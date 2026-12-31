//! A turn episode merges contiguous activity receipts and folded interim notes.
//! Keep the collapsed path allocation-light per call: only materialize the
//! evidence cards or one raw detail page when expanded.
use super::{Root, ToolCallView, json_preview};
use crate::app::{RightTab, work::is_shell};
use crate::ui::{icons, motion, shell, tokens, widgets};
use rune::{El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;

const PAGE: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn attachment_summary_separates_pages_objects_and_failures() {
        let root = Root::new();
        let read = |id, offset, success| json!({
            "tool_name": "read_attachment", "success": success,
            "display_meta": {"ref_id": id, "name": "同名.txt", "byte_offset": offset,
                             "next_byte_offset": offset + 16, "byte_len": 32}
        });
        let a = read("xref_a", 0, true);
        let b = read("xref_a", 16, true);
        let c = read("xref_b", 0, true);
        let failed = read("xref_c", 0, false);
        let legacy = json!({"tool_name":"read_attachment", "success":true});
        let calls = [&a, &b, &failed, &c, &legacy].map(Receipt::Saved);
        let two_pages = Summary::read(&root, &calls[..3]);
        assert_eq!(two_pages.failures, 1);
        assert_eq!(two_pages.label(Kind::ReadAttachment), "读取 1 个附件 · 2 次");
        assert_eq!(Summary::read(&root, &calls[..4]).label(Kind::ReadAttachment), "读取 2 个附件 · 3 次");
        assert_eq!(Summary::read(&root, &calls).label(Kind::ReadAttachment), "读取附件 4 次");
        assert_eq!(attachment_detail(calls[0], Kind::ReadAttachment).as_deref(), Some("同名.txt  0–15 B"));
        assert_eq!(attachment_detail(calls[1], Kind::ReadAttachment).as_deref(), Some("同名.txt  16–31 B"));
        assert_eq!(attachment_detail(calls[2], Kind::ReadAttachment).as_deref(), Some("同名.txt"));
        assert!(attachment_detail(calls[4], Kind::ReadAttachment).is_none());
        let streamed = ToolCallView {
            tool_name: "read_attachment".into(), success: Some(true),
            display_meta: Some(Box::new(b["display_meta"].clone())),
            ..Default::default()
        };
        let mixed = [calls[0], Receipt::Stream(&streamed, true)];
        assert_eq!(Summary::read(&root, &mixed).label(Kind::ReadAttachment), "读取 1 个附件 · 2 次");
        assert_eq!(attachment_detail(mixed[1], Kind::ReadAttachment).as_deref(), Some("同名.txt  16–31 B"));
    }

    #[test]
    fn successful_noop_is_not_reported_as_a_write() {
        let root = Root::new();
        let noop = json!({"tool_name":"write_attachment","success":true,
                          "display_meta":{"ref_id":"xref_a","changed":false}});
        let summary = Summary::read(&root, &[Receipt::Saved(&noop)]);
        assert!(summary.label(Kind::WriteAttachment).contains("无变化"));
        let write = json!({"tool_name":"write_attachment", "success":true,
                           "display_meta":{"ref_id":"xref_b","name":"计划.txt","changed":true,"byte_len":20}});
        let calls = [&write, &noop, &write].map(Receipt::Saved);
        let summary = Summary::read(&root, &calls);
        assert_eq!(summary.label(Kind::WriteAttachment), "写入 1 个附件 · 2 次 · 无变化 1 次");
        assert_eq!(attachment_detail(calls[0], Kind::WriteAttachment).as_deref(), Some("计划.txt  20 B"));
    }
}

#[derive(Clone, Copy)]
pub(super) enum Calls<'a> {
    Saved(&'a [Value]),
    Stream(&'a [ToolCallView], bool),
}

#[derive(Clone, Copy)]
pub(super) enum Receipt<'a> {
    Saved(&'a Value),
    Stream(&'a ToolCallView, bool),
}

impl<'a> Calls<'a> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Saved(rows) => rows.len(),
            Self::Stream(rows, _) => rows.len(),
        }
    }

    pub(super) fn at(self, index: usize) -> Receipt<'a> {
        match self {
            Self::Saved(rows) => Receipt::Saved(&rows[index]),
            Self::Stream(rows, active) => Receipt::Stream(&rows[index], active),
        }
    }
}

impl<'a> Receipt<'a> {
    fn name(self) -> &'a str {
        match self {
            Self::Saved(v) => v
                .get("tool_name")
                .or_else(|| v.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool"),
            Self::Stream(v, _) => &v.tool_name,
        }
    }

    fn id(self) -> Option<&'a str> {
        match self {
            Self::Saved(v) => v
                .get("call_id")
                .or_else(|| v.get("id"))
                .and_then(Value::as_str),
            Self::Stream(v, _) => Some(v.call_id.as_str()),
        }
        .filter(|id| !id.is_empty())
    }

    fn success(self) -> Option<bool> {
        match self {
            Self::Saved(v) => v.get("success").and_then(Value::as_bool),
            Self::Stream(v, _) => v.success,
        }
    }

    fn duration(self) -> Option<u64> {
        match self {
            Self::Saved(v) => v.get("duration_ms").and_then(Value::as_u64),
            Self::Stream(v, _) => v.duration_ms,
        }
    }

    fn display_meta(self) -> Option<&'a Value> {
        match self {
            Self::Saved(v) => v.get("display_meta").filter(|m| m.is_object()),
            Self::Stream(v, _) => v.display_meta.as_deref().filter(|m| m.is_object()),
        }
    }

    fn preview(self, output: bool) -> Option<Cow<'a, str>> {
        match self {
            Self::Saved(v) => {
                let (key, legacy) = if output {
                    ("output_preview", "output")
                } else {
                    ("arguments_preview", "arguments")
                };
                v.get(key)
                    .or_else(|| v.get(legacy))
                    .filter(|v| !v.is_null())
                    .map(json_preview)
            }
            Self::Stream(v, _) if output => v.output_preview.as_deref().map(Cow::Borrowed),
            Self::Stream(v, _) => Some(Cow::Borrowed(v.arguments_preview.as_str())),
        }
        .filter(|s| !s.trim().is_empty())
    }

    fn approval(self, root: &Root) -> Option<&str> {
        let Self::Stream(v, true) = self else {
            return None;
        };
        if v.success.is_some() {
            return None;
        }
        let chat = root.app.chat.chat_id.as_deref()?;
        root.app
            .visible_approvals()
            .iter()
            .find(|a| {
                a.work_id.is_none()
                    && a.chat_id.as_deref() == Some(chat)
                    && a.call_id == v.call_id
                    && a.tool_name == v.tool_name
            })
            .map(|a| a.approval_id.as_str())
    }

    // Provider text, arguments and report bodies are never navigation targets.
    // For older previews the title can contain arbitrary punctuation. Verify
    // both the exact prefix/title and the generated id against this Chat's list.
    fn work_id(self, root: &Root) -> Option<&'a str> {
        if self.name() != "spawn_work" || self.success() != Some(true) {
            return None;
        }
        if let Self::Saved(v) = self
            && let Some(id) = v.get("work_id").and_then(Value::as_str)
        {
            return valid_work_id(id).then_some(id);
        }
        let chat = root.app.chat.chat_id.as_deref()?;
        let output = match self {
            Self::Saved(v) => v.get("output_preview")?.as_str()?,
            Self::Stream(v, _) => v.output_preview.as_deref()?,
        };
        let (title, tail) = output
            .strip_prefix("Spawned background Work '")?
            .rsplit_once("' (work_id=")?;
        let (id, _) = tail.split_once(", tier=")?;
        (valid_work_id(id)
            && root
                .app
                .visible_works()
                .iter()
                .chain(root.app.works.detail.iter())
                .any(|w| {
                    w.id == id && w.title == title && w.parent_chat_id.as_deref() == Some(chat)
                }))
        .then_some(id)
    }
}

fn valid_work_id(id: &str) -> bool {
    id.strip_prefix("work_")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Spawn,
    Inspect,
    Permission,
    Question,
    Steer,
    Cancel,
    Shell,
    Read,
    ReadAttachment,
    WriteAttachment,
    ReadFull,
    List,
    Grep,
    Edit,
    WebSearch,
    WebFetch,
    Browser,
    Desktop,
    Recall,
    Save,
    Plan,
    Milestone,
    Math,
    React,
    Loop,
    Other,
}

impl Kind {
    fn of(name: &str) -> Self {
        match name {
            "spawn_work" => Self::Spawn,
            "inspect_work" => Self::Inspect,
            "set_work_permission" => Self::Permission,
            "ask_user" => Self::Question,
            "steer_work" => Self::Steer,
            "cancel_work" => Self::Cancel,
            n if is_shell(n) => Self::Shell,
            "read_tool_output" => Self::ReadFull,
            "read_attachment" => Self::ReadAttachment,
            "write_attachment" => Self::WriteAttachment,
            "read_file" => Self::Read,
            "list_dir" => Self::List,
            "grep_files" => Self::Grep,
            "apply_patch" => Self::Edit,
            "web_search" => Self::WebSearch,
            "web_fetch" => Self::WebFetch,
            n if n.starts_with("browser_") => Self::Browser,
            n if n.starts_with("desktop_") => Self::Desktop,
            "memory_recall" => Self::Recall,
            "save_explicit_memory" => Self::Save,
            "update_plan" => Self::Plan,
            "emit_milestone" => Self::Milestone,
            "math_eval" => Self::Math,
            "react_to_message" => Self::React,
            "loop" => Self::Loop,
            _ => Self::Other,
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Spawn | Self::Steer | Self::Cancel => "work",
            Self::Permission | Self::Milestone => "verify",
            Self::Shell => "terminal",
            Self::Inspect | Self::Grep | Self::WebSearch => "search",
            Self::List => "folder",
            Self::WebFetch => "globe",
            Self::Read | Self::ReadAttachment | Self::ReadFull => "file",
            Self::Edit | Self::WriteAttachment => "pencil",
            Self::Recall | Self::Save => "memory",
            Self::React | Self::Question => "chat",
            Self::Browser => "browser",
            Self::Desktop => "capture",
            _ => "layers",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Spawn => "委派任务",
            Self::Inspect => "查询任务",
            Self::Permission => "调整任务权限",
            Self::Question => "询问用户",
            Self::Steer => "补充任务指令",
            Self::Cancel => "取消任务",
            Self::Shell => "执行命令",
            Self::Read => "读取文件",
            Self::ReadAttachment => "读取附件",
            Self::WriteAttachment => "写入附件",
            Self::ReadFull => "续读输出",
            Self::List => "查看目录",
            Self::Grep => "检索内容",
            Self::Edit => "编辑文件",
            Self::WebSearch => "搜索网页",
            Self::WebFetch => "浏览网页",
            Self::Browser => "操作浏览器",
            Self::Desktop => "操作桌面",
            Self::Recall => "查阅记忆",
            Self::Save => "保存记忆",
            Self::Plan => "更新计划",
            Self::Milestone => "记录进展",
            Self::Math => "计算表达式",
            Self::React => "回应消息",
            Self::Loop => "继续推敲",
            Self::Other => "调用工具",
        }
    }

    fn completed(self, n: usize, _follows_spawn: bool, duplicate_queries: usize) -> String {
        match self {
            Self::Spawn => format!("委派了 {n} 个任务"),
            Self::Inspect => format!("查询了 {n} 次任务"),
            Self::Shell => format!("执行了 {n} 条命令"),
            Self::Read | Self::ReadAttachment | Self::WriteAttachment | Self::Edit | Self::List => {
                format!("{} {n} 次", self.action())
            }
            Self::ReadFull if n == 1 => "读取了完整输出".to_owned(),
            Self::ReadFull => format!("续读了 {n} 次输出"),
            Self::Grep => format!("检索了 {n} 次内容"),
            Self::WebSearch if duplicate_queries > 0 && n > 1 => {
                format!("搜索了 {n} 次网页（含 {duplicate_queries} 次重复）")
            }
            Self::WebSearch if duplicate_queries > 0 => {
                format!("搜索了网页（含 {duplicate_queries} 次重复）")
            }
            Self::WebSearch => format!("搜索了 {n} 次网页"),
            Self::WebFetch => format!("浏览网页 {n} 次"),
            Self::Recall => format!("查阅了 {n} 次记忆"),
            Self::Save => format!("保存了 {n} 条记忆"),
            Self::Plan if n == 1 => "更新了计划".to_owned(),
            Self::Plan => format!("更新了 {n} 次计划"),
            Self::Milestone if n == 1 => "记录了进展".to_owned(),
            Self::Milestone => format!("记录了 {n} 条进展"),
            Self::Math => format!("计算了 {n} 次表达式"),
            Self::React if n == 1 => "回应了消息".to_owned(),
            Self::Loop if n == 1 => "继续推敲".to_owned(),
            Self::Other => format!("调用了 {n} 次工具"),
            _ if n == 1 => self.action().to_owned(),
            _ => format!("{} {n} 次", self.action()),
        }
    }
}

struct QueryChip {
    query: String,
    count: Option<u64>,
    domains: Vec<String>,
    duplicate: bool,
    failed: bool,
}

fn normalize_query_key(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for word in q.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn extract_raw_queries(call: Receipt<'_>) -> Vec<(String, Option<u64>, Vec<String>, bool)> {
    let mut out = Vec::new();
    if let Some(meta) = call.display_meta() {
        if let Some(per_query) = meta.get("per_query").and_then(Value::as_array)
            && !per_query.is_empty()
        {
            for entry in per_query.iter().take(8) {
                let Some(q) = entry.get("query").and_then(Value::as_str) else {
                    continue;
                };
                let trimmed = q.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let count = entry.get("count").and_then(Value::as_u64);
                let domains = entry
                    .get("domains")
                    .and_then(Value::as_array)
                    .map(|ds| {
                        ds.iter()
                            .filter_map(Value::as_str)
                            .take(4)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let failed = entry.get("failed").and_then(Value::as_bool) == Some(true);
                out.push((trimmed.to_owned(), count, domains, failed));
            }
            if !out.is_empty() {
                return out;
            }
        }
        if let Some(queries) = meta.get("queries").and_then(Value::as_array) {
            for q in queries.iter().filter_map(Value::as_str).take(8) {
                let trimmed = q.trim();
                if !trimmed.is_empty() {
                    out.push((trimmed.to_owned(), None, Vec::new(), call.success() == Some(false)));
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    if let Some(args) = call.preview(false)
        && let Ok(val) = serde_json::from_str::<Value>(args.as_ref())
    {
        if let Some(q) = val.get("query").and_then(Value::as_str) {
            let trimmed = q.trim();
            if !trimmed.is_empty() {
                out.push((trimmed.to_owned(), None, Vec::new(), call.success() == Some(false)));
            }
        }
        if let Some(arr) = val.get("queries").and_then(Value::as_array) {
            for q in arr.iter().filter_map(Value::as_str).take(8) {
                let trimmed = q.trim();
                if !trimmed.is_empty() {
                    out.push((trimmed.to_owned(), None, Vec::new(), call.success() == Some(false)));
                }
            }
        }
    }
    out
}

fn count_duplicate_queries(calls: &[Receipt<'_>]) -> usize {
    let mut seen = HashSet::new();
    let mut dups = 0usize;
    for &call in calls {
        if Kind::of(call.name()) != Kind::WebSearch {
            continue;
        }
        for (q, _, _, _) in extract_raw_queries(call) {
            let norm = normalize_query_key(&q);
            if !norm.is_empty() && !seen.insert(norm) {
                dups += 1;
            }
        }
    }
    dups
}

fn collect_query_chips(calls: &[Receipt<'_>]) -> Vec<QueryChip> {
    let mut seen = HashSet::new();
    let mut chips = Vec::new();
    for &call in calls {
        if Kind::of(call.name()) != Kind::WebSearch {
            continue;
        }
        for (query, count, domains, failed) in extract_raw_queries(call) {
            let norm = normalize_query_key(&query);
            let duplicate = !norm.is_empty() && !seen.insert(norm);
            chips.push(QueryChip {
                query,
                count,
                domains,
                duplicate,
                failed,
            });
        }
    }
    chips
}

struct PageCard {
    domain: String,
    title: String,
    url: String,
    status_code: Option<u64>,
    raw_bytes: Option<u64>,
    cache_hit: bool,
    fetched: bool,
    failed: bool,
}

fn short_host(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_ascii_lowercase()
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn canonical_card_url_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (scheme, rest) = match without_frag.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => return without_frag.to_ascii_lowercase(),
    };
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let auth_lower = authority.to_ascii_lowercase();
    let host = if scheme == "http" {
        auth_lower.strip_suffix(":80").unwrap_or(&auth_lower)
    } else if scheme == "https" {
        auth_lower.strip_suffix(":443").unwrap_or(&auth_lower)
    } else {
        &auth_lower
    };
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail, None),
    };
    let norm_path = if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    };
    match query {
        Some(q) if !q.is_empty() => format!("{scheme}://{host}{norm_path}?{q}"),
        _ => format!("{scheme}://{host}{norm_path}"),
    }
}

fn collect_page_cards(calls: &[Receipt<'_>]) -> Vec<PageCard> {
    let mut index_by_url: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut cards: Vec<PageCard> = Vec::new();
    for &call in calls {
        match Kind::of(call.name()) {
            Kind::WebFetch => {
                let (url, domain, title, status_code, raw_bytes, cache_hit) =
                    if let Some(meta) = call.display_meta()
                        && let Some(url) = meta.get("url").and_then(Value::as_str)
                        && is_http_url(url)
                    {
                        let domain = meta
                            .get("domain")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| short_host(url));
                        let title = meta
                            .get("title")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned);
                        (
                            url.to_owned(),
                            domain,
                            title,
                            meta.get("status_code").and_then(Value::as_u64),
                            meta.get("raw_body_bytes").and_then(Value::as_u64),
                            meta.get("singleflight_hit").and_then(Value::as_bool) == Some(true),
                        )
                    } else if let Some(args) = call.preview(false)
                        && let Ok(val) = serde_json::from_str::<Value>(args.as_ref())
                        && let Some(url) = val.get("url").and_then(Value::as_str)
                        && is_http_url(url)
                    {
                        (url.to_owned(), short_host(url), None, None, None, false)
                    } else {
                        continue;
                    };
                let failed = call.success() == Some(false);
                let canon = canonical_card_url_key(&url);
                if let Some(&existing_idx) = index_by_url.get(&canon) {
                    let card = &mut cards[existing_idx];
                    card.fetched = true;
                    card.failed = failed;
                    if let Some(t) = title {
                        card.title = t;
                    }
                    if !domain.is_empty() {
                        card.domain = domain;
                    }
                    card.status_code = status_code;
                    card.raw_bytes = raw_bytes;
                    card.cache_hit = cache_hit;
                } else {
                    index_by_url.insert(canon, cards.len());
                    let display_title = title.unwrap_or_else(|| url.clone());
                    cards.push(PageCard {
                        domain,
                        title: display_title,
                        url,
                        status_code,
                        raw_bytes,
                        cache_hit,
                        fetched: true,
                        failed,
                    });
                }
            }
            Kind::WebSearch => {
                if let Some(meta) = call.display_meta()
                    && let Some(items) = meta.get("items").and_then(Value::as_array)
                {
                    for item in items.iter().take(12) {
                        if cards.len() >= 18 {
                            break;
                        }
                        let Some(url) = item.get("url").and_then(Value::as_str) else {
                            continue;
                        };
                        if !is_http_url(url) {
                            continue;
                        }
                        let canon = canonical_card_url_key(url);
                        if index_by_url.contains_key(&canon) {
                            continue;
                        }
                        let domain = item
                            .get("domain")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| short_host(url));
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(url)
                            .to_owned();
                        index_by_url.insert(canon, cards.len());
                        cards.push(PageCard {
                            domain,
                            title,
                            url: url.to_owned(),
                            status_code: None,
                            raw_bytes: None,
                            cache_hit: false,
                            fetched: false,
                            failed: false,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    cards
}

#[derive(Default)]
struct Attachments<'a> {
    refs: HashSet<&'a str>,
    missing_ref: bool,
    unchanged: usize,
}

impl<'a> Attachments<'a> {
    fn record(&mut self, call: Receipt<'a>, kind: Kind) {
        let meta = call.display_meta();
        if kind == Kind::WriteAttachment
            && meta.and_then(|m| m.get("changed")).and_then(Value::as_bool) == Some(false)
        {
            self.unchanged += 1;
            return;
        }
        if let Some(id) = meta.and_then(|m| m.get("ref_id")).and_then(Value::as_str)
            .filter(|id| openo1_protocol::event::is_attachment_ref(id))
        {
            self.refs.insert(id);
        } else {
            self.missing_ref = true;
        }
    }

    fn label(&self, kind: Kind, calls: usize) -> String {
        let count = calls - self.unchanged;
        if count == 0 {
            return format!("附件无变化 {} 次", self.unchanged);
        }
        let verb = if kind == Kind::ReadAttachment { "读取" } else { "写入" };
        let mut result = if self.missing_ref {
            format!("{verb}附件 {count} 次")
        } else {
            format!("{verb} {} 个附件 · {count} 次", self.refs.len())
        };
        if self.unchanged > 0 {
            result.push_str(&format!(" · 无变化 {} 次", self.unchanged));
        }
        result
    }
}

#[derive(Default)]
struct Summary<'a> {
    reads: Attachments<'a>,
    writes: Attachments<'a>,
    counts: [Option<(Kind, usize)>; 2],
    others: usize,
    duplicate_queries: usize,
    running: Option<Kind>,
    unknown: usize,
    failures: usize,
    first_failure: Option<usize>,
    pending: usize,
    first_approval: Option<&'a str>,
    spawned: usize,
    first_spawn: Option<usize>,
}

impl<'a> Summary<'a> {
    fn read(root: &'a Root, calls: &[Receipt<'a>]) -> Self {
        let mut summary = Summary::default();
        for (index, &call) in calls.iter().enumerate() {
            match call.success() {
                Some(true) => {
                    let kind = Kind::of(call.name());
                    if kind == Kind::Spawn {
                        summary.spawned += 1;
                        summary.first_spawn.get_or_insert(index);
                        if !root.app.visible_approvals().is_empty()
                            && let Some(chat) = root.app.chat.chat_id.as_deref()
                            && let Some(work) = call.work_id(root)
                        {
                            for item in root.app.visible_approvals().iter().filter(|a| {
                                a.chat_id.as_deref() == Some(chat)
                                    && a.work_id.as_deref() == Some(work)
                            }) {
                                summary.pending += 1;
                                summary.first_approval.get_or_insert(&item.approval_id);
                            }
                        }
                    }
                    if let Some(slot) = summary
                        .counts
                        .iter_mut()
                        .find(|entry| entry.is_none_or(|(k, _)| k == kind))
                    {
                        slot.get_or_insert((kind, 0)).1 += 1;
                        match kind {
                            Kind::ReadAttachment => summary.reads.record(call, kind),
                            Kind::WriteAttachment => summary.writes.record(call, kind),
                            _ => {}
                        }
                    } else {
                        summary.others += 1;
                    }
                }
                Some(false) => {
                    summary.failures += 1;
                    summary.first_failure.get_or_insert(index);
                }
                None => {
                    if let Some(approval) = call.approval(root) {
                        summary.pending += 1;
                        summary.first_approval.get_or_insert(approval);
                    } else if matches!(call, Receipt::Stream(_, true)) {
                        summary.running = Some(Kind::of(call.name()));
                    } else {
                        summary.unknown += 1;
                    }
                }
            }
        }
        summary.duplicate_queries = count_duplicate_queries(calls);
        summary
    }

    fn label(&self, first: Kind) -> String {
        let mut parts = Vec::with_capacity(4);
        for (kind, n) in self.counts.iter().flatten() {
            parts.push(match kind {
                Kind::ReadAttachment => self.reads.label(*kind, *n),
                Kind::WriteAttachment => self.writes.label(*kind, *n),
                _ => kind.completed(*n, first == Kind::Spawn, self.duplicate_queries),
            });
        }
        if self.others > 0 {
            parts.push(format!("另有 {} 次操作", self.others));
        }
        if let Some(current) = self.running {
            parts.push(format!("正在{}", current.action()));
        }
        if parts.is_empty() {
            first.action().to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

pub(super) fn activity_name(name: &str) -> &'static str {
    match name {
        "swarm_post" => "发送团队消息",
        "swarm_read" => "查看团队消息",
        "swarm_wait" => "等待成员回复",
        "submit_problem_map" => "安排分工",
        "submit_worker_report" => "汇报结果",
        "submit_verification_verdict" => "提交核验结果",
        "report_progress" => "更新进展",
        _ => Kind::of(name).action(),
    }
}

pub(super) fn live_status_capsule(key: String, label: &str) -> El {
    let t = tokens::tokens();
    let single_line = label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    row()
        .key(key)
        .role("status")
        .min_w(0.0)
        .max_w(520.0)
        .h(26.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .radius(tokens::RADIUS_PILL)
        .fill(t.sidebar_bg)
        .child(el().size(5.0, 5.0).radius(3.0).fill(t.text_tertiary))
        .child(motion::status_text(
            text(single_line)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate(),
        ))
}

fn action_capsule(icon: &'static str, label: &str, expanded: bool) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .expanded(expanded)
        .focusable(true)
        .items_center()
        .min_w(0.0)
        .shrink()
        .h(28.0)
        .px(10.0)
        .gap(6.0)
        .radius(tokens::RADIUS_PILL)
        .fill(t.sidebar_bg)
        .border(1.0, t.separator)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(icon, 13.0, t.text_tertiary))
        .child(
            text(label)
                .font(tokens::tabular(TextStyle::new(12.5, 450.0).lh(16.0)))
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(label),
        )
        .child(icons::icon(
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
            12.0,
            t.text_tertiary,
        ))
}

pub(super) fn toggle(icon: &'static str, label: &str, expanded: bool) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .expanded(expanded)
        .focusable(true)
        .items_center()
        .min_w(0.0)
        .shrink()
        .h(26.0)
        .gap(6.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(icon, 14.0, t.text_tertiary))
        .child(
            text(label)
                .font(tokens::tabular(TextStyle::new(13.0, 440.0).lh(18.0)))
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(label),
        )
        .child(icons::icon(
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            t.text_tertiary,
        ))
}

fn control(label: &str, color: rune::Color, action: impl Fn(&mut Root, &mut Tx) + 'static) -> El {
    let t = tokens::tokens();
    row()
        .role("button")
        .label(label)
        .focusable(true)
        .h(26.0)
        .items_center()
        .gap(3.0)
        .px(3.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .child(
            text(label)
                .font(tokens::tabular(tokens::caption()))
                .color(color),
        )
        .on_press(action)
}

fn work_link(root: &Root, id: &str) -> El {
    let t = tokens::tokens();
    let generation = root.app.chat.generation;
    let id = id.to_owned();
    let permission = crate::ui::workdesk::permissions::chat_control(root, &id);
    let link = control("查看任务", t.accent_text, move |root, _tx| {
        if root.app.chat.generation == generation {
            shell::open_work_in_panel(root, &id);
        }
    })
    .child(icons::icon("up-right", 12.0, t.accent_text));
    if let Some(button) = permission {
        row().items_center().gap(2.0).child(link).child(button)
    } else {
        link
    }
}

fn flip(root: &mut Root, generation: u64, key: &str) {
    let chat = &mut root.app.chat;
    if chat.generation == generation && !chat.expanded_tool_calls.remove(key) {
        chat.expanded_tool_calls.insert(key.to_owned());
    }
}

fn disclosure_id(group: &str, call: Receipt<'_>, index: usize) -> String {
    call.id().map_or_else(
        || format!("{group}/index-{index}"),
        |id| format!("{group}/call-{id}"),
    )
}

pub(super) fn group(root: &Root, turn: Option<&str>, calls: Calls<'_>) -> El {
    let items: Vec<Receipt<'_>> = (0..calls.len()).map(|i| calls.at(i)).collect();
    episode(root, turn, 0, items)
}

pub(super) fn episode<'a>(
    root: &Root,
    turn: Option<&str>,
    episode_idx: usize,
    calls: Vec<Receipt<'a>>,
) -> El {
    debug_assert!(!calls.is_empty());
    let t = tokens::tokens();
    let generation = root.app.chat.generation;
    let key = match turn {
        Some(turn) => format!("chat-episode/{turn}/{episode_idx}"),
        None => format!("chat-anonymous/{}/ep-{episode_idx}", root.app.chat.turn_generation),
    };
    let raw_key = format!("{key}/raw");
    let expanded = root.app.chat.expanded_tool_calls.contains(&key);
    let show_raw = root.app.chat.expanded_tool_calls.contains(&raw_key);
    let summary = Summary::read(root, &calls);
    let first = Kind::of(calls[0].name());
    let label = summary.label(first);
    let id = key.clone();
    let mut head = row().w_full().min_w(0.0).gap(6.0).items_center().flex_wrap().child(
        action_capsule(summary.running.unwrap_or(first).icon(), &label, expanded)
            .key(format!("{key}/toggle"))
            .on_press(move |root: &mut Root| flip(root, generation, &id)),
    );
    if let Some(index) = summary.first_failure {
        let id = key.clone();
        let raw_toggle = raw_key.clone();
        let call = disclosure_id(&key, calls[index], index);
        head = head.child(
            control(
                &format!("{} 项失败", summary.failures),
                t.error,
                move |root, tx| {
                    let chat = &mut root.app.chat;
                    if chat.generation == generation {
                        chat.expanded_tool_calls.insert(id.clone());
                        chat.expanded_tool_calls.insert(raw_toggle.clone());
                        chat.tool_pages.insert(id.clone(), index / PAGE);
                        chat.expanded_tool_calls.insert(call.clone());
                        tx.scroll_center_in(
                            format!("{id}/rows-{}", index / PAGE),
                            format!("{id}/header-{index}"),
                        );
                    }
                },
            )
            .help("定位第一项失败的操作"),
        );
    }
    if let Some(approval) = summary.first_approval {
        let target = format!("approval-{approval}");
        head = head.child(
            control(
                &format!("{} 项待审批", summary.pending),
                t.warn,
                move |root, tx| {
                    if root.app.chat.generation == generation {
                        shell::show_panel(root, RightTab::Approvals);
                        tx.scroll_center_in("approvals-tab", &target);
                    }
                },
            )
            .key(format!("{key}/approval"))
            .help("查看待审批操作"),
        );
    }
    if summary.unknown > 0 {
        head = head.child(
            text(format!("{} 项结果未确认", summary.unknown))
                .key(format!("{key}/unknown"))
                .font(tokens::tabular(tokens::caption()))
                .color(t.warn),
        );
    }
    if summary.spawned == 1
        && let Some(index) = summary.first_spawn
        && let Some(id) = calls[index].work_id(root)
    {
        head = head.child(work_link(root, id));
    }

    let body = col().key(&key).w_full().min_w(0.0).gap(4.0).child(head);
    if !expanded {
        return body;
    }

    let raw_id = raw_key.clone();
    let toolbar = row()
        .key(format!("{key}/toolbar"))
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .pl(12.0)
        .child(
            widgets::caption(&format!("共 {} 次调用", calls.len()))
                .font(tokens::tabular(tokens::caption())),
        )
        .child(el().grow(1.0))
        .child(
            control(
                if show_raw { "证据视图" } else { "原始调用" },
                if show_raw { t.accent_text } else { t.text_secondary },
                move |root, _| flip(root, generation, &raw_id),
            )
            .key(format!("{key}/raw-toggle"))
            .expanded(show_raw),
        );

    let panel = if show_raw {
        raw_calls_view(root, &key, generation, &calls, summary.spawned > 1)
    } else {
        evidence_view(root, &key, &calls, summary.spawned > 1)
    };

    body.child(motion::accordion_body(
        col().w_full().min_w(0.0).gap(6.0).child(toolbar).child(panel),
    ))
}

// Only structured handler metadata can describe an attachment. Legacy raw
// previews may be truncated, untrusted or missing the final page boundary.
fn attachment_detail(call: Receipt<'_>, kind: Kind) -> Option<String> {
    let meta = call.display_meta()?;
    let mut parts = Vec::with_capacity(2);
    if let Some(name) = meta.get("name").and_then(Value::as_str)
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .filter(|s| !s.trim().is_empty())
    {
        parts.push(name.chars().filter(|c| !c.is_control()).take(240).collect::<String>());
    }
    if call.success() == Some(true) {
        let len = meta.get("byte_len").and_then(Value::as_u64);
        if kind == Kind::ReadAttachment {
            if let (Some(start), Some(end)) = (
                meta.get("byte_offset").and_then(Value::as_u64),
                meta.get("next_byte_offset").and_then(Value::as_u64),
            ) {
                if end > start && len.is_none_or(|total| end <= total) {
                    parts.push(format!("{start}–{} B", end - 1));
                } else if end == start {
                    parts.push("0 B".to_owned());
                }
            }
        } else if let Some(len) = len {
            parts.push(format!("{len} B"));
        }
    }
    (!parts.is_empty()).then(|| parts.join("  "))
}

fn evidence_view(
    root: &Root,
    key: &str,
    calls: &[Receipt<'_>],
    multiple_work: bool,
) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key(format!("{key}/evidence"))
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .pl(12.0)
        .py(2.0);

    // 2. Query chips (with result counts, top domains, and duplicate badges).
    let chips = collect_query_chips(calls);
    if !chips.is_empty() {
        let mut chip_row = row().w_full().min_w(0.0).gap(6.0).flex_wrap();
        for (idx, chip) in chips.into_iter().enumerate() {
            let mut label = chip.query;
            if let Some(n) = chip.count {
                label.push_str(&format!(" · {n} 条"));
            }
            if !chip.domains.is_empty() {
                label.push_str(" · ");
                label.push_str(&chip.domains.join(", "));
            }
            let mut pill = row()
                .key(format!("{key}/q-{idx}"))
                .items_center()
                .gap(5.0)
                .px(8.0)
                .py(3.0)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .child(icons::icon(
                    "search",
                    11.0,
                    if chip.failed { t.error } else { t.text_tertiary },
                ))
                .child(
                    text(label)
                        .font(tokens::tabular(tokens::caption()))
                        .color(if chip.failed { t.error } else { t.text_secondary })
                        .max_w(420.0)
                        .truncate(),
                );
            if chip.duplicate {
                pill = pill.child(
                    text("重复")
                        .font(tokens::caption())
                        .color(t.warn),
                );
            } else if chip.failed {
                pill = pill.child(
                    text("失败")
                        .font(tokens::caption())
                        .color(t.error),
                );
            }
            chip_row = chip_row.child(pill);
        }
        wrap = wrap.child(chip_row);
    }

    // 3. Indented page cards for fetched pages & compact search hits.
    let pages = collect_page_cards(calls);
    if !pages.is_empty() {
        let mut card_col = col()
            .key(format!("{key}/pages"))
            .w_full()
            .min_w(0.0)
            .gap(4.0)
            .pl(12.0);
        for (idx, card) in pages.into_iter().enumerate() {
            let mut meta_parts = Vec::with_capacity(4);
            if !card.domain.is_empty() {
                meta_parts.push(card.domain);
            }
            if card.fetched {
                if let Some(code) = card.status_code {
                    meta_parts.push(format!("HTTP {code}"));
                }
                if let Some(bytes) = card.raw_bytes {
                    meta_parts.push(tokens::human_bytes(bytes));
                }
                if card.cache_hit {
                    meta_parts.push("缓存".to_owned());
                }
            }
            let mut item = col()
                .key(format!("{key}/page-{idx}"))
                .w_full()
                .min_w(0.0)
                .gap(1.0)
                .px(8.0)
                .py(5.0)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg.alpha(0.6))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_center()
                        .gap(6.0)
                        .child(icons::icon(
                            if card.fetched { "globe" } else { "file" },
                            11.0,
                            if card.failed { t.error } else { t.text_tertiary },
                        ))
                        .child(
                            text(card.title)
                                .font(tokens::caption())
                                .color(if card.failed { t.error } else { t.text })
                                .min_w(0.0)
                                .shrink()
                                .truncate(),
                        ),
                );
            if !meta_parts.is_empty() {
                item = item.child(
                    text(meta_parts.join(" · "))
                        .font(tokens::tabular(tokens::caption()))
                        .color(t.text_tertiary)
                        .pl(17.0)
                        .truncate(),
                );
            }
            item = item.child(
                text(card.url)
                    .font(tokens::mono())
                    .color(t.text_tertiary)
                    .selectable(true)
                    .pl(17.0)
                    .truncate(),
            );
            card_col = card_col.child(item);
        }
        wrap = wrap.child(card_col);
    }

    // 3. Compact non-web step rows (read_file, write_attachment, shell, spawn_work, etc.).
    // Per-call timings (`ms`) live exclusively in the expanded `原始调用` view.
    let other_calls: Vec<(usize, Receipt<'_>)> = calls
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, c)| !matches!(Kind::of(c.name()), Kind::WebSearch | Kind::WebFetch))
        .collect();
    if !other_calls.is_empty() {
        let mut step_col = col().w_full().min_w(0.0).gap(3.0);
        for (idx, call) in other_calls {
            let kind = Kind::of(call.name());
            let attachment = matches!(kind, Kind::ReadAttachment | Kind::WriteAttachment);
            let mut line = row()
                .key(format!("{key}/ev-step-{idx}"))
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .h(24.0)
                .child(icons::icon(kind.icon(), 12.0, t.text_tertiary))
                .child(
                    text(kind.action())
                        .font(tokens::caption())
                        .color(t.text_secondary),
                );
            if attachment && let Some(detail) = attachment_detail(call, kind) {
                line = line.child(
                    text(&detail)
                        .key(format!("{key}/attachment-{idx}"))
                        .font(tokens::tabular(tokens::caption()))
                        .color(t.text_secondary)
                        .min_w(0.0)
                        .shrink()
                        .truncate_middle()
                        .help_when_truncated(detail),
                );
            }
            match call.success() {
                Some(true) if attachment => {
                    let noop = kind == Kind::WriteAttachment
                        && call.display_meta().and_then(|m| m.get("changed"))
                            .and_then(Value::as_bool) == Some(false);
                    line = line.child(widgets::caption(if noop { "无变化" } else { "完成" }));
                }
                Some(true) => {}
                Some(false) => {
                    line = line.child(widgets::caption("失败").color(t.error));
                }
                None if call.approval(root).is_some() => {
                    line = line.child(widgets::caption("待审批").color(t.warn));
                }
                None if matches!(call, Receipt::Stream(_, true)) => {
                    line = line.child(widgets::caption("进行中").color(t.accent_text));
                }
                None => {
                    line = line.child(widgets::caption("结果未确认").color(t.warn));
                }
            }
            if multiple_work && let Some(id) = call.work_id(root) {
                line = line.child(work_link(root, id));
            }
            step_col = step_col.child(line);
        }
        wrap = wrap.child(step_col);
    }

    wrap
}

fn raw_calls_view(
    root: &Root,
    key: &str,
    generation: u64,
    calls: &[Receipt<'_>],
    multiple_work: bool,
) -> El {
    let t = tokens::tokens();
    let pages = calls.len().div_ceil(PAGE);
    let page = root
        .app
        .chat
        .tool_pages
        .get(key)
        .copied()
        .unwrap_or(0)
        .min(pages - 1);
    let mut list = col()
        .key(format!("{key}/page-{page}"))
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .pl(12.0);
    if pages > 1 {
        let page_button = |name: &str, target: Option<usize>| {
            let id = key.to_owned();
            control(name, t.text_secondary, move |root, _| {
                if root.app.chat.generation == generation
                    && let Some(target) = target
                {
                    root.app.chat.tool_pages.insert(id.clone(), target);
                }
            })
            .disabled(target.is_none())
        };
        list = list.child(
            row()
                .items_center()
                .gap(6.0)
                .child(page_button("上一页", page.checked_sub(1)))
                .child(
                    widgets::caption(&format!("{} / {}", page + 1, pages))
                        .font(tokens::tabular(tokens::caption())),
                )
                .child(page_button(
                    "下一页",
                    (page + 1 < pages).then_some(page + 1),
                )),
        );
    }
    let mut rows = col()
        .key(format!("{key}/rows-{page}"))
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .max_h(260.0)
        .gap(2.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for index in page * PAGE..calls.len().min((page + 1) * PAGE) {
        rows = rows.child(detail(
            root,
            key,
            index,
            calls[index],
            multiple_work,
            calls.len() == 1,
        ));
    }
    list.child(rows)
}

fn detail(
    root: &Root,
    group: &str,
    index: usize,
    call: Receipt<'_>,
    multiple_work: bool,
    only: bool,
) -> El {
    let t = tokens::tokens();
    let id = disclosure_id(group, call, index);
    let expanded = only || root.app.chat.expanded_tool_calls.contains(&id);
    let generation = root.app.chat.generation;
    let (status, color) = match call.success() {
        Some(true) => ("完成", t.text_tertiary),
        Some(false) => ("失败", t.error),
        None if call.approval(root).is_some() => ("待审批", t.warn),
        None if matches!(call, Receipt::Stream(_, true)) => ("进行中", t.accent_text),
        None => ("结果未确认", t.warn),
    };
    let name = call.name();
    let kind_label = Kind::of(name).action();
    let mut entry = col()
        .key(format!("{group}/entry-{index}"))
        .min_w(0.0)
        .w_full()
        .gap(2.0);
    let mut line = row().items_center().min_w(0.0).shrink().gap(6.0).h(26.0);
    if !only {
        line = line
            .role("button")
            .focusable(true)
            .label(format!("第 {} 项，{kind_label}（{name}），{status}", index + 1))
            .expanded(expanded)
            .radius(tokens::RADIUS_SM)
            .hover(t.press_overlay)
            .press(t.press_overlay)
            .child(icons::icon(
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                12.0,
                t.text_tertiary,
            ))
            .on_press(move |root: &mut Root| flip(root, generation, &id));
    }
    line = line
        .child(
            text(name)
                .font(tokens::mono())
                .color(t.text_secondary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(name),
        )
        .child(widgets::caption(status).color(color));
    if let Some(ms) = call.duration() {
        line = line
            .child(widgets::caption(&format!("{ms} ms")).font(tokens::tabular(tokens::caption())));
    }
    let mut header = row()
        .key(format!("{group}/header-{index}"))
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(6.0)
        .child(line);
    if multiple_work && let Some(id) = call.work_id(root) {
        header = header.child(work_link(root, id));
    }
    entry = entry.child(header);
    if !expanded {
        return entry;
    }
    let mut body = col()
        .key(format!("{group}/preview-{index}"))
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .pl(17.0)
        .pb(5.0);
    let mut present = false;
    for (output, label) in [(false, "参数"), (true, "输出")] {
        let Some(preview) = call.preview(output) else {
            continue;
        };
        present = true;
        let value = preview.into_owned();
        let count = value.lines().count();
        let copy = if output {
            "复制输出"
        } else {
            "复制参数"
        };
        let text_body = text(&value)
            .font(tokens::mono())
            .selectable(true)
            .color(t.text_secondary)
            .w_full()
            .wrap_anywhere();
        let action = icons::control("copy", copy, true)
            .size(22.0, 22.0)
            .on_press(move |_root: &mut Root, tx: &mut Tx| tx.copy(value.clone()));
        body = body
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .child(widgets::caption(&format!("{label} · {count} 行")))
                    .child(action),
            )
            .child(text_body);
    }
    let live_only = matches!(
        call.name(),
        "read_tool_output"
            | "inspect_work"
            | "memory_recall"
            | "save_explicit_memory"
            | "ask_user"
            | "set_work_permission"
            | "emit_milestone"
            | "loop"
            | "list_skills"
            | "read_skill"
    );
    if let Receipt::Saved(v) = call
        && let Some(src) = v.get("blocker_source").and_then(Value::as_str)
    {
        let label = match src {
            "user_instruction" => "用户指令",
            "permission_policy" => "权限策略",
            "skill_rule" => "技能规则",
            "auto_review" => "自动审核",
            "technical_failure" => "技术故障",
            other => other,
        };
        body = body.child(widgets::caption(&format!("阻塞来源：{label}")));
    }
    let live_unarchived = live_only && call.success().is_some();
    if call.name() == "loop" {
        body = body.child(widgets::caption("内部控制步骤，不展示控制参数"));
    } else if !present {
        body = body.child(widgets::caption(if live_unarchived {
            "实时查询结果不存档预览"
        } else {
            "无参数与输出预览"
        }));
    } else if live_unarchived && call.preview(true).is_none() {
        body = body.child(widgets::caption("实时查询结果不存档预览"));
    }
    entry.child(motion::accordion_body(body))
}
