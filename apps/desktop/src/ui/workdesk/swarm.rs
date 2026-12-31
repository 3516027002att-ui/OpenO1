//! The board is an independently paged projection. SSE only invalidates it.
mod avatar;
mod feed;
mod graph;
mod members;
mod overview;
mod panel;
#[cfg(all(test, debug_assertions))]
mod tests;
pub(in crate::ui) use panel::view;

use super::{Root, Scope, Tier, WorkStatus, adapter, online};
use crate::app::UiHint;
use crate::features::works;
use crate::ui::tokens;
use openo1_protocol::{SwarmBoard, SwarmMemberStatus, SwarmPhase, SwarmRole};
use openo1_protocol::{SwarmMemberStatus as Status, SwarmPostKind as Kind};
use rune::{Color, Tx};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Tab {
    #[default]
    Overview,
    Posts,
    Members,
    Graph,
}

#[derive(Default, Debug, Clone)]
pub(super) struct SwarmUi {
    scope: Option<Scope>,
    id: String,
    tab: Tab,
    board: Option<Arc<SwarmBoard>>,
    overview: overview::State,
    palette: avatar::Palette,
    members: members::State,
    graph: graph::State,
    feed: feed::State,
    pending: bool,
    retry: bool,
    stale: bool,
    failed: bool,
    next_read: Option<Instant>,
}

fn get(root: &Root) -> &SwarmUi {
    &root.ui.workspace.swarm
}

fn edit(root: &mut Root) -> &mut SwarmUi {
    &mut root.ui.workspace.swarm
}

impl SwarmUi {
    fn belongs(&self, scope: Scope, id: &str) -> bool {
        self.id == id && self.scope.is_some_and(|s| s.daemon == scope.daemon)
    }

    fn bind(&mut self, scope: Scope, id: &str) -> bool {
        if !self.belongs(scope, id) {
            *self = Self {
                scope: Some(scope),
                id: id.to_owned(),
                ..Self::default()
            };
        } else if self.scope != Some(scope) {
            self.scope = Some(scope);
            self.pending = false;
            self.retry = false;
            self.failed = false;
            self.next_read = None;
            self.stale = true;
        } else {
            return false;
        }
        true
    }

    fn revision(&self) -> u64 {
        self.board.as_ref().map_or(0, |b| b.state.revision)
    }

    fn accept(
        &mut self,
        scope: Scope,
        id: &str,
        before: Option<u64>,
        min_revision: u64,
        board: Option<SwarmBoard>,
    ) -> UiHint {
        if self.scope != Some(scope) || self.id != id || !self.pending {
            return UiHint::None;
        }
        self.pending = false;
        let Some(page) = board.filter(|b| {
            b.state.work_id == self.id
                && b.state.revision >= min_revision.max(self.revision())
                && self.board.as_ref().is_none_or(|old| {
                    b.state.head_seq >= old.state.head_seq
                        && (b.state.revision != old.state.revision
                            || b.state.head_seq == old.state.head_seq)
                })
        }) else {
            self.failed = true;
            return UiHint::Instant;
        };
        self.failed = false;
        if let Some(before) = before {
            // Older rows and the state snapshot may have been read after another
            // append. Keep the last complete tail until its replacement arrives.
            let Some(current) = self
                .board
                .as_mut()
                .filter(|b| b.next_before == Some(before))
            else {
                return UiHint::None;
            };
            if page.posts.last().map(|p| p.seq + 1) != Some(before) {
                self.failed = true;
                return UiHint::Instant;
            }
            let current = Arc::make_mut(current);
            self.stale |= page.state.revision > current.state.revision;
            let mut posts = page.posts;
            posts.append(&mut current.posts);
            current.posts = posts;
            current.next_before = page.next_before;
        } else {
            self.stale = false;
            if let Some(current) = self.board.as_mut().filter(|b| {
                !b.posts.is_empty()
                    && page.posts.first().is_some_and(|post| {
                        post.seq >= b.posts[0].seq && post.seq <= b.state.head_seq + 1
                    })
            }) {
                let current = Arc::make_mut(current);
                let head = current.state.head_seq;
                current
                    .posts
                    .extend(page.posts.into_iter().filter(|p| p.seq > head));
                current.state = page.state;
            } else {
                self.board = Some(Arc::new(page));
            }
        }
        if let Some(board) = &self.board {
            self.palette.assign(&board.state);
        }
        feed::ingest(self);
        UiHint::Instant
    }
}

fn supported(root: &Root) -> bool {
    root.app.health.as_ref().is_some_and(|h| h.work_swarm)
}

fn current_board(root: &Root) -> Option<&SwarmBoard> {
    let ui = get(root);
    let work = root.app.selected_work()?;
    ui.board.as_deref().filter(|_| {
        work.execution_tier == Tier::Swarm && ui.belongs(Scope::current(root), &work.id)
    })
}

fn is_generated_id(id: &str) -> bool {
    ["w_", "wf_agent_", "worker_", "worker-", "wrk_"]
        .iter()
        .any(|prefix| id.starts_with(prefix))
        || id
            .strip_prefix('r')
            .and_then(|s| s.split_once('_'))
            .is_some_and(|(round, _)| {
                !round.is_empty() && round.bytes().all(|b| b.is_ascii_digit())
            })
        || (id.len() >= 16 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

pub(in crate::ui) fn display_name(root: &Root, id: &str) -> String {
    current_board(root).map_or_else(|| fallback_name(id), |b| member_name(b, id))
}

fn fallback_name(id: &str) -> String {
    match id {
        "coordinator" => "协调者".into(),
        "verifier" => "核验者".into(),
        _ if is_generated_id(id) => "执行者".into(),
        _ => id.to_owned(),
    }
}

fn member_name(board: &SwarmBoard, id: &str) -> String {
    if !is_generated_id(id) {
        return fallback_name(id);
    }
    let Some((index, member)) = board
        .state
        .members
        .iter()
        .filter(|m| m.role == SwarmRole::Worker)
        .enumerate()
        .find(|(_, m)| m.name == id)
    else {
        return fallback_name(id);
    };
    member
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| {
            !matches!(*title, "" | "协调者" | "核验者")
                && !title.starts_with(['{', '['])
                && !is_generated_id(title)
                && member.model.as_deref() != Some(*title)
                && member_note(title).is_some()
                && !board.state.members.iter().any(|other| {
                    other.name != id && other.title.as_deref().map(str::trim) == Some(*title)
                })
        })
        .map_or_else(|| format!("执行者 {}", index + 1), str::to_owned)
}

fn status(s: Status) -> (&'static str, Color) {
    let t = tokens::tokens();
    match s {
        Status::Queued => ("排队中", t.text_tertiary),
        Status::Working => ("执行中", t.accent_text),
        Status::Waiting => ("等待中", t.text_secondary),
        Status::Paused => ("已暂停", t.warn),
        Status::Reported => ("已汇报", t.text_secondary),
        Status::Completed => ("已完成", t.success),
        Status::Blocked => ("受阻", t.warn),
        Status::Failed => ("失败", t.error),
        Status::Cancelled => ("已取消", t.text_tertiary),
    }
}

fn kind(k: Kind) -> &'static str {
    match k {
        Kind::Brief => "分工",
        Kind::Message => "消息",
        Kind::Question => "提问",
        Kind::Report => "汇报",
        Kind::Review => "核验",
        Kind::Blocker => "阻塞",
        Kind::Milestone => "进展",
        Kind::Final => "交付",
    }
}

fn markdown(seq: u64, source: &str, width: f32) -> rune::El {
    use crate::ui::kit;
    use rune::TextStyle;
    use rune_kit::{Markdown, MarkdownStyle};
    let t = tokens::tokens();
    let body = TextStyle::new(13.0, 400.0).lh(20.0);
    let mut style = MarkdownStyle::from_kit(kit::neutral_kit())
        .text(t.text)
        .muted(t.text_secondary)
        .text_width(width)
        .body_font(body)
        .strong_weight(650.0)
        .paragraph_margin(0.0, 0.0)
        .list(16.0, 2.0)
        .list_nested_indent(12.0, 16.0)
        .list_margin(0.0, 2.0)
        .quote(t.separator, 2.0, 8.0, t.text_secondary)
        .link(t.accent_text)
        .rule(t.separator)
        .inline_code_font(12.0 / 13.0, 450.0)
        .inline_code_bg(t.text.alpha(0.06))
        .code_block_font(TextStyle::new(12.0, 400.0).mono().lh(18.0))
        .code_block(t.sidebar_bg, t.separator)
        .code_block_radius(tokens::RADIUS_SM)
        .code_block_padding(8.0, 6.0)
        .code_margin(4.0, 4.0)
        .table(t.separator, t.sidebar_bg)
        .table_font(body)
        .table_tabular_figures(true)
        .table_cell_padding(8.0, 4.0)
        .table_margin(4.0, 4.0);
    for level in 1..=6 {
        let size = if level == 1 { 15.0 } else { 14.0 };
        style = style
            .heading_font(level, TextStyle::new(size, 600.0).lh(20.0))
            .heading_margin(level, 4.0, 2.0);
    }
    Markdown::borrowed()
        .key(format!("swarm-post-markdown-{seq}"))
        .selectable(true)
        .scroll_wide(true)
        .wrap_anywhere(true)
        .render_str(&style, source)
}

fn report_note(data: &serde_json::Value) -> Option<String> {
    let mut notes = Vec::new();
    for key in [
        "summary",
        "conclusion",
        "result",
        "message",
        "blocking_issues",
        "missing_criteria",
    ] {
        let Some(field) = data.get(key) else { continue };
        for note in field
            .as_array()
            .map_or(std::slice::from_ref(field), Vec::as_slice)
        {
            if let Some(line) = note.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                notes.push(line);
            }
        }
    }
    (!notes.is_empty()).then(|| notes.join("，"))
}

fn member_note(value: &str) -> Option<Cow<'_, str>> {
    report_source(value)
        .map(plain_excerpt)
        .filter(|s| !s.is_empty())
}

fn plain_excerpt(source: Cow<'_, str>) -> Cow<'_, str> {
    use pulldown_cmark::{Event, Options, Parser, TagEnd};

    if !source.contains(['*', '_', '`', '~', '[', '<', '&', '\n', '\\'])
        && !source.starts_with(['#', '>', '-', '+'])
    {
        return source;
    }
    let mut plain = String::with_capacity(source.len());
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    for event in Parser::new_ext(&source, options) {
        match event {
            Event::Text(value) | Event::Code(value) => plain.push_str(&value),
            Event::End(TagEnd::TableCell) => plain.push(' '),
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::CodeBlock
                | TagEnd::TableHead
                | TagEnd::TableRow,
            ) => {
                if !plain.is_empty() && !plain.ends_with('\n') {
                    plain.push('\n');
                }
            }
            _ => {}
        }
    }
    plain.truncate(plain.trim_end().len());
    Cow::Owned(plain)
}

fn report_source(value: &str) -> Option<Cow<'_, str>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with('{') || value.starts_with("[{") {
        let data = serde_json::from_str::<serde_json::Value>(value).ok()?;
        return report_note(&data).map(Cow::Owned);
    }
    if value.split_once(['=', ':']).is_some_and(|(key, _)| {
        matches!(
            key.trim(),
            "worker_id"
                | "node_id"
                | "branch_id"
                | "seq"
                | "head_seq"
                | "revision"
                | "model"
                | "status"
                | "round"
                | "last_read_seq"
                | "last_post_seq"
        )
    }) {
        return None;
    }
    Some(Cow::Borrowed(value))
}

fn active_board(root: &Root) -> Option<&SwarmBoard> {
    let ui = get(root);
    let work = root.app.selected_work()?;
    let board = ui.board.as_deref()?;
    (work.execution_tier == Tier::Swarm
        && work.status == WorkStatus::Running
        && online(root)
        && supported(root)
        && !root.app.works.detail_failed
        && ui.scope == Some(Scope::current(root))
        && ui.id == work.id
        && !ui.stale
        && !ui.failed
        && ui.revision() >= root.app.works.swarm_revision
        && board.state.phase.allows_control())
    .then_some(board)
}

fn target<'a>(root: &'a Root, id: &str) -> Option<&'a openo1_protocol::SwarmMember> {
    active_board(root)?
        .state
        .members
        .iter()
        .find(|m| m.name == id && m.controllable())
}

pub(in crate::ui) fn draft_deliverable(root: &Root) -> bool {
    root.app
        .works
        .injections
        .active
        .recipient
        .as_ref()
        .is_none_or(|r| target(root, &r.id).is_some_and(|m| m.round == r.round))
}

pub(in crate::ui) fn can_control(
    root: &Root,
    id: &str,
    action: &crate::api::dto::WorkerControlAction,
) -> bool {
    use crate::api::dto::WorkerControlAction as Action;
    target(root, id).is_some_and(|m| match action {
        Action::Pause => m.status == SwarmMemberStatus::Working,
        Action::Resume => m.status == SwarmMemberStatus::Paused,
        Action::Cancel => true,
        Action::Steer { .. } => false,
    })
}

fn select(root: &mut Root, tx: &mut Tx, tab: Tab) {
    let ui = edit(root);
    if tab != Tab::Graph {
        graph::pause(ui);
    }
    ui.tab = tab;
    tx.request_poll();
}

fn open_member(root: &mut Root, tx: &mut Tx, id: &str) {
    if current_board(root).is_some_and(|b| b.state.members.iter().any(|m| m.name == id)) {
        select(root, tx, Tab::Members);
        members::open(root, tx, id);
    }
}

fn reveal_post(root: &mut Root, tx: &mut Tx, seq: u64) {
    if current_board(root).is_some_and(|b| (1..=b.state.head_seq).contains(&seq)) {
        select(root, tx, Tab::Posts);
        feed::open(root, tx, seq);
    }
}

pub(in crate::ui) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let Some(work) = root
        .app
        .selected_work()
        .filter(|w| w.execution_tier == Tier::Swarm)
    else {
        if get(root).scope.is_some() {
            *edit(root) = SwarmUi::default();
            return true;
        }
        return false;
    };
    let scope = Scope::current(root);
    let mut changed = root.ui.workspace.swarm.bind(scope, &work.id);
    let visible = crate::ui::editor::swarm_visible(root);
    if visible && get(root).tab == Tab::Graph {
        changed |= graph::poll(root, tx);
    } else {
        graph::pause(edit(root));
    }
    let ui = get(root);
    if !online(root)
        || !supported(root)
        || ui.pending
        || (!visible
            && !(super::steering_visible(root)
                && root.app.works.injections.active.recipient.is_some()))
        || (ui.failed && !ui.retry)
    {
        return changed;
    }

    let revision = root.app.works.swarm_revision;
    let refresh = ui.board.is_none() || ui.retry || ui.stale || ui.revision() < revision;
    let before = if refresh {
        if !ui.retry
            && let Some(delay) = ui
                .next_read
                .and_then(|at| at.checked_duration_since(Instant::now()))
        {
            tx.wake_after(delay);
            return changed;
        }
        None
    } else {
        let earlier = ui.board.as_deref().and_then(|b| b.next_before);
        if !visible
            || earlier.is_none()
            || !(ui.tab == Tab::Graph || (ui.tab == Tab::Posts && feed::wants_history(ui)))
        {
            return changed;
        }
        earlier
    };
    let Some(client) = root.app.client().cloned() else {
        return changed;
    };
    let ui = edit(root);
    let id = ui.id.clone();
    let read_id = id.clone();
    ui.pending = true;
    ui.retry = false;
    if before.is_none() {
        ui.next_read = Some(Instant::now() + Duration::from_millis(500));
    }
    adapter::root_job(
        root,
        client,
        move |c| works::swarm(c, &read_id, before),
        move |root, result| {
            if Scope::current(root) != scope || root.app.works.selected.as_ref() != Some(&id) {
                return UiHint::None;
            }
            edit(root).accept(scope, &id, before, revision, result.ok())
        },
    );
    true
}
