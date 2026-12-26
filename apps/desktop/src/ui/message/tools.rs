//! A turn is the smallest contiguous activity sequence the Chat API exposes.
//! Keep the collapsed path allocation-free per call: it neither serializes
//! arbitrary JSON nor builds hidden widgets. Only materialize one detail page.
use super::{Root, ToolCallView, json_preview};
use crate::app::{RightTab, work::is_shell};
use crate::ui::{icons, motion, shell, tokens, widgets};
use rune::{El, ScrollSpec, TextStyle, Tx, col, row, text};
use serde_json::Value;
use std::borrow::Cow;

const PAGE: usize = 8;

#[derive(Clone, Copy)]
pub(super) enum Calls<'a> {
    Saved(&'a [Value]),
    Stream(&'a [ToolCallView], bool),
}

#[derive(Clone, Copy)]
enum Receipt<'a> {
    Saved(&'a Value),
    Stream(&'a ToolCallView, bool),
}

impl<'a> Calls<'a> {
    fn len(self) -> usize {
        match self {
            Self::Saved(rows) => rows.len(),
            Self::Stream(rows, _) => rows.len(),
        }
    }

    fn at(self, index: usize) -> Receipt<'a> {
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

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Spawn,
    Inspect,
    Permission,
    Question,
    Steer,
    Cancel,
    Shell,
    Read,
    Search,
    Edit,
    Web,
    Browser,
    Desktop,
    Recall,
    Save,
    Plan,
    Math,
    React,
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
            "read_file" | "read_tool_output" => Self::Read,
            "list_dir" | "grep_files" => Self::Search,
            "apply_patch" => Self::Edit,
            "web_search" | "web_fetch" => Self::Web,
            n if n.starts_with("browser_") => Self::Browser,
            n if n.starts_with("desktop_") => Self::Desktop,
            "memory_recall" => Self::Recall,
            "save_explicit_memory" => Self::Save,
            "update_plan" => Self::Plan,
            "math_eval" => Self::Math,
            "react_to_message" => Self::React,
            _ => Self::Other,
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Spawn | Self::Steer | Self::Cancel => "work",
            Self::Permission => "verify",
            Self::Shell => "terminal",
            Self::Inspect | Self::Search | Self::Web => "search",
            Self::Read => "file",
            Self::Edit => "pencil",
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
            Self::Read => "读取内容",
            Self::Search => "查找文件",
            Self::Edit => "修改文件",
            Self::Web => "查阅网页",
            Self::Browser => "操作浏览器",
            Self::Desktop => "操作桌面",
            Self::Recall => "查阅记忆",
            Self::Save => "保存记忆",
            Self::Plan => "更新计划",
            Self::Math => "计算表达式",
            Self::React => "回应消息",
            Self::Other => "调用工具",
        }
    }

    fn completed(self, n: usize, follows_spawn: bool) -> String {
        match self {
            Self::Spawn => format!("委派了 {n} 个任务"),
            Self::Inspect if follows_spawn => format!("查询 {n} 次"),
            Self::Shell => format!("执行了 {n} 条命令"),
            _ if n == 1 => self.action().to_owned(),
            _ => format!("{} {n} 次", self.action()),
        }
    }
}

#[derive(Default)]
struct Summary<'a> {
    // Retain the first two distinct successful actions in original order.
    counts: [Option<(Kind, usize)>; 2],
    others: usize,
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
    fn read(root: &'a Root, calls: Calls<'_>) -> Self {
        let mut summary = Summary::default();
        for index in 0..calls.len() {
            let call = calls.at(index);
            match call.success() {
                Some(true) => {
                    let kind = Kind::of(call.name());
                    if kind == Kind::Spawn {
                        summary.spawned += 1;
                        summary.first_spawn.get_or_insert(index);
                        // A successful spawn is separate from its child's
                        // approvals. Never match a worker's local call ID to
                        // the Chat tool or trust a model-written title alone.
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
        summary
    }

    fn label(&self, first: Kind) -> String {
        let mut parts = Vec::with_capacity(4);
        for (kind, n) in self.counts.iter().flatten() {
            parts.push(kind.completed(*n, first == Kind::Spawn));
        }
        if self.others > 0 {
            parts.push(format!("另有 {} 次操作", self.others));
        }
        if self.unknown > 0 {
            parts.push(format!("{} 项结果未确认", self.unknown));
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
    Kind::of(name).action()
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
        .radius(6.0)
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
        .radius(5.0)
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
    let link = control("查看任务", t.accent_text, move |root, tx| {
        if root.app.chat.generation == generation {
            crate::ui::transcript::bookmark(root, tx);
            shell::open_work(root, &id);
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
    debug_assert!(calls.len() != 0);
    let t = tokens::tokens();
    let generation = root.app.chat.generation;
    // A connection restored mid-turn may not have seen TurnStarted.
    // A later anonymous turn must never inherit this disclosure's page.
    let key = match turn {
        Some(turn) => format!("chat-activity/{turn}"),
        None => format!("chat-anonymous/{}", root.app.chat.turn_generation),
    };
    let expanded = root.app.chat.expanded_tool_calls.contains(&key);
    let summary = Summary::read(root, calls);
    let first = Kind::of(calls.at(0).name());
    let label = summary.label(first);
    let id = key.clone();
    let mut head = row().w_full().min_w(0.0).gap(6.0).items_center().child(
        toggle(summary.running.unwrap_or(first).icon(), &label, expanded)
            .key(format!("{key}/toggle"))
            .on_press(move |root: &mut Root| flip(root, generation, &id)),
    );
    if let Some(index) = summary.first_failure {
        let id = key.clone();
        let call = disclosure_id(&key, calls.at(index), index);
        head = head.child(
            control(
                &format!("{} 项失败", summary.failures),
                t.error,
                move |root, tx| {
                    let chat = &mut root.app.chat;
                    if chat.generation == generation {
                        chat.expanded_tool_calls.insert(id.clone());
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
    if summary.spawned == 1
        && let Some(index) = summary.first_spawn
        && let Some(id) = calls.at(index).work_id(root)
    {
        head = head.child(work_link(root, id));
    }
    let body = col().key(&key).w_full().min_w(0.0).gap(2.0).child(head);
    if !expanded {
        return body;
    }
    let pages = calls.len().div_ceil(PAGE);
    let page = root
        .app
        .chat
        .tool_pages
        .get(&key)
        .copied()
        .unwrap_or(0)
        .min(pages - 1);
    let mut list = col()
        .key(format!("{key}/page-{page}"))
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .pl(20.0);
    if pages > 1 {
        let page_button = |name: &str, target: Option<usize>| {
            let id = key.clone();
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
    // Keep the disclosure and page controls visible as the previews expand.
    // Share a viewport across the page so the wheel doesn't get trapped in
    // nested scroll panes for individual calls.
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
            &key,
            index,
            calls.at(index),
            summary.spawned > 1,
            calls.len() == 1,
        ));
    }
    body.child(motion::accordion_body(list.child(rows)))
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
        None => ("结果未确认", t.text_secondary),
    };
    let name = call.name();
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
            .label(format!("第 {} 项，{name}，{status}", index + 1))
            .expanded(expanded)
            .radius(5.0)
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
    if !present {
        body = body.child(widgets::caption("无参数与输出预览"));
    }
    entry.child(motion::accordion_body(body))
}
