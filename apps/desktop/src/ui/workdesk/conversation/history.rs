//! Read a single page of committed events. The SSE cursor is used solely
//! for invalidation. No event is inserted into a page using a stream seq.
use super::{Root, WorkRecord};
use crate::api::dto::{WorkHistoryEvent, WorkHistoryPage, WorkInjectionRecord};
use crate::app::UiHint;
use crate::ui::{adapter, icons, tokens, widgets, workdesk};
use rune::{El, Tx, el, row};
use std::collections::HashSet;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Scope {
    daemon: u64,
    stream: u64,
    resync: u64,
    selection: u64,
}

impl Scope {
    fn current(root: &Root) -> Self {
        let app = &root.app;
        Self {
            daemon: app.conn.daemon_generation,
            stream: app.conn.stream_generation,
            resync: app.conn.resync_generation,
            selection: app.works.selection_generation(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Move {
    Older,
    Newer,
    Latest,
    Refresh,
}

#[derive(Default, Clone, Debug)]
pub(in crate::ui::workdesk) struct History {
    scope: Option<Scope>,
    page: Option<WorkHistoryPage>,
    // Earlier pages cost a single cursor each and are re-read on demand.
    bounds: Vec<u64>,
    pending: bool,
    failed: bool,
    observed: Option<(u64, u64)>,
    next_read: Option<Instant>,
    requested: Option<Move>,
    jump: Option<Move>,
    pub(super) detached: bool,
    expanded: HashSet<u64>,
    injections: Vec<WorkInjectionRecord>,
    expanded_injections: HashSet<String>,
}

fn get(root: &Root) -> &History {
    &root.ui.workspace.history
}

fn edit(root: &mut Root) -> &mut History {
    &mut root.ui.workspace.history
}

pub(super) fn supported(root: &Root) -> bool {
    root.app.health.as_ref().is_some_and(|h| h.work_history)
}

fn current(root: &Root) -> Option<&History> {
    let h = get(root);
    (h.scope == Some(Scope::current(root))
        && h.page
            .as_ref()
            .is_some_and(|p| Some(&p.work_id) == root.app.works.selected.as_ref()))
    .then_some(h)
}

pub(super) fn events(root: &Root) -> &[WorkHistoryEvent] {
    current(root)
        .and_then(|h| h.page.as_ref())
        .map_or(&[], |p| p.events.as_slice())
}

pub(super) fn injections(root: &Root) -> &[WorkInjectionRecord] {
    current(root).map_or(&[], |h| h.injections.as_slice())
}

pub(super) fn injection_expanded(root: &Root, id: &str) -> bool {
    current(root).is_some_and(|h| h.expanded_injections.contains(id))
}

pub(super) fn toggle_injection(root: &mut Root, generation: u64, id: String) {
    if generation != root.app.works.selection_generation()
        || !injections(root).iter().any(|item| item.id == id)
    {
        return;
    }
    let set = &mut edit(root).expanded_injections;
    if !set.remove(&id) {
        set.insert(id);
    }
}

pub(super) fn latest(root: &Root) -> bool {
    current(root).is_none_or(|h| h.bounds.is_empty())
}

pub(super) fn earliest(root: &Root) -> bool {
    current(root)
        .and_then(|h| h.page.as_ref())
        .is_none_or(|p| p.next_before.is_none())
}

pub(super) fn detached(root: &Root) -> bool {
    current(root).is_some_and(|h| h.detached)
}

pub(super) fn set_detached(root: &mut Root, generation: u64, away: bool) -> bool {
    if root.app.works.selection_generation() != generation || get(root).detached == away {
        return false;
    }
    edit(root).detached = away;
    true
}

pub(super) fn observed_signal(root: &Root) -> Option<u64> {
    current(root).and_then(|h| h.observed.map(|(sig, _)| sig))
}

pub(super) fn expanded(root: &Root, seq: u64) -> bool {
    current(root).is_some_and(|h| h.expanded.contains(&seq))
}

pub(super) fn toggle(root: &mut Root, generation: u64, seq: u64) {
    if generation != root.app.works.selection_generation()
        || !events(root).iter().any(|e| e.seq == seq)
    {
        return;
    }
    let set = &mut edit(root).expanded;
    if !set.remove(&seq) {
        set.insert(seq);
    }
}

fn signal(root: &Root, work: &WorkRecord) -> (u64, u64) {
    (root.app.works.transcript.signal, work.updated_at_ms)
}

pub(super) fn selecting(root: &Root) -> bool {
    root.ui
        .pending_quote
        .as_ref()
        .is_some_and(|q| q.work.is_some())
}

pub(in crate::ui) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let mut changed = crate::ui::editor::poll_work_commands(root, tx);
    let scope = Scope::current(root);
    let reset = get(root).scope.is_some_and(|s| s != scope);
    if reset {
        *edit(root) = History::default();
        changed = true;
    }
    if root.app.selected_work().is_some_and(|w| {
        matches!(w.status, crate::api::dto::WorkStatus::Running | crate::api::dto::WorkStatus::Queued)
    }) || !root.app.works.active_tools.is_empty()
    {
        tx.wake_after(Duration::from_secs(1));
    }
    if !workdesk::work_conversation_visible(root)
        || !workdesk::online(root)
        || !supported(root)
        || get(root).pending
    {
        return changed;
    }
    if let Some(jump) = edit(root).jump.take() {
        let target = super::scroll_key(root);
        match jump {
            Move::Older | Move::Newer => tx.scroll_to_instant(target, 0.0, 0.0),
            Move::Latest => tx.scroll_to_bottom_instant(target),
            Move::Refresh => {}
        }
    }
    let Some(work) = root.app.selected_work() else {
        return reset;
    };
    let token = signal(root, work);
    let h = get(root);
    let automatic = h.requested.is_none();
    let nav = match h.requested {
        Some(nav) => nav,
        None if h.failed || selecting(root) => return reset,
        None if h.page.is_none() => Move::Latest,
        None if !h.detached && h.bounds.is_empty() && h.observed != Some(token) => {
            if let Some(wait) = h
                .next_read
                .and_then(|d| d.checked_duration_since(Instant::now()))
            {
                tx.wake_after(wait);
                return reset;
            }
            Move::Latest
        }
        _ => return reset,
    };
    let before = match nav {
        Move::Older => h.page.as_ref().and_then(|p| p.next_before),
        Move::Newer => h.bounds.iter().rev().nth(1).copied(),
        Move::Latest => None,
        Move::Refresh => h.bounds.last().copied(),
    };
    let id = work.id.clone();
    let read_id = id.clone();
    let Some(client) = root.app.client().cloned() else {
        return reset;
    };
    let h = edit(root);
    h.pending = true;
    h.scope = Some(scope);
    h.failed = false;
    h.requested = None;
    h.next_read = Some(Instant::now() + Duration::from_millis(280));
    adapter::root_job(
        root,
        client,
        move |c| {
            let page = crate::features::works::history(c, &read_id, before)?;
            let injections = if before.is_none() {
                crate::features::works::injections(c, &read_id).ok()
            } else {
                None
            };
            Ok((page, injections))
        },
        move |root, result| {
            if Scope::current(root) != scope || get(root).scope != Some(scope) {
                return UiHint::None;
            }
            edit(root).pending = false;
            if !root.app.selected_work().is_some_and(|w| w.id == id)
                || (automatic
                    && (selecting(root) || (get(root).detached && get(root).page.is_some())))
            {
                return UiHint::None;
            }
            let h = edit(root);
            let Ok((page, injections)) = result else {
                h.failed = true;
                return UiHint::Instant;
            };
            match nav {
                Move::Older => h.bounds.extend(before),
                Move::Newer => {
                    h.bounds.pop();
                }
                Move::Latest => h.bounds.clear(),
                Move::Refresh => {}
            }
            if !automatic || h.page.is_none() {
                h.jump = Some(nav);
                h.detached = !h.bounds.is_empty();
            }
            if let Some(list) = injections {
                h.expanded_injections
                    .retain(|iid| list.iter().any(|item| &item.id == iid));
                h.injections = list;
            }
            h.expanded
                .retain(|seq| page.events.binary_search_by_key(seq, |e| e.seq).is_ok());
            h.page = Some(page);
            h.observed = Some(token);
            UiHint::Instant
        },
    );
    true
}

fn request(root: &mut Root, tx: &mut Tx, generation: u64, nav: Move) {
    if get(root).pending || generation != root.app.works.selection_generation() {
        return;
    }
    tx.clear_text_selection();
    root.ui.pending_quote = None;
    edit(root).requested = Some(nav);
    tx.request_poll();
}

pub(super) fn pager(root: &Root) -> Option<El> {
    let h = get(root);
    if !supported(root) || (!h.failed && earliest(root) && latest(root)) {
        return None;
    }
    let disabled = h.pending || !workdesk::online(root);
    let generation = root.app.works.selection_generation();
    let mut bar = row()
        .key("work-pages")
        .w_full()
        .gap(5.0)
        .items_center()
        .flex_wrap();
    if h.failed {
        bar = bar
            .child(widgets::caption("读取记录失败").color(tokens::tokens().error))
            .child(
                icons::control("refresh-cw", "重试读取记录", !disabled).on_press(
                    move |r: &mut Root, tx: &mut Tx| request(r, tx, generation, Move::Refresh),
                ),
            );
    }
    bar = bar.child(el().grow(1.0));
    for (label, nav, enabled) in [
        ("更早的记录", Move::Older, !earliest(root)),
        ("较新的记录", Move::Newer, !latest(root)),
    ] {
        if enabled {
            bar = bar.child(
                widgets::button_tx(label, widgets::Tone::Ghost, move |r, tx| {
                    request(r, tx, generation, nav)
                })
                .disabled(disabled),
            );
        }
    }
    Some(bar)
}

pub(super) fn return_to_end(root: &Root) -> El {
    let generation = root.app.works.selection_generation();
    let dirty = root
        .app
        .selected_work()
        .is_some_and(|w| get(root).observed != Some(signal(root, w)));
    let reload = supported(root) && (dirty || !latest(root)) && workdesk::online(root);
    widgets::button_tx(
        if dirty && reload {
            "查看最新进展"
        } else {
            "回到底部"
        },
        widgets::Tone::Secondary,
        move |root, tx| {
            if generation != root.app.works.selection_generation() {
                return;
            }
            if reload {
                request(root, tx, generation, Move::Latest);
            } else {
                let target = super::scroll_key(root);
                edit(root).detached = false;
                tx.scroll_to_bottom_instant(target);
            }
        },
    )
    .key("work-return-to-end")
    .disabled((get(root).pending && reload) || (!latest(root) && !reload))
}
