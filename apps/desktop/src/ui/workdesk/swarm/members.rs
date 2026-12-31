use super::{Root, Scope, avatar::Avatar, display_name, edit, get, kind, member_note, status};
use crate::api::dto::WorkerControlAction as Action;
use crate::app::Command;
use crate::ui::{adapter, icons, motion, shell, tokens, widgets, workdesk};
use openo1_protocol::{SwarmBoard, SwarmMember, SwarmMemberStatus as Status, SwarmPost};
use rune::{El, ScrollSpec, TextEdit, TextStyle, Tx, col, el, row, text, text_input};
use std::borrow::Cow;
use std::cmp::Reverse;

const SCROLL: &str = "swarm-member-scroll";
const SEARCH: &str = "swarm-member-search";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Group {
    Active,
    Standby,
    Retired,
}

impl Group {
    fn of(value: Status) -> Self {
        match value {
            Status::Working | Status::Waiting | Status::Blocked | Status::Failed => Self::Active,
            Status::Queued | Status::Paused | Status::Reported | Status::Completed => Self::Standby,
            Status::Cancelled => Self::Retired,
        }
    }

    fn heading(self) -> (&'static str, &'static str) {
        match self {
            Self::Active => ("swarm-active", "在执行"),
            Self::Standby => ("swarm-standby", "待命"),
            Self::Retired => ("swarm-retired", "已退出"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct State {
    search: TextEdit,
    expanded: Option<String>,
    folded: [bool; 3],
}

impl Default for State {
    fn default() -> Self {
        Self {
            search: TextEdit::default(),
            expanded: None,
            folded: [false, false, true],
        }
    }
}

pub(super) fn open(root: &mut Root, tx: &mut Tx, id: &str) {
    let Some(member) =
        super::current_board(root).and_then(|b| b.state.members.iter().find(|m| m.name == id))
    else {
        return;
    };
    let group = Group::of(member.status);
    let state = &mut edit(root).members;
    state.search = TextEdit::default();
    state.folded[group as usize] = false;
    state.expanded = Some(id.to_owned());
    let key = format!("swarm-member-{id}");
    tx.scroll_center_in_instant(SCROLL, &key);
    tx.focus_when_shown_in(SCROLL, key, false);
}

fn search(input: &TextEdit, scope: Scope) -> El {
    let t = tokens::tokens();
    let mut field = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .h(32.0)
        .pl(tokens::S3)
        .pr(tokens::S1)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.card.mix(t.text, 0.06))
        .focus_ring_for(SEARCH, 1.5, 0.0, t.iris_b)
        .child(icons::icon("search", 15.0, t.text_tertiary))
        .child(
            text_input(input, TextStyle::new(13.0, 400.0).lh(18.0))
                .single_line()
                .key(SEARCH)
                .label("搜索成员或分工")
                .placeholder("搜索成员或分工", t.text_tertiary)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .no_focus_ring()
                .on_edit_opt(move |r: &mut Root| {
                    (scope == Scope::current(r)).then(|| &mut edit(r).members.search)
                })
                .on_input_change(move |r: &mut Root, tx| {
                    if scope == Scope::current(r) && !get(r).members.search.is_composing() {
                        tx.scroll_to_instant(SCROLL, 0.0, 0.0);
                    }
                }),
        );
    if !input.text.is_empty() {
        field = field.child(
            icons::control("x", "清空搜索", !input.is_composing())
                .key("swarm-member-search-clear")
                .on_press(move |r: &mut Root, tx: &mut Tx| {
                    if scope == Scope::current(r) && !get(r).members.search.is_composing() {
                        edit(r).members.search = TextEdit::default();
                        tx.scroll_to_instant(SCROLL, 0.0, 0.0);
                        tx.focus(SEARCH, false);
                    }
                }),
        );
    }
    field
}

pub(super) struct Entry<'a> {
    pub(super) member: &'a SwarmMember,
    pub(super) avatar: Avatar,
    pub(super) name: String,
    pub(super) title: Option<Cow<'a, str>>,
    pub(super) brief: Option<Cow<'a, str>>,
    pub(super) activity: Option<Cow<'a, str>>,
}

impl<'a> Entry<'a> {
    pub(super) fn new(root: &Root, board: &'a SwarmBoard, member: &'a SwarmMember) -> Self {
        let name = display_name(root, &member.name);
        let note = |value: &'a str| {
            member_note(value).filter(|s| {
                let s = s.as_ref();
                s != name
                    && s != member.name
                    && Some(s) != member.worker_id.as_deref()
                    && Some(s) != member.model.as_deref()
                    && !super::is_generated_id(s)
            })
        };
        let title = member.title.as_deref().and_then(note);
        let brief = note(&member.brief).filter(|s| Some(s.as_ref()) != title.as_deref());
        let distinct = |s: &Cow<'_, str>| {
            Some(s.as_ref()) != brief.as_deref() && Some(s.as_ref()) != title.as_deref()
        };
        let latest = || {
            board
                .posts
                .binary_search_by_key(&member.last_post_seq, |p| p.seq)
                .ok()
                .map(|i| &board.posts[i])
                .filter(|p| p.sender == member.name)
                .and_then(|p| note(&p.body))
                .filter(distinct)
        };
        let summary = || member.summary.as_deref().and_then(note).filter(distinct);
        let activity = if matches!(member.status, Status::Working | Status::Waiting) {
            latest().or_else(summary)
        } else {
            summary().or_else(latest)
        };
        Self {
            member,
            avatar: get(root).palette.lookup(&board.state, &member.name),
            name,
            title,
            brief,
            activity,
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [
                Some(self.name.as_str()),
                self.title.as_deref(),
                self.brief.as_deref(),
                self.activity.as_deref(),
                Some(status(self.member.status).0),
            ]
            .into_iter()
            .flatten()
            .any(|s| s.to_lowercase().contains(query))
    }

    fn notes(&self) -> impl Iterator<Item = &str> {
        [
            self.activity.as_deref(),
            self.title.as_deref(),
            self.brief.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    fn order(&self) -> (u8, Reverse<u64>, &str) {
        let priority = match self.member.status {
            Status::Blocked | Status::Failed => 0,
            Status::Working => 1,
            Status::Waiting => 2,
            _ => 3,
        };
        (priority, Reverse(self.member.last_post_seq), &self.name)
    }
}

fn heading(group: Group, count: usize, folded: bool, filtering: bool, scope: Scope) -> El {
    let (key, title) = group.heading();
    let t = tokens::tokens();
    let bar = row()
        .key(key)
        .w_full()
        .min_w(0.0)
        .items_center()
        .h(28.0)
        .gap(tokens::S2)
        .px(tokens::S1)
        .child(
            text(title)
                .font(TextStyle::new(12.0, 550.0).lh(17.0))
                .color(t.text_secondary),
        )
        .child(widgets::caption(&count.to_string()).font(tokens::tabular(tokens::caption())));
    if filtering {
        return bar;
    }
    bar.role("button")
        .focusable(true)
        .expanded(!folded)
        .label(format!("{title}，{count} 名成员"))
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .focus_ring(2.0, 1.0, t.iris_b)
        .child(el().grow(1.0))
        .child(icons::icon(
            if folded {
                "chevron-right"
            } else {
                "chevron-down"
            },
            13.0,
            t.text_tertiary,
        ))
        .on_press(move |r: &mut Root| {
            if scope == Scope::current(r) {
                edit(r).members.folded[group as usize] = !folded;
            }
        })
}

pub(super) fn view(root: &Root, board: &SwarmBoard, width: f32, focused: bool) -> El {
    let scope = Scope::current(root);
    let state = &get(root).members;
    let query = state
        .search
        .text
        .trim()
        .trim_start_matches('@')
        .to_lowercase();
    let mut coordinator = None;
    let mut sections: [Vec<Entry<'_>>; 3] = Default::default();
    for m in &board.state.members {
        let entry = Entry::new(root, board, m);
        if !entry.matches(&query) {
            continue;
        }
        if m.name == "coordinator" {
            coordinator = Some(entry);
        } else {
            sections[Group::of(m.status) as usize].push(entry);
        }
    }
    let mut list = col()
        .key(SCROLL)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .py(tokens::S1)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let mut any = coordinator.is_some();
    if let Some(entry) = coordinator {
        list = list.child(member_row(root, board, &entry, width, focused, scope));
    }
    for group in [Group::Active, Group::Standby, Group::Retired] {
        let entries = &mut sections[group as usize];
        if entries.is_empty() {
            continue;
        }
        if any {
            list = list.child(el().h(tokens::S2));
            if group == Group::Retired || group == Group::Active {
                list = list.child(widgets::divider()).child(el().h(tokens::S2));
            }
        }
        any = true;
        let folded = state.folded[group as usize] && query.is_empty();
        list = list.child(heading(
            group,
            entries.len(),
            folded,
            !query.is_empty(),
            scope,
        ));
        if !folded {
            entries.sort_unstable_by(|a, b| a.order().cmp(&b.order()));
            for entry in entries {
                list = list.child(member_row(root, board, entry, width, focused, scope));
            }
        }
    }
    if !any {
        list = list.child(
            widgets::caption(if query.is_empty() {
                "团队还没有成员。"
            } else {
                "没有匹配的成员。"
            })
            .pt(tokens::S3),
        );
    }
    col()
        .key("swarm-member-list")
        .pt(tokens::S2)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .gap(tokens::S2)
        .child(search(&state.search, scope))
        .child(list)
}

fn member_row(
    root: &Root,
    board: &SwarmBoard,
    entry: &Entry<'_>,
    width: f32,
    focused: bool,
    scope: Scope,
) -> El {
    let t = tokens::tokens();
    let member = entry.member;
    let id = member.name.clone();
    let (state, color) = status(member.status);
    let expanded = get(root).members.expanded.as_deref() == Some(id.as_str());
    let size = if width < 320.0 { 32.0 } else { 40.0 };
    let name = format!("@{}", entry.name);
    let caption = text(&name)
        .font(TextStyle::new(13.0, 600.0).lh(19.0))
        .color(t.text)
        .shrink()
        .min_w(0.0);
    let mut lines = col().grow(1.0).min_w(0.0).gap(2.0).child(
        row()
            .w_full()
            .min_w(0.0)
            .items_center()
            .gap(tokens::S2)
            .child(if expanded {
                caption.wrap_anywhere()
            } else {
                caption.truncate().help_when_truncated(&name)
            })
            .child(widgets::caption(state).color(color)),
    );
    let active = Group::of(member.status) == Group::Active && id != "coordinator";
    let short = entry.title.as_deref().or(entry.brief.as_deref());
    let now = entry.activity.as_deref().or(short);
    if !expanded
        && active
        && let Some(title) = short
        && Some(title) != now
    {
        lines = lines.child(
            widgets::caption(title)
                .truncate()
                .help_when_truncated(title),
        );
    }
    if !expanded && let Some(note) = now {
        lines = lines.child(
            text(note)
                .w_full()
                .min_w(0.0)
                .wrap_anywhere()
                .max_lines(if active { 2 } else { 1 })
                .font(TextStyle::new(13.0, 400.0).lh(19.0))
                .color(t.text_secondary),
        );
    }
    let key = format!("swarm-member-{id}");
    let detail_key = format!("swarm-member-detail-{id}");
    let label = format!("{name}，{state}，{}", now.unwrap_or_default());
    let head = row()
        .role("button")
        .key(&key)
        .label(label)
        .expanded(expanded)
        .focusable(true)
        .focus_ring(2.0, 1.0, t.iris_b)
        .w_full()
        .min_w(0.0)
        .items_start()
        .px(tokens::S1)
        .py(tokens::S2)
        .gap(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .child(entry.avatar.view(member.status, size))
        .child(lines)
        .on_press(move |r: &mut Root, tx: &mut Tx| {
            if Scope::current(r) != scope {
                return;
            }
            let state = &mut edit(r).members;
            if state.expanded.as_deref() == Some(id.as_str()) {
                state.expanded = None;
            } else {
                state.expanded = Some(id.clone());
                tx.scroll_center_in(SCROLL, &key);
            }
        });
    let mut item = col()
        .w_full()
        .min_w(0.0)
        .key(format!("swarm-roster-{}", member.name))
        .child(head);
    if expanded {
        let inset = if width < 320.0 {
            tokens::S1
        } else {
            size + tokens::S1 + tokens::S3
        };
        let mut detail = col()
            .key(detail_key)
            .pl(inset)
            .pr(tokens::S1)
            .pb(tokens::S3)
            .w_full()
            .min_w(0.0)
            .gap(tokens::S2);
        if let Some(target) = member.worker_id.as_deref()
            && member.controllable()
            && super::active_board(root).is_some()
        {
            detail = detail.child(
                controls(root, member, target, &name, scope, focused).key("swarm-member-controls"),
            );
        }
        for note in entry.notes() {
            detail = detail.child(
                text(note)
                    .min_w(0.0)
                    .w_full()
                    .wrap_anywhere()
                    .selectable(true)
                    .font(TextStyle::new(13.0, 400.0).lh(19.0))
                    .color(t.text_secondary),
            );
        }
        detail = activity(detail, root, board, entry, scope);
        item = item.child(motion::accordion_body(detail));
    }
    if member.status == Status::Cancelled {
        item.opacity(0.7)
    } else {
        item
    }
}

fn activity(
    mut column: El,
    root: &Root,
    board: &SwarmBoard,
    entry: &Entry<'_>,
    scope: Scope,
) -> El {
    let member = entry.member;
    let mut messages = board
        .posts
        .iter()
        .rev()
        .filter(|p| p.sender == member.name || p.recipients.contains(&member.name))
        .take(3)
        .peekable();
    if messages.peek().is_some() {
        column = column.child(widgets::caption("最近往来"));
        for post in messages {
            column = column.child(post_link(root, post, entry, scope));
        }
    } else if member.last_post_seq != 0 {
        let seq = member.last_post_seq;
        column = column.child(
            widgets::button_tx("查看最近消息", widgets::Tone::Ghost, move |r, tx| {
                if Scope::current(r) == scope {
                    super::reveal_post(r, tx, seq);
                }
            })
            .self_start()
            .disabled(!super::online(root) || !super::supported(root)),
        );
    } else {
        column = column.child(widgets::caption("暂无消息往来"));
    }
    column
}

fn post_link(root: &Root, post: &SwarmPost, entry: &Entry<'_>, scope: Scope) -> El {
    let t = tokens::tokens();
    let sender = display_name(root, &post.sender);
    let topic = format!("{} · @{sender}", kind(post.kind));
    let body = member_note(&post.body).filter(|s| {
        !super::is_generated_id(s)
            && Some(s.as_ref()) != entry.member.model.as_deref()
            && !entry.notes().any(|note| note == s.as_ref())
    });
    let seq = post.seq;
    let link = row()
        .key(format!("swarm-member-post-{seq}"))
        .role("button")
        .label(format!("查看{topic}"))
        .focusable(true)
        .focus_ring(2.0, 1.0, t.iris_b)
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .py(tokens::S1)
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .on_press(move |r: &mut Root, tx: &mut Tx| {
            if Scope::current(r) == scope {
                super::reveal_post(r, tx, seq);
            }
        });
    let mut caption = col().grow(1.0).min_w(0.0).gap(2.0).child(
        widgets::caption(&topic)
            .truncate()
            .help_when_truncated(&topic),
    );
    if let Some(body) = body {
        caption = caption.child(
            text(body.as_ref())
                .font(TextStyle::new(13.0, 400.0).lh(19.0))
                .color(t.text)
                .min_w(0.0)
                .truncate(),
        );
    }
    link.child(caption)
        .child(icons::icon("chevron-right", 13.0, t.text_tertiary))
}

fn controls(
    root: &Root,
    member: &SwarmMember,
    id: &str,
    name: &str,
    scope: Scope,
    focused: bool,
) -> El {
    let target = id.to_owned();
    let round = member.round;
    let busy = root.ui.workspace.controlling.is_some() || root.app.work_busy(&get(root).id);
    let mut actions = row()
        .gap(tokens::S1)
        .w_full()
        .min_w(0.0)
        .items_center()
        .flex_wrap()
        .child(
            widgets::button_tx("单独引导", widgets::Tone::Secondary, move |root, tx| {
                if scope != Scope::current(root)
                    || super::target(root, &target).is_none_or(|m| m.round != round)
                    || !root.app.injection_ready()
                    || root.ui.inject_message.is_composing()
                {
                    return;
                }
                if !workdesk::in_conversation(root) {
                    let work_id = get(root).id.clone();
                    shell::open_work(root, &work_id);
                    if !workdesk::in_conversation(root)
                        || !root.app.injection_target(scope.selection)
                    {
                        return;
                    }
                }
                if focused && !root.app.prefs.right_collapsed {
                    shell::toggle_right(root);
                }
                root.app.works.injections.active.recipient =
                    Some(crate::app::work::injection::Recipient {
                        id: target.clone(),
                        round,
                    });
                tx.focus_when_shown(format!("inject-message-{}", scope.selection), false);
            })
            .key(format!("swarm-target-{id}"))
            .label(format!("单独引导 {name}"))
            .disabled(busy || !root.app.injection_ready() || root.ui.inject_message.is_composing()),
        );
    let toggle = if member.status == Status::Paused {
        ("继续", Action::Resume)
    } else {
        ("暂停", Action::Pause)
    };
    for (label, action) in [toggle, ("停止", Action::Cancel)] {
        if matches!(action, Action::Pause) && member.status != Status::Working {
            continue;
        }
        let target = id.to_owned();
        actions = actions.child(
            widgets::button(label, widgets::Tone::Ghost, move |root| {
                if scope != Scope::current(root)
                    || super::target(root, &target).is_none_or(|m| m.round != round)
                {
                    return;
                }
                adapter::dispatch(
                    root,
                    Command::ControlWorker {
                        work_id: get(root).id.clone(),
                        worker_id: target.clone(),
                        action: action.clone(),
                    },
                );
            })
            .label(format!("{label} {name}"))
            .key(format!("swarm-control-{label}-{id}"))
            .disabled(busy),
        );
    }
    actions
}
