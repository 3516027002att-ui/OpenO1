//! The HTTP history and the live stream have different sequence domains.
//! Keep exactly one durable page plus the independent live tail. A new live
//! event invalidates the newest page; it is never spliced into a saved page.
use crate::app::work::CommandEvent;
use crate::app::{ConnPhase, RightTab, Screen, UiHint};
use crate::ui::{Root, adapter, icons, tokens, widgets};
use openo1_protocol::WorkCommandPage;
use rune::{El, Tx, el, row};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Eq, PartialEq)]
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

#[derive(Default)]
pub(in crate::ui::editor::terminal) struct History {
    scope: Option<Scope>,
    page: Option<WorkCommandPage>,
    // Each step contains the exclusive upper bound of the older page.
    // The newest page has no bound. We retain one integer per visited page.
    bounds: Vec<u64>,
    pending: bool,
    issue: Option<&'static str>,
    observed: Option<u64>,
    requested: Option<Navigation>,
    next_auto: Option<Instant>,
    detached: bool,
    jump: Option<Navigation>,
}

#[derive(Clone, Copy)]
enum Navigation {
    Older,
    Newer,
    Latest,
    Refresh,
}

fn current(root: &Root) -> &History {
    &root.ui.editor.terminal.commands
}

fn get_mut(root: &mut Root) -> &mut History {
    &mut root.ui.editor.terminal.commands
}

fn page(root: &Root) -> Option<&WorkCommandPage> {
    let state = current(root);
    let page = state.page.as_ref()?;
    (state.scope == Some(Scope::current(root))
        && root.app.works.selected.as_ref() == Some(&page.work_id))
    .then_some(page)
}

fn latest_signal(root: &Root) -> Option<u64> {
    root.app.works.command_events.events.back().map(|e| e.seq)
}

fn supports(root: &Root) -> bool {
    root.app
        .health
        .as_ref()
        .is_some_and(|h| h.work_command_history)
}

fn online(root: &Root) -> bool {
    root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && !root.app.conn.epoch_changed()
        && root.app.client().is_some()
}

pub(super) fn at_head(root: &Root) -> bool {
    current(root).bounds.is_empty()
}

pub(super) fn on_bottom(root: &mut Root, at_bottom: bool) -> bool {
    let history = get_mut(root);
    let changed = history.detached == at_bottom;
    history.detached = !at_bottom;
    changed
}

fn selecting(root: &Root) -> bool {
    root.ui
        .pending_quote
        .as_ref()
        .is_some_and(|q| q.node_id == "terminal:agent")
}

pub(in crate::ui::editor::terminal) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let scope = Scope::current(root);
    let reset = current(root).scope.is_some_and(|s| s != scope);
    if reset {
        *get_mut(root) = History::default();
    }
    if root.app.nav.screen != Screen::Work
        || root.app.nav.right_tab != RightTab::Editor
        || root.app.prefs.right_collapsed
        || root.ui.editor.terminal_source() != Some("terminal:agent")
        || !online(root)
        || !supports(root)
        || current(root).pending
        || root.app.is_preview()
    {
        return reset;
    }
    if let Some(jump) = get_mut(root).jump.take() {
        match jump {
            Navigation::Older | Navigation::Newer => tx.scroll_to_instant(super::LOG, 0.0, 0.0),
            Navigation::Latest => tx.scroll_to_bottom_instant(super::LOG),
            Navigation::Refresh => {}
        }
    }
    let Some(work) = root.app.selected_work() else {
        return reset;
    };
    let signal = latest_signal(root);
    let history = current(root);
    let automatic = history.requested.is_none();
    if automatic && selecting(root) {
        return reset;
    }
    let nav = match history.requested {
        Some(nav) => nav,
        None if history.issue.is_some() => return reset,
        None if history.page.is_none() => Navigation::Latest,
        None if history.bounds.is_empty() && signal != history.observed => {
            // Coalesce rapid native tool calls and hold the displayed text
            // still until the user has acted on, or dismissed, a selection.
            if history.detached {
                return reset;
            }
            if let Some(wait) = history
                .next_auto
                .and_then(|d| d.checked_duration_since(Instant::now()))
            {
                tx.wake_after(wait);
                return reset;
            }
            Navigation::Latest
        }
        _ => return reset,
    };
    let before = match nav {
        Navigation::Older => history.page.as_ref().and_then(|p| p.next_before),
        Navigation::Newer => history.bounds.iter().rev().nth(1).copied(),
        Navigation::Latest => None,
        Navigation::Refresh => history.bounds.last().copied(),
    };
    let work_id = work.id.clone();
    let read_id = work_id.clone();
    let client = root.app.client().unwrap().clone();
    let h = get_mut(root);
    h.scope = Some(scope);
    h.pending = true;
    h.issue = None;
    h.requested = None;
    h.next_auto = Some(Instant::now() + Duration::from_millis(220));
    adapter::root_job(
        root,
        client,
        move |client| crate::features::works::commands(client, &read_id, before),
        move |root, result| {
            if Scope::current(root) != scope
                || root.app.works.selected.as_ref() != Some(&work_id)
                || current(root).scope != Some(scope)
            {
                return UiHint::None;
            }
            get_mut(root).pending = false;
            // The selection or scroll may have started while the read was in flight.
            if automatic
                && (selecting(root) || (current(root).page.is_some() && current(root).detached))
            {
                return UiHint::None;
            }
            let h = get_mut(root);
            match result {
                Ok(data) => {
                    match nav {
                        Navigation::Older => {
                            if let Some(bound) = before {
                                h.bounds.push(bound);
                            }
                        }
                        Navigation::Newer => {
                            h.bounds.pop();
                        }
                        Navigation::Latest => h.bounds.clear(),
                        Navigation::Refresh => {}
                    }
                    if !automatic || h.page.is_none() {
                        h.jump = Some(nav);
                    }
                    h.page = Some(data);
                    h.observed = signal;
                    h.issue = None;
                }
                Err(_) => h.issue = Some("读取命令历史失败，请重试。"),
            }
            UiHint::None
        },
    );
    true
}

fn request(root: &mut Root, tx: &mut Tx, nav: Navigation) {
    if !current(root).pending {
        get_mut(root).requested = Some(nav);
        tx.clear_text_selection();
        root.ui.pending_quote = None;
        tx.request_poll();
    }
}

pub(super) fn controls(root: &Root) -> El {
    let state = current(root);
    let tail = &root.app.works.command_events;
    if !supports(root) {
        return widgets::caption(if !online(root) {
            "离线"
        } else if tail.clipped {
            "仅显示最近收到的命令，更新本机服务可查看历史。"
        } else {
            "本次打开期间收到的命令，更新本机服务可查看历史。"
        })
        .wrap();
    }
    let disabled = state.pending || !online(root);
    let older = !state.bounds.is_empty();
    let behind = older || state.detached;
    let mut controls = row()
        .key("terminal-history-nav")
        .w_full()
        .gap(3.0)
        .items_center();
    let hint = match state.issue {
        Some(msg) => msg,
        None if state.pending && state.page.is_none() => "正在读取命令…",
        None if !online(root) => "离线",
        None if behind && latest_signal(root) != state.observed => "有新记录",
        None if older => "历史记录",
        None => "命令与输出预览",
    };
    controls = controls
        .child(
            widgets::caption(hint)
                .min_w(0.0)
                .truncate()
                .color(if state.issue.is_some() {
                    tokens::tokens().error
                } else {
                    tokens::tokens().text_secondary
                }),
        )
        .child(el().grow(1.0));
    if behind || page(root).is_some_and(|p| p.next_before.is_some()) {
        for (label, key, nav, available) in [
            (
                "更早",
                "terminal-older",
                Navigation::Older,
                page(root).is_some_and(|p| p.next_before.is_some()),
            ),
            ("较新", "terminal-newer", Navigation::Newer, older),
            ("最新", "terminal-latest", Navigation::Latest, behind),
        ] {
            controls = controls.child(
                widgets::button_tx(label, widgets::Tone::Ghost, move |root, tx| {
                    request(root, tx, nav)
                })
                .key(key)
                .px(6.0)
                .disabled(disabled || !available),
            );
        }
    }
    controls.child(
        icons::control("refresh-cw", "重新读取命令记录", !disabled)
            .key("terminal-refresh")
            .on_press(|r: &mut Root, tx: &mut Tx| request(r, tx, Navigation::Refresh)),
    )
}

pub(super) fn count(root: &Root) -> (bool, usize) {
    if let Some(page) = page(root) {
        (true, page.events.len())
    } else {
        (false, root.app.works.command_events.events.len())
    }
}

pub(super) fn row_at(root: &Root, i: usize) -> Option<&CommandEvent> {
    if let Some(page) = page(root) {
        page.events.get(i)
    } else {
        root.app.works.command_events.events.get(i)
    }
}

pub(super) fn can_show_empty(root: &Root) -> bool {
    let h = current(root);
    online(root) && h.issue.is_none() && (!supports(root) || page(root).is_some())
}
