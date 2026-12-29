//! The reading column owns scrolling and navigation. The composer and the
//! title bar are siblings, so opening a tool or report never scrolls them away.

use std::borrow::Cow;
use std::cell::Cell;
use std::hash::{Hash, Hasher};

use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, text, text_input};

use crate::api::dto::ChatNode;
use crate::app::Command;
use crate::app::window::WindowRequest;
use crate::ui::{Root, adapter, compress, icons, message, motion, shell, tokens, widgets};

const SCROLL: &str = "messages-scroll";

#[derive(Default)]
pub struct Reading {
    scrolled_up: Option<u64>,
    bookmark: Option<(u64, String, f32)>,
    detached: Option<u64>,
    requested_tail: Option<(u64, u64)>,
    reports_expanded: Option<u64>,
    last_tail: Cell<Option<(u64, usize, bool)>>,
}

/// Capture only on navigation. Rune resolves this read against the outgoing
/// virtual list before the commit, with no per-frame measurement or polling.
pub(super) fn bookmark(root: &mut Root, tx: &mut Tx) {
    if root.app.nav.screen != crate::app::Screen::Chat {
        return;
    }
    let generation = root.app.chat.generation;
    let reading = &mut root.ui.reading;
    reading.bookmark = None;
    if reading.scrolled_up != Some(generation) && !root.app.chat.has_more_after {
        return;
    }
    tx.read_anchor("messages", move |root: &mut Root, anchor, _| {
        if root.app.chat.generation == generation {
            root.ui.reading.bookmark = anchor.map(|(key, y)| (generation, key, y));
        }
    });
}

impl Reading {
    // Do not hold up a burst of deltas or replay an entire recovered reply.
    // Retain just the previous length, never an extra copy of the response.
    pub fn animate_tail(&self, generation: u64, live: &crate::app::state::LiveTurn) -> bool {
        if !live.active || tokens::display_preferences().reduced_motion() {
            return false;
        }
        let len = live.message.len();
        let animate = match self.last_tail.get() {
            Some((g, last, previous)) if g == generation && last == len => previous,
            Some((g, last, _)) if g == generation && len > last => len - last < 96,
            _ => len < 96,
        };
        self.last_tail.set(Some((generation, len, animate)));
        animate
    }
}

pub fn view(root: &Root, width: f32) -> El {
    let width = tokens::column_width(width);
    let mut stage = col().key("transcript").w_full().grow(1.0).min_h(0.0);
    if root.ui.find_open {
        stage = stage.child(find_bar(root).max_w(width).self_center());
    }
    if let Some(error) = root.app.chat.error.as_deref() {
        stage = stage.child(recovery(error).max_w(width).self_center());
    }
    stage = stage.child(messages(root, width));
    if root.app.chat.live.is_none()
        && root.app.chat.interrupted_turn.is_some()
        && root.app.conn.resync_pending.is_none()
    {
        let t = tokens::tokens();
        let bar = row()
            .key("interrupted-turn-banner")
            .w_full()
            .max_w(width)
            .self_center()
            .items_center()
            .gap(tokens::S3)
            .px(tokens::S3)
            .py(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                text("上次回复尚未完成，已保留原消息与附件。")
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .grow(1.0)
                    .wrap_anywhere(),
            )
            .child(
                widgets::button("继续生成", widgets::Tone::Primary, |root| {
                    adapter::continue_interrupted_turn(root);
                })
                .key("interrupted-turn-continue")
                .h(28.0),
            );
        stage = stage.child(bar);
    }
    let inbox = &root.app.chat.inbox;
    let conn = &root.app.conn;
    if (!inbox.notes.is_empty() || inbox.error.is_some())
        && inbox.source
            == Some((
                conn.daemon_generation,
                conn.stream_generation,
                conn.resync_generation,
            ))
        && conn.resync_pending.is_none()
        && !conn.epoch_changed()
    {
        stage = stage.child(reports(root).max_w(width).self_center());
    }
    stage
}

// Keep matching out of the stream-delta path. Across ordinary rebuilds only
// the bounded window's identities and the short query are read; navigation
// rechecks current data instead of capturing a stale page in each handler.
fn matches(root: &Root) -> impl Iterator<Item = &ChatNode> {
    let query = root.ui.find.text.trim();
    root.app.visible_nodes().iter().filter(move |n| {
        if query.is_empty() {
            return false;
        }
        let fold = rune_kit::search::Fold::default();
        let Some(view) = super::inline_files::layout(root, n) else {
            return fold.contains(&n.content_text, query);
        };
        fold.contains(view.body(n), query)
            || view
                .files
                .iter()
                .any(|file| fold.contains(&file.name, query))
    })
}

fn find_bar(root: &Root) -> El {
    let t = tokens::tokens();
    let chat = &root.app.chat;
    let count = rune::memo(
        "stage-find-count",
        (
            chat.generation,
            chat.window_generation,
            root.ui.inline_files.len(),
            chat.loading,
            NodeKeys(root.app.visible_nodes()),
            &root.ui.find.text,
            root.ui.find_match_index,
            tokens::display_preferences().local.appearance as u8,
        ),
        || {
            let count = matches(root).count();
            let label = if root.ui.find.text.trim().is_empty() {
                String::new()
            } else if count == 0 {
                "无匹配".into()
            } else {
                format!("{} / {count}", root.ui.find_match_index % count + 1)
            };
            text(label)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary)
        },
    );
    row()
        .key("stage-find")
        .w_full()
        .py(tokens::S1)
        .gap(tokens::S1)
        .items_center()
        .child(
            text_input(&root.ui.find, tokens::body())
                .key("stage-find-input")
                .label("在已加载消息中查找")
                .placeholder("在已加载消息中查找", t.text_tertiary)
                .color(t.text)
                .h(32.0)
                .px(tokens::S3)
                .radius(8.0)
                .fill(t.sidebar_bg)
                .grow(1.0)
                .min_w(0.0)
                .on_mount(|_: &mut Root, tx| tx.focus("stage-find-input", false))
                .on_edit(|root: &mut Root| &mut root.ui.find)
                .on_input_change(|root: &mut Root, tx| {
                    if !root.ui.find.is_composing() {
                        root.ui.find_match_index = 0;
                        jump_find(root, tx, 0);
                    }
                })
                .on_submit(|root: &mut Root, tx| jump_find(root, tx, 1)),
        )
        .child(count)
        .child(find_arrow("上一个匹配", "↑", -1))
        .child(find_arrow("下一个匹配", "↓", 1))
        .child(icons::button("x", "关闭查找", |root| {
            root.ui.find_open = false;
            root.ui.find_match_index = 0;
            root.ui.find = rune::TextEdit::new("");
        }))
}

fn find_arrow(label: &str, symbol: &str, step: isize) -> El {
    let t = tokens::tokens();
    el().role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(8.0)
        .press(t.press_overlay)
        .child(text(symbol).font(tokens::section()).color(t.text_secondary))
        .on_press(move |root: &mut Root, tx: &mut Tx| jump_find(root, tx, step))
}

fn jump_find(root: &mut Root, tx: &mut Tx, step: isize) {
    let hits = matches(root).collect::<Vec<_>>();
    if hits.is_empty() {
        return;
    }
    let index = (root.ui.find_match_index as isize + step).rem_euclid(hits.len() as isize) as usize;
    let key = format!("node-{}", hits[index].id);
    root.ui.find_match_index = index;
    tx.release_stick_bottom(SCROLL);
    tx.scroll_center_in(SCROLL, key);
}

fn recovery(error: &str) -> El {
    let t = tokens::tokens();
    row()
        .key("messages-retry")
        .w_full()
        .py(tokens::S2)
        .gap(tokens::S2)
        .items_center()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .max_h(64.0)
                .scroll(ScrollSpec::default())
                .child(
                    text(error)
                        .font(tokens::body())
                        .color(t.error)
                        .wrap_anywhere(),
                ),
        )
        .child(widgets::button("重试", widgets::Tone::Secondary, |root| {
            let request = root
                .app
                .chat
                .refresh_request(root.ui.visible_message_rows.clone());
            adapter::dispatch(root, Command::LoadNodeWindow(request));
        }))
}

fn reports(root: &Root) -> El {
    use adapter::ReportPage;
    let chat = &root.app.chat;
    let generation = chat.generation;
    let inbox = &chat.inbox;
    let count = inbox.notes.len();
    let expanded = root.ui.reading.reports_expanded == Some(generation);
    let mut tray = col()
        .key("chat-inbox")
        .w_full()
        .gap(tokens::S1)
        .py(tokens::S1);
    let action = move |label: &str, page: ReportPage| {
        widgets::button(label, widgets::Tone::Ghost, move |root| {
            if root.app.chat.generation == generation {
                adapter::read_reports(root, page);
            }
        })
        .disabled(inbox.pending.is_some())
    };
    if let Some(error) = &inbox.error {
        tray = tray.child(
            row()
                .w_full()
                .items_center()
                .gap(tokens::S1)
                .child(
                    widgets::caption("任务汇报暂时无法加载")
                        .help(error)
                        .grow(1.0),
                )
                .child(action("重试", ReportPage::Latest)),
        );
    }
    if count == 0 {
        return tray;
    }
    if inbox.hidden {
        return tray.child(
            widgets::button("查看任务汇报", widgets::Tone::Ghost, move |root| {
                if root.app.chat.generation == generation {
                    root.app.chat.inbox.hidden = false;
                }
            })
            .self_end(),
        );
    }
    let paged = inbox.next.is_some() || !inbox.previous.is_empty();
    if count > 1 || paged {
        let mut bar = row()
            .w_full()
            .items_center()
            .flex_wrap()
            .child(
                widgets::button(
                    &if expanded {
                        "收起汇报".into()
                    } else if paged {
                        "展开任务汇报".into()
                    } else {
                        format!("查看 {count} 条汇报")
                    },
                    widgets::Tone::Ghost,
                    move |root| {
                        if root.app.chat.generation == generation {
                            root.ui.reading.reports_expanded = (!expanded).then_some(generation);
                        }
                    },
                )
                .expanded(expanded),
            )
            .child(el().grow(1.0));
        if expanded && !inbox.previous.is_empty() {
            bar = bar.child(action("较新", ReportPage::Newer));
        }
        if expanded && inbox.next.is_some() {
            bar = bar.child(action("更早", ReportPage::Older));
        }
        tray = tray.child(bar);
    }
    let mut rows = col().w_full().max_h(130.0).scroll(ScrollSpec::default());
    for (i, note) in inbox
        .notes
        .iter()
        .take(if expanded { count } else { 1 })
        .enumerate()
    {
        let id = note.work_id.clone();
        let report_id = note.id.clone();
        let mut line = row()
            .key(format!("inbox-{}", note.id))
            .w_full()
            .gap(tokens::S1)
            .items_center()
            .child(
                text(format!("Work · {}   {}", note.status, note.summary))
                    .font(tokens::body())
                    .color(tokens::tokens().text_secondary)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0)
                    .help(format!(
                        "{}  {}",
                        crate::platform::time::format_local(note.at_ms),
                        note.summary
                    )),
            )
            .child(widgets::button_tx(
                "查看",
                widgets::Tone::Ghost,
                move |root, tx| {
                    let chat = &root.app.chat;
                    if chat.generation == generation
                        && chat
                            .inbox
                            .notes
                            .get(i)
                            .is_some_and(|n| n.id == report_id && n.work_id == id)
                    {
                        shell::open_work_in_panel(root, &id);
                        tx.animated();
                    }
                },
            ));
        if i == 0 {
            line = line.child(icons::button("x", "暂时隐藏任务汇报", move |root| {
                if root.app.chat.generation == generation {
                    root.app.chat.inbox.hidden = true;
                    root.ui.reading.reports_expanded = None;
                }
            }));
        }
        rows = rows.child(line);
    }
    tray.child(rows)
}

#[derive(Clone, Copy)]
enum Row {
    Older,
    Node(usize),
    Newer,
    Live,
    Stopped,
}

#[derive(Clone, Copy)]
struct Rows {
    before: usize,
    nodes: usize,
    after: bool,
    stopped: bool,
}

impl Rows {
    fn at(self, index: usize) -> Row {
        if index < self.before {
            Row::Older
        } else if index < self.before + self.nodes {
            Row::Node(index - self.before)
        } else if self.after {
            Row::Newer
        } else if self.stopped {
            Row::Stopped
        } else {
            Row::Live
        }
    }
}

// A branch change or replacement can preserve the row count. Hash only
// ordered IDs in the bounded page, never a growing response or the outline.
struct NodeKeys<'a>(&'a [ChatNode]);

impl Hash for NodeKeys<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for node in self.0 {
            node.id.hash(state);
        }
    }
}

fn messages(root: &Root, width: f32) -> El {
    let prefs = tokens::display_preferences();
    let chat = &root.app.chat;
    let generation = chat.generation;
    let rows = Rows {
        before: usize::from(chat.has_more_before),
        nodes: root.app.visible_nodes().len(),
        after: chat.has_more_after,
        stopped: chat.stopped.is_some(),
    };
    let live = !rows.after && root.app.visible_live().is_some();
    let count = rows.before + rows.nodes + usize::from(rows.after || live || rows.stopped);
    if count == 0 {
        let empty = col()
            .key("messages-empty")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center();
        return if chat.loading {
            empty.child(motion::status_text(widgets::caption("正在加载对话…")))
        } else if chat.error.is_none() {
            empty.child(widgets::caption("发送第一条消息，开始对话"))
        } else {
            empty
        };
    }
    let list = col()
        .key("messages")
        .role("log")
        .label("对话消息")
        .w_full()
        .max_w(width)
        .self_center()
        .pt(tokens::S8)
        .pb(tokens::S4)
        .growth(GrowthSpec::default())
        .whole_rows()
        .virtual_rows(
            count,
            118.0,
            move |root: &Root, index: usize| -> Cow<'_, str> {
                match rows.at(index) {
                    Row::Node(i) => Cow::Owned(
                        root.app
                            .visible_nodes()
                            .get(i)
                            .map(|n| format!("node-{}", n.id))
                            .unwrap_or_else(|| format!("stale-{index}")),
                    ),
                    Row::Older => Cow::Borrowed("more-before"),
                    Row::Newer => Cow::Borrowed("more-after"),
                    Row::Live => Cow::Borrowed("live"),
                    Row::Stopped => Cow::Borrowed("stopped"),
                }
            },
            move |root: &Root, index: usize| {
                tokens::with_display_preferences(prefs, || build_row(root, rows.at(index), width))
            },
        )
        .virtual_rows_version((
            generation,
            root.ui.inline_files.len(),
            prefs.local.reply_size,
            rows.before,
            rows.after,
            rows.stopped,
            live,
            NodeKeys(root.app.visible_nodes()),
        ))
        .virtual_overscan(1.5, 1.0)
        .on_visible_rows(|root: &mut Root, range| {
            #[cfg(all(debug_assertions, feature = "perf"))]
            crate::perf::record_visible_rows(root, range.clone());
            let redraw =
                !root.app.prefs.compress_collapsed && compress::anchor_changed(root, &range);
            adapter::visible_rows(root, range);
            redraw
        });

    let viewport = col()
        .key(SCROLL)
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: !rows.after,
        })
        .on_mount(move |root: &mut Root, tx| {
            if let Some((saved, key, y)) = root.ui.reading.bookmark.take()
                && generation == saved
                && generation == root.app.chat.generation
                && root.app.chat.scroll_to_node.is_none()
            {
                tx.release_stick_bottom(SCROLL);
                tx.scroll_key_to(key, y);
            }
        })
        .on_at_bottom_if(move |root: &mut Root, at_bottom| {
            if root.app.chat.generation == generation {
                root.ui.reading.scrolled_up = (!at_bottom).then_some(generation);
            }
            false
        })
        .on_scroll_tail_gap_if(112.0, move |root: &mut Root, far| {
            if root.app.chat.generation != generation {
                return false;
            }
            let next = far.then_some(generation);
            let changed = root.ui.reading.detached != next;
            root.ui.reading.detached = next;
            changed
        })
        .child(list);
    let mut pane = col()
        .key(format!("reading-{generation}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(viewport);
    if rows.after || root.ui.reading.detached == Some(generation) {
        pane = pane.child(return_to_tail(root));
    }
    // Only a successfully received, still-current Latest page may reattach
    // after an asynchronous jump. A subsequent navigation supersedes it.
    let ticket = (generation, chat.window_generation);
    if !rows.after
        && !chat.loading
        && chat.error.is_none()
        && root.ui.reading.requested_tail == Some(ticket)
    {
        pane = pane.child(el().key("rejoin-tail").size(0.0, 0.0).on_mount(
            move |root: &mut Root, tx| {
                if root.ui.reading.requested_tail.take() == Some(ticket) {
                    tx.scroll_to_bottom_instant(SCROLL);
                }
            },
        ));
    }
    pane
}

fn return_to_tail(root: &Root) -> El {
    let t = tokens::tokens();
    let loading = root.app.chat.loading && root.app.chat.has_more_after;
    let jump = el()
        .key("return-to-tail")
        .role("button")
        .label("回到最新消息")
        .focusable(true)
        .h(32.0)
        .px(tokens::S3)
        .radius(16.0)
        .center()
        .fill(t.card)
        .border(1.0, t.separator)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(
            text(if loading {
                "正在加载…"
            } else {
                "↓  回到最新"
            })
            .font(tokens::caption())
            .color(t.text_secondary),
        )
        .on_press(|root: &mut Root, tx: &mut Tx| {
            if root.app.chat.has_more_after {
                if !root.app.chat.loading {
                    adapter::dispatch(root, Command::LoadNodeWindow(WindowRequest::Latest));
                    let chat = &root.app.chat;
                    root.ui.reading.requested_tail =
                        Some((chat.generation, chat.window_generation));
                }
            } else {
                tx.scroll_to_bottom(SCROLL);
            }
        });
    row()
        .pin(Some(0.0), None, Some(0.0), Some(12.0))
        .center()
        .raise()
        .child(jump)
}

fn build_row(root: &Root, entry: Row, width: f32) -> El {
    match entry {
        Row::Older | Row::Newer => {
            let older = matches!(entry, Row::Older);
            let label = if older {
                "加载更早的消息"
            } else {
                "加载更新的消息"
            };
            row()
                .w_full()
                .center()
                .py(tokens::S2)
                .child(widgets::button(label, widgets::Tone::Ghost, move |root| {
                    if !root.app.chat.loading {
                        let request = if older {
                            WindowRequest::Older
                        } else {
                            WindowRequest::Newer
                        };
                        adapter::dispatch(root, Command::LoadNodeWindow(request));
                    }
                }))
        }
        Row::Node(index) => root
            .app
            .visible_nodes()
            .get(index)
            .map(|node| message::node_row(root, node, width).arrives_whole())
            .unwrap_or_else(|| el().h(0.0)),
        Row::Live => root
            .app
            .visible_live()
            .map(|live| message::live_row(root, live, width).streaming(live.active))
            .unwrap_or_else(|| el().h(0.0)),
        Row::Stopped => root
            .app
            .chat
            .stopped
            .as_ref()
            .map(|reply| message::stopped_row(root, reply, width))
            .unwrap_or_else(|| el().h(0.0)),
    }
}
