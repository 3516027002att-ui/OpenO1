//! Local observer state. Reading the feed never moves a worker's inbox cursor.
mod post;
#[cfg(test)]
mod tests;
mod toolbar;

use super::{Root, Scope, SwarmUi, Tab, current_board, edit, get, member_name, online, supported};
use crate::ui::{tokens, widgets};
use openo1_protocol::{SWARM_MAX_POSTS, SwarmBoard, SwarmPost};
use rune::{El, GrowthSpec, ScrollSpec, TextEdit, Tx, col, el, row};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

const PAGE: usize = 200;
const SCROLL: &str = "swarm-feed-scroll";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Sender,
    Recipient,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Recipient {
    #[default]
    Any,
    Public,
    Everyone,
    Member(String),
}

#[derive(Debug, Clone, Default)]
struct Filters {
    search: TextEdit,
    from: Option<String>,
    to: Recipient,
    hidden: HashSet<String>,
}

impl Filters {
    fn constrained(&self) -> bool {
        self.from.is_some() || self.to != Recipient::Any || !self.hidden.is_empty()
    }

    fn active(&self) -> bool {
        self.constrained() || !self.search.text.trim().is_empty()
    }

    fn route(&self, post: &SwarmPost, members: usize) -> bool {
        if self.hidden.contains(&post.sender)
            || self.from.as_ref().is_some_and(|id| id != &post.sender)
        {
            return false;
        }
        match &self.to {
            Recipient::Any => true,
            Recipient::Public => post.recipients.is_empty(),
            Recipient::Everyone => everyone(post, members),
            Recipient::Member(id) => post.recipients.contains(id),
        }
    }
}

fn everyone(post: &SwarmPost, members: usize) -> bool {
    !post.recipients.is_empty() && post.recipients.len() + 1 == members
}

#[derive(Debug, Clone, Default)]
struct Index {
    range: Option<(u64, u64)>,
    names: Vec<(String, String)>,
    counts: HashMap<String, usize>,
    visible: Vec<u64>,
}

impl Index {
    // Posts are immutable. Scan only the newly loaded prefix/suffix and keep
    // sequence numbers rather than vector offsets across history prepends.
    fn sync(&mut self, board: &SwarmBoard, filters: &Filters, reset: bool) {
        let names: Vec<_> = board
            .state
            .members
            .iter()
            .map(|m| (m.name.clone(), member_name(board, &m.name)))
            .collect();
        let Some((first, last)) = board.posts.first().zip(board.posts.last()) else {
            *self = Self {
                names,
                ..Self::default()
            };
            return;
        };
        let bounds = (first.seq, last.seq);
        let keep = !reset
            && names == self.names
            && self
                .range
                .is_some_and(|(lo, hi)| first.seq <= lo && hi <= last.seq);
        if keep && self.range == Some(bounds) {
            return;
        }
        let (prefix, suffix) = if keep {
            let (lo, hi) = self.range.unwrap();
            ((lo - first.seq) as usize, (hi - first.seq + 1) as usize)
        } else {
            self.counts.clear();
            self.visible.clear();
            (0, 0)
        };
        self.range = Some(bounds);
        self.names = names;
        let needle = filters.search.text.trim().to_lowercase();
        let fold_case = needle.chars().any(char::is_lowercase);
        let matches = |value: &str| {
            value.contains(&needle) || (fold_case && value.to_lowercase().contains(&needle))
        };
        let senders: HashSet<_> = self
            .names
            .iter()
            .filter(|(_, name)| !needle.is_empty() && matches(&format!("@{name}")))
            .map(|(id, _)| id.as_str())
            .collect();
        let mut scan = |p: &SwarmPost| {
            if let Some(count) = self.counts.get_mut(&p.sender) {
                *count += 1;
            } else {
                self.counts.insert(p.sender.clone(), 1);
            }
            (filters.route(p, board.state.members.len())
                && (needle.is_empty()
                    || senders.contains(p.sender.as_str())
                    || matches(&post::visible_text(p))))
            .then_some(p.seq)
        };
        if prefix != 0 {
            let old_len = self.visible.len();
            self.visible
                .extend(board.posts[..prefix].iter().filter_map(&mut scan));
            self.visible.rotate_left(old_len);
        }
        self.visible
            .extend(board.posts[suffix..].iter().filter_map(scan));
    }
}

#[derive(Debug, Clone, Copy)]
enum Seek {
    Earlier(u64),
    Reveal(u64),
}

#[derive(Debug, Default, Clone)]
pub(super) struct State {
    filters: Filters,
    show_filters: bool,
    menu: Option<Field>,
    paused: bool,
    detached: bool,
    far: bool,
    index: Index,
    end: Option<u64>,
    seek: Option<Seek>,
    jump: Option<u64>,
    focus: Option<u64>,
    unread_after: Option<u64>,
    long: HashSet<u64>,
    expanded: HashSet<u64>,
}

impl State {
    fn window(&self) -> Range<usize> {
        let seqs = &self.index.visible;
        let end = self
            .end
            .map_or(seqs.len(), |end| seqs.partition_point(|&s| s <= end));
        end.saturating_sub(PAGE)..end
    }

    fn latest(&mut self) {
        self.end = None;
        self.seek = None;
        self.jump = None;
        self.focus = None;
        self.detached = false;
        self.far = false;
        if !self.filters.active() {
            self.unread_after = None;
        }
    }

    fn locate(&mut self, more: bool) {
        let seqs = &self.index.visible;
        let (end, target) = match self.seek {
            Some(Seek::Earlier(anchor)) => {
                let pos = seqs.partition_point(|&s| s < anchor);
                if pos == 0 && more {
                    return;
                }
                (pos + 1, anchor)
            }
            Some(Seek::Reveal(seq)) => {
                let Ok(pos) = seqs.binary_search(&seq) else {
                    if !more {
                        self.seek = None;
                    }
                    return;
                };
                self.focus = Some(seq);
                (pos + PAGE / 2, seq)
            }
            None => return,
        };
        self.end = (end < seqs.len()).then(|| seqs[end - 1]);
        self.seek = None;
        self.jump = Some(target);
        self.detached = true;
    }
}

pub(super) fn ingest(ui: &mut SwarmUi) {
    let Some(board) = ui.board.as_deref() else {
        return;
    };
    let feed = &mut ui.feed;
    let held = feed.detached || feed.paused || feed.end.is_some();
    let previous = held
        .then(|| feed.index.visible.get(feed.window().start).copied())
        .flatten();
    if let Some((_, head)) = feed.index.range
        && board.state.head_seq > head
    {
        if ui.tab != Tab::Posts
            || feed.detached
            || feed.paused
            || feed.end.is_some()
            || feed.filters.active()
        {
            feed.unread_after.get_or_insert(head);
        }
    }
    feed.index.sync(board, &feed.filters, false);
    if let Some(anchor) = previous {
        let first = feed.index.visible.partition_point(|&seq| seq < anchor);
        if first == 0
            && feed.index.visible.first().is_some_and(|&seq| seq > anchor)
            && missing(board)
        {
            feed.seek.get_or_insert(Seek::Reveal(anchor));
            feed.end = None;
        } else if feed.end.is_none() && first + PAGE < feed.index.visible.len() {
            feed.end = Some(feed.index.visible[first + PAGE - 1]);
        }
    }
    feed.locate(missing(board));
}

fn missing(board: &SwarmBoard) -> bool {
    board.next_before.is_some() && board.posts.len() < SWARM_MAX_POSTS
}

pub(super) fn wants_history(ui: &SwarmUi) -> bool {
    let feed = &ui.feed;
    ui.tab == Tab::Posts
        && ui.board.as_deref().is_some_and(missing)
        && (feed.seek.is_some()
            || !feed.filters.search.text.trim().is_empty()
            || (feed.filters.constrained() && feed.index.visible.is_empty()))
}

fn current(root: &Root, scope: Scope) -> bool {
    Scope::current(root) == scope && get(root).tab == Tab::Posts && current_board(root).is_some()
}

pub(super) fn open(root: &mut Root, tx: &mut Tx, seq: u64) {
    let ui = edit(root);
    let Some(board) = ui.board.as_deref() else {
        return;
    };
    if seq == 0 || seq > board.state.head_seq {
        return;
    }
    let feed = &mut ui.feed;
    feed.menu = None;
    feed.show_filters = false;
    feed.filters = Filters::default();
    feed.index.sync(board, &feed.filters, true);
    feed.focus = None;
    feed.jump = None;
    feed.seek = Some(Seek::Reveal(seq));
    feed.locate(missing(board));
    tx.release_stick_bottom(SCROLL);
    tx.request_poll();
}

fn refilter(root: &mut Root, tx: &mut Tx) {
    let ui = edit(root);
    let Some(board) = ui.board.as_deref() else {
        return;
    };
    let feed = &mut ui.feed;
    feed.menu = None;
    feed.latest();
    feed.index.sync(board, &feed.filters, true);
    tx.scroll_to_bottom_instant(SCROLL);
    tx.request_poll();
}

fn latest(root: &mut Root, tx: &mut Tx) {
    edit(root).feed.latest();
    tx.scroll_to_bottom_instant(SCROLL);
}

fn navigate(root: &mut Root, tx: &mut Tx, older: bool, anchor: u64) {
    let ui = edit(root);
    let Some(board) = ui.board.as_deref() else {
        return;
    };
    let feed = &mut ui.feed;
    let seqs = &feed.index.visible;
    let Ok(index) = seqs.binary_search(&anchor) else {
        return;
    };
    feed.focus = None;
    if older {
        feed.seek = Some(Seek::Earlier(anchor));
        feed.locate(missing(board));
        tx.request_poll();
    } else {
        let end = (index + PAGE).min(seqs.len());
        feed.end = (end < seqs.len()).then(|| seqs[end - 1]);
        feed.detached = true;
        feed.jump = Some(anchor);
    }
    tx.release_stick_bottom(SCROLL);
}

fn message_key(seq: u64) -> String {
    format!("swarm-message-{seq}")
}

#[derive(Clone)]
struct Rows {
    seqs: Arc<[u64]>,
    earlier: bool,
    newer: bool,
    divider: Option<u64>,
}

impl Rows {
    fn at(&self, i: usize) -> Option<u64> {
        self.seqs
            .get(i.checked_sub(usize::from(self.earlier))?)
            .copied()
    }

    fn key(&self, i: usize) -> Cow<'static, str> {
        match self.at(i) {
            Some(seq) => Cow::Owned(message_key(seq)),
            None if i == 0 => Cow::Borrowed("swarm-previous-row"),
            None => Cow::Borrowed("swarm-next-row"),
        }
    }

    fn build(&self, root: &Root, i: usize, width: f32, scope: Scope) -> El {
        let Some(board) = current_board(root) else {
            return el();
        };
        if let Some(seq) = self.at(i) {
            let Ok(index) = board.posts.binary_search_by_key(&seq, |p| p.seq) else {
                return el();
            };
            return post::view(
                root,
                board,
                &board.posts[index],
                width,
                self.divider == Some(seq),
            );
        }
        let older = i == 0;
        let ui = get(root);
        let anchor = if older {
            self.seqs[0]
        } else {
            self.seqs[self.seqs.len() - 1]
        };
        let waiting = older && ui.feed.seek.is_some() && !ui.failed;
        let needs_network = older && ui.feed.index.visible.first() == Some(&anchor);
        let label = if waiting {
            "正在加载更早消息…"
        } else if older {
            "查看更早消息"
        } else {
            "查看较新消息"
        };
        row().w_full().center().py(tokens::S1).child(
            widgets::button_tx(label, widgets::Tone::Ghost, move |root, tx| {
                if current(root, scope) {
                    navigate(root, tx, older, anchor);
                }
            })
            .key(if older { "swarm-older" } else { "swarm-newer" })
            .disabled(waiting || (needs_network && (!online(root) || !supported(root)))),
        )
    }
}

fn stream(root: &Root, board: &SwarmBoard, width: f32, scope: Scope) -> El {
    let ui = get(root);
    let feed = &ui.feed;
    let window = feed.window();
    if window.is_empty() {
        let label = if ui.failed && wants_history(ui) {
            "更早消息加载失败，请刷新重试"
        } else if wants_history(ui) && online(root) && supported(root) {
            "正在查找更早的消息…"
        } else if feed.filters.active() {
            if missing(board) {
                "已加载的消息中没有匹配项"
            } else {
                "没有符合条件的消息"
            }
        } else {
            "还没有团队消息"
        };
        return col()
            .key("swarm-feed-empty")
            .min_h(0.0)
            .grow(1.0)
            .center()
            .child(widgets::caption(label).role("status").wrap_anywhere());
    }
    let all = &feed.index.visible;
    let rows = Rows {
        seqs: Arc::from(&all[window.clone()]),
        earlier: window.start > 0 || missing(board),
        newer: window.end < all.len(),
        divider: feed
            .unread_after
            .and_then(|s| all.get(all.partition_point(|&seq| seq <= s)))
            .copied(),
    };
    let count = rows.seqs.len() + usize::from(rows.earlier) + usize::from(rows.newer);
    let keys = rows.clone();
    let prefs = tokens::display_preferences();
    let revision = (&*rows.seqs, rows.earlier, rows.newer);
    let list = col()
        .key("swarm-feed-list")
        .w_full()
        .min_w(0.0)
        .role("log")
        .label("团队消息")
        .growth(GrowthSpec::default())
        .whole_rows()
        .virtual_rows_version(revision)
        .virtual_rows(
            count,
            104.0,
            move |_: &Root, i| keys.key(i),
            move |root: &Root, i| {
                tokens::with_display_preferences(prefs, || rows.build(root, i, width, scope))
            },
        )
        .virtual_overscan(0.75, 0.4);
    col()
        .key(SCROLL)
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: !feed.paused && feed.end.is_none(),
        })
        .on_at_bottom_if(move |root: &mut Root, at_bottom| {
            if !current(root, scope) {
                return false;
            }
            let feed = &mut edit(root).feed;
            let returned = feed.detached && at_bottom;
            feed.detached = !at_bottom;
            if returned && feed.end.is_none() && !feed.filters.active() && feed.jump.is_none() {
                return feed.unread_after.take().is_some();
            }
            false
        })
        .on_scroll_tail_gap_if(80.0, move |root: &mut Root, far| {
            if !current(root, scope) {
                return false;
            }
            let feed = &mut edit(root).feed;
            let changed = feed.far != far;
            feed.far = far;
            changed
        })
        .child(list)
}

pub(super) fn view(root: &Root, board: &SwarmBoard, width: f32) -> El {
    let ui = get(root);
    let feed = &ui.feed;
    let scope = Scope::current(root);
    let mut pane = col()
        .key("swarm-feed-pane")
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .child(toolbar::view(root, width, scope))
        .child(stream(root, board, width, scope));
    if let Some(target) = feed.jump {
        pane = pane.child(
            el().key(format!("swarm-locate-{target}"))
                .size(0.0, 0.0)
                .on_mount(move |root: &mut Root, tx| {
                    if current(root, scope) && get(root).feed.jump == Some(target) {
                        edit(root).feed.jump = None;
                        tx.release_stick_bottom(SCROLL);
                        tx.scroll_key_to(message_key(target), tokens::S2);
                    }
                }),
        );
    }
    pane
}
