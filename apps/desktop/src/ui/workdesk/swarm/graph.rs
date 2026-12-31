mod controls;
mod diagram;
mod layout;
mod replay;
#[cfg(test)]
mod tests;

use super::members::Entry;
use super::{
    Root, Scope, SwarmUi, Tab, current_board, display_name, edit, get, kind, member_note, online,
    open_member, reveal_post, status, supported,
};
use crate::ui::{icons, tokens, widgets};
use openo1_protocol::{SwarmBoard, SwarmMemberStatus as Status, SwarmRole};
use replay::{Player, Snapshot};
use rune::{El, Key, ScrollSpec, Tx, col, row, text};

const REPLAY_WAKE: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"swarmmap"));

const SCROLL: &str = "swarm-graph-scroll";
const MAP: &str = "swarm-graph-map";
const DETAILS: &str = "swarm-graph-detail";

#[derive(Default, Clone, Debug)]
pub(super) struct State {
    player: Player,
    network: bool,
    selected: Option<String>,
    zoom: u8,
    hide_inactive: bool,
}

pub(super) fn pause(ui: &mut SwarmUi) {
    ui.graph.player.pause();
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let ui = edit(root);
    let Some(board) = ui.board.as_deref() else {
        pause(ui);
        return false;
    };
    let (changed, wake) = ui.graph.player.tick(board, tx.clock());
    if let Some(due) = wake {
        tx.wake_at_key(REPLAY_WAKE, due);
    }
    changed
}

fn active(root: &Root, scope: Scope) -> bool {
    scope == Scope::current(root) && get(root).tab == Tab::Graph && current_board(root).is_some()
}

struct Graph<'a> {
    scope: Scope,
    state: &'a State,
    board: &'a SwarmBoard,
    frame: Snapshot<'a>,
    selected: Option<usize>,
    entries: Vec<Entry<'a>>,
}

impl Graph<'_> {
    fn title(&self, i: usize) -> &str {
        let m = &self.entries[i];
        m.title.as_deref().unwrap_or(&m.name)
    }

    fn active_message(&self, i: usize) -> bool {
        let name = &self.board.state.members[i].name;
        self.frame
            .post
            .is_some_and(|p| &p.sender == name || p.recipients.contains(name))
    }

    fn member_state(&self, i: usize) -> (&'static str, rune::Color) {
        if !self.frame.replay {
            return status(self.board.state.members[i].status);
        }
        let t = tokens::tokens();
        let name = &self.board.state.members[i].name;
        match self.frame.post {
            Some(p) if &p.sender == name => ("发出消息", t.accent_text),
            Some(p) if p.recipients.contains(name) => ("被提及", t.accent_text),
            _ if self.frame.activity[i].posted => ("已发言", t.text_secondary),
            _ => ("已被提及", t.text_secondary),
        }
    }

    fn visible(&self, i: usize) -> bool {
        let a = &self.frame.activity[i];
        if self.frame.replay {
            return a.posted || a.received > 0;
        }
        !self.state.network || !self.state.hide_inactive || a.posted || a.received > 0 || a.sent > 0
    }

    fn label(&self, i: usize) -> String {
        let a = &self.frame.activity[i];
        let mut name = self.entries[i].name.clone();
        if self.title(i) != name {
            name = format!("{} · {name}", self.title(i))
        }
        format!(
            "{name} · {}，提及他人 {} 次，被提及 {} 次",
            self.member_state(i).0,
            a.sent,
            a.received
        )
    }
}

fn select(root: &mut Root, tx: &mut Tx, scope: Scope, id: &str) {
    if !active(root, scope) {
        return;
    }
    let state = &mut edit(root).graph;
    if state.selected.as_deref() == Some(id) {
        state.selected = None;
    } else {
        state.selected = Some(id.to_owned());
        state.player.pause();
        tx.cancel_wake(REPLAY_WAKE);
        tx.scroll_into_view_in(SCROLL, DETAILS);
    }
}

fn detail(graph: &Graph<'_>, i: usize) -> El {
    let scope = graph.scope;
    let entry = &graph.entries[i];
    let id = entry.member.name.clone();
    let t = tokens::tokens();
    let activity = &graph.frame.activity[i];
    let (label, color) = graph.member_state(i);
    let mut card = col()
        .key(DETAILS)
        .w_full()
        .min_w(0.0)
        .padding(tokens::S3)
        .gap(tokens::S1)
        .fill(t.card)
        .radius(tokens::RADIUS_LG)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(tokens::S2)
                .child(
                    text(graph.title(i))
                        .font(tokens::section())
                        .color(t.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(widgets::caption(label).color(color))
                .child(
                    icons::control("x", "取消选择", true)
                        .key("swarm-graph-close")
                        .on_press(move |r: &mut Root, tx: &mut Tx| {
                            if active(r, scope) {
                                edit(r).graph.selected = None;
                                tx.focus_when_shown(node_key(i), true);
                            }
                        }),
                ),
        );
    if entry.title.is_some() {
        card = card.child(widgets::caption(&entry.name).wrap_anywhere());
    }
    if !graph.frame.replay {
        for note in [entry.brief.as_deref(), entry.activity.as_deref()]
            .into_iter()
            .flatten()
        {
            card = card.child(
                text(note)
                    .font(tokens::body())
                    .color(t.text_secondary)
                    .wrap_anywhere()
                    .max_lines(3)
                    .help_when_truncated(note),
            );
        }
    }
    let counts = format!(
        "提及他人 {} 次 · 被提及 {} 次",
        activity.sent, activity.received
    );
    card = card.child(
        row()
            .w_full()
            .items_center()
            .flex_wrap()
            .gap(tokens::S1)
            .child(
                widgets::caption(&counts)
                    .font(tokens::tabular(tokens::caption()))
                    .grow(1.0),
            )
            .child(
                widgets::button_tx("查看成员", widgets::Tone::Secondary, move |r, tx| {
                    if active(r, scope) {
                        open_member(r, tx, &id);
                    }
                })
                .key("swarm-graph-open")
                .px(tokens::S2),
            ),
    );
    if graph.state.network {
        for edge in graph
            .frame
            .edges
            .iter()
            .filter(|e| e.from == i || e.to == i)
        {
            let (peer, dir) = if edge.from == i {
                (edge.to, "提及")
            } else {
                (edge.from, "收到来自")
            };
            let line = if edge.from == i {
                format!("{dir} {}  {} 次", graph.entries[peer].name, edge.count)
            } else {
                format!(
                    "{dir} {} 的提及  {} 次",
                    graph.entries[peer].name, edge.count
                )
            };
            let target = graph.board.state.members[peer].name.clone();
            card = card.child(
                row()
                    .key(format!("swarm-route-{}-{}", edge.from, edge.to))
                    .w_full()
                    .min_w(0.0)
                    .h(28.0)
                    .items_center()
                    .role("button")
                    .label(format!("{line}，查看该成员的往来"))
                    .focusable(true)
                    .radius(tokens::RADIUS_SM)
                    .hover(t.press_overlay)
                    .child(
                        text(&line)
                            .font(tokens::tabular(tokens::caption()))
                            .color(t.text_secondary)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .help_when_truncated(&line),
                    )
                    .child(icons::icon("chevron-right", 14.0, t.text_tertiary))
                    .on_press(move |r: &mut Root, tx: &mut Tx| select(r, tx, scope, &target)),
            );
        }
    }
    card
}

fn node_key(i: usize) -> String {
    format!("swarm-graph-node-{i}")
}

fn caption(root: &Root, graph: &Graph<'_>) -> Option<El> {
    let post = graph.frame.post?;
    let scope = graph.scope;
    let seq = post.seq;
    let t = tokens::tokens();
    let from = display_name(root, &post.sender);
    let recipient = match post.recipients.as_slice() {
        [] => "公开留言".to_owned(),
        [name] => display_name(root, name),
        recipients => format!("{} 位成员", recipients.len()),
    };
    let title = format!("{from} → {recipient} · {}", kind(post.kind));
    let time = crate::platform::time::format_local(post.ts_ms);
    let mut item = col()
        .key("swarm-graph-message")
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .role("button")
        .label(format!("{title}，{time}，在消息板中查看"))
        .focusable(true)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(tokens::S2)
                .child(
                    widgets::caption(&title)
                        .color(t.accent_text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&title),
                )
                .child(widgets::caption(&time).font(tokens::tabular(tokens::caption())))
                .child(icons::icon("chevron-right", 14.0, t.text_tertiary)),
        );
    if let Some(body) = member_note(&post.body) {
        let line = body.lines().next().unwrap_or_default();
        item = item.child(
            text(line)
                .font(tokens::body())
                .color(t.text)
                .w_full()
                .min_w(0.0)
                .truncate(),
        );
    }
    Some(item.on_press(move |r: &mut Root, tx: &mut Tx| {
        if active(r, scope) {
            reveal_post(r, tx, seq);
        }
    }))
}

pub(super) fn view(root: &Root, board: &SwarmBoard, width: f32) -> El {
    let scope = Scope::current(root);
    let state = &get(root).graph;
    let entries = board
        .state
        .members
        .iter()
        .map(|m| Entry::new(root, board, m))
        .collect();
    let mut graph = Graph {
        scope,
        state,
        board,
        entries,
        selected: None,
        frame: state.player.snapshot(board),
    };
    graph.selected = board
        .state
        .members
        .iter()
        .enumerate()
        .find(|(i, m)| graph.visible(*i) && state.selected.as_ref() == Some(&m.name))
        .map(|(i, _)| i);
    let mut body = col()
        .key(SCROLL)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .gap(tokens::S2)
        .py(tokens::S2);
    if board.state.members.is_empty() {
        body = body.child(widgets::caption("分工确定后将在这里显示团队关系。").wrap_anywhere());
    } else {
        body = diagram::render(body, &graph, width.max(160.0));
        if let Some(i) = graph.selected {
            body = body.child(detail(&graph, i));
        }
    }
    let mut panel = col()
        .key("swarm-graph-panel")
        .pt(tokens::S2)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .gap(tokens::S2)
        .child(controls::bar(root, board, scope));
    if let Some(caption) = caption(root, &graph) {
        panel = panel.child(caption);
    }
    panel.child(body).on_key(move |r: &mut Root, key, tx| {
        if !key.mods.is_empty() || !active(r, scope) {
            return false;
        }
        if tx.focused() == Some("swarm-graph-drawing")
            && current_board(r).is_some_and(|b| replay::complete(b) && b.posts.len() > 1)
        {
            let action = match &key.key {
                Key::Left => Some(replay::Action::Step(-1)),
                Key::Right => Some(replay::Action::Step(1)),
                Key::Text(key) if key == " " => Some(replay::Action::Toggle),
                _ => None,
            };
            if let Some(action) = action {
                controls::apply(r, tx, scope, action);
                return true;
            }
        }
        if key.key == Key::Escape
            && let Some(id) = edit(r).graph.selected.take()
        {
            if let Some(i) =
                current_board(r).and_then(|b| b.state.members.iter().position(|m| m.name == id))
            {
                tx.focus_when_shown(node_key(i), true);
            }
            return true;
        }
        false
    })
}
