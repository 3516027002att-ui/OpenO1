use super::{
    Entry, Root, Scope, State, Status, SwarmRole, action, current, detail, dot, edit, get, icons,
    label, open_member, reveal_post, status, surface, tokens, widgets,
};
use rune::{Color, El, Path, Shape, StrokeStyle, TextStyle, Tx, col, el, row, text};
use std::f32::consts::{FRAC_PI_2, TAU};

const RUNNING_LIMIT: usize = 8;

pub(super) fn order(status: Status) -> u8 {
    match status {
        Status::Blocked | Status::Failed => 0,
        Status::Waiting | Status::Paused => 1,
        Status::Working => 2,
        Status::Reported => 3,
        Status::Queued => 4,
        Status::Completed => 5,
        Status::Cancelled => 6,
    }
}

fn title<'a>(e: &'a Entry<'_>) -> &'a str {
    e.title.as_deref().or(e.brief.as_deref()).unwrap_or(&e.name)
}

fn tint(status: Status) -> Color {
    let t = tokens::tokens();
    match status {
        Status::Working | Status::Reported => t.accent,
        Status::Blocked | Status::Paused => Color::srgb(0xC3921B),
        Status::Failed => t.error,
        Status::Completed => t.success,
        _ => t.text_tertiary,
    }
}

fn arc(shape: Shape, start: f32, end: f32, color: Color) -> Shape {
    shape.stroke_path_styled(
        &Path::arc([8.0, 8.0], 6.8, start, end),
        2.0,
        &StrokeStyle::new(),
        color,
    )
}

fn marker(state: Status) -> El {
    let ink = tint(state);
    let circle = el().size(16.0, 16.0).radius(8.0).center();
    match state {
        Status::Completed => circle
            .fill(ink.alpha(0.12))
            .child(icons::icon("check", 12.0, ink)),
        Status::Cancelled | Status::Failed => circle
            .fill(ink.alpha(0.10))
            .child(icons::icon("x", 12.0, ink)),
        Status::Waiting | Status::Paused => circle.child(icons::icon("clock", 14.0, ink)),
        Status::Working | Status::Reported => circle.shape(arc(Shape::new(), 0.7, TAU - 0.7, ink)),
        _ => circle.child(el().size(13.0, 13.0).radius(6.5).border(1.5, ink)),
    }
}

fn owner_chip(entry: &Entry<'_>, width: f32, scope: Scope, key: &str) -> El {
    let id = entry.member.name.clone();
    let t = tokens::tokens();
    let line = row()
        .key(format!("swarm-{key}-{id}"))
        .items_center()
        .gap(tokens::S1)
        .px(5.0)
        .h(23.0)
        .radius(tokens::RADIUS_PILL)
        .fill(t.card.mix(t.text, 0.06))
        .child(entry.avatar.portrait(16.0))
        .child(
            text(&entry.name)
                .font(TextStyle::new(11.0, 500.0).lh(16.0))
                .color(t.text)
                .max_w((width * 0.20).clamp(44.0, 115.0))
                .truncate()
                .help_when_truncated(&entry.name),
        );
    action(line, &format!("查看成员 {}", entry.name)).on_press(move |r: &mut Root, tx: &mut Tx| {
        if current(r, scope) {
            open_member(r, tx, &id);
        }
    })
}

fn running_row(e: &Entry<'_>, scope: Scope, width: f32) -> El {
    let (state, ink) = status(e.member.status);
    let title = title(e);
    let mut content = col()
        .min_w(0.0)
        .grow(1.0)
        .gap(2.0)
        .child(label(title).w_full().truncate().help_when_truncated(title));
    let mut sub = row()
        .items_center()
        .gap(tokens::S2)
        .w_full()
        .min_w(0.0)
        .child(widgets::caption(state).color(ink));
    if let Some(note) = e
        .activity
        .as_deref()
        .or(e.brief.as_deref())
        .filter(|&n| n != title)
    {
        sub = sub.child(
            widgets::caption(note)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .color(tokens::tokens().text_secondary)
                .help_when_truncated(note),
        );
    }
    content = content.child(sub);
    let seq = e.member.last_post_seq;
    let id = e.member.name.clone();
    let line = row()
        .key(format!("swarm-running-{id}"))
        .grow(1.0)
        .min_w(0.0)
        .items_start()
        .gap(tokens::S2)
        .child(col().pt(2.0).child(marker(e.member.status)))
        .child(content);
    let link =
        action(line, &format!("{title}，{state}")).on_press(move |r: &mut Root, tx: &mut Tx| {
            if current(r, scope) {
                if seq > 0 {
                    reveal_post(r, tx, seq);
                } else {
                    open_member(r, tx, &id);
                }
            }
        });
    row()
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(tokens::S2)
        .py(tokens::S2)
        .child(link)
        .child(owner_chip(e, width, scope, "owner"))
}

fn running(entries: &[&Entry<'_>], state: &State, scope: Scope, width: f32) -> Option<El> {
    let open = entries
        .iter()
        .copied()
        .filter(|e| {
            !matches!(
                e.member.status,
                Status::Completed | Status::Cancelled | Status::Failed
            )
        })
        .collect::<Vec<_>>();
    if open.is_empty() {
        return None;
    }
    let ink = tint(Status::Working);
    let mut card = surface().key("swarm-running").pb(tokens::S1).child(
        row()
            .items_center()
            .gap(tokens::S2)
            .pb(tokens::S2)
            .child(
                el().center()
                    .size(14.0, 14.0)
                    .radius(7.0)
                    .fill(ink.alpha(0.15))
                    .child(dot(ink)),
            )
            .child(label("进行中"))
            .child(widgets::caption(&open.len().to_string())),
    );
    let limit = if state.more_running {
        open.len()
    } else {
        RUNNING_LIMIT
    };
    for e in open.iter().take(limit) {
        card = card
            .child(widgets::divider())
            .child(running_row(e, scope, width));
    }
    if open.len() > RUNNING_LIMIT {
        let name = if state.more_running {
            "收起".to_owned()
        } else {
            format!("再显示 {} 项", open.len() - RUNNING_LIMIT)
        };
        card = card.child(
            action(
                row()
                    .key("swarm-more-running")
                    .w_full()
                    .h(30.0)
                    .center()
                    .expanded(state.more_running)
                    .child(widgets::caption(&name)),
                &name,
            )
            .on_press(move |r: &mut Root, _: &mut Tx| {
                if current(r, scope) {
                    edit(r).overview.more_running = !get(r).overview.more_running;
                }
            }),
        );
    }
    Some(card)
}

fn progress(entries: &[&Entry<'_>], state: &State, scope: Scope) -> Option<El> {
    let mut tasks: Vec<_> = entries
        .iter()
        .copied()
        .filter(|e| e.member.role == SwarmRole::Worker)
        .collect();
    let total = tasks.len();
    if total == 0 {
        return None;
    }
    let t = tokens::tokens();
    let count = |s| tasks.iter().filter(|e| e.member.status == s).count();
    let done = count(Status::Completed);
    let active = count(Status::Working) + count(Status::Reported);
    let waiting = count(Status::Paused) + count(Status::Blocked);
    let failed = count(Status::Failed);
    let mut start = -FRAC_PI_2;
    let mut shape = arc(Shape::new(), start, start + TAU, t.separator);
    for (amount, state) in [
        (done, Status::Completed),
        (active, Status::Working),
        (waiting, Status::Blocked),
        (failed, Status::Failed),
    ] {
        if amount == 0 {
            continue;
        }
        let end = start + amount as f32 * TAU / total as f32;
        shape = arc(shape, start, end, tint(state));
        start = end;
    }
    let summary = format!("已完成 {done} / {total} 项分工");
    let mut header = row()
        .key("swarm-progress")
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2)
        .items_center()
        .py(10.0)
        .expanded(state.progress)
        .child(if done == total {
            marker(Status::Completed)
        } else {
            el().size(16.0, 16.0).shape(shape)
        })
        .child(label(&summary).font(tokens::tabular(TextStyle::new(13.0, 550.0).lh(19.0))))
        .child(el().grow(1.0));
    for s in [
        Status::Failed,
        Status::Blocked,
        Status::Paused,
        Status::Waiting,
        Status::Reported,
        Status::Queued,
    ] {
        let n = count(s);
        if n > 0 {
            let (name, ink) = status(s);
            header = header.child(widgets::caption(&format!("{n} 项{name}")).color(ink));
            break;
        }
    }
    let arrow = if state.progress {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let mut card = surface().py(0.0).child(
        action(
            header.child(icons::icon(arrow, 14.0, t.text_tertiary)),
            &summary,
        )
        .on_press(move |r: &mut Root, _: &mut Tx| {
            if current(r, scope) {
                edit(r).overview.progress = !get(r).overview.progress;
            }
        }),
    );
    if state.progress {
        tasks.sort_by_key(|e| {
            (
                e.member.status != Status::Completed,
                std::cmp::Reverse(e.member.last_post_seq),
            )
        });
        for e in tasks {
            let (name, color) = status(e.member.status);
            let id = e.member.name.clone();
            let line = row()
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .min_w(0.0)
                .py(tokens::S2)
                .child(marker(e.member.status))
                .child(detail(title(e)).grow(1.0).min_w(0.0).truncate())
                .child(widgets::caption(name).color(color));
            card = card.child(widgets::divider()).child(
                action(line, &format!("{}，{name}", title(e))).on_press(
                    move |r: &mut Root, tx: &mut Tx| {
                        if current(r, scope) {
                            open_member(r, tx, &id);
                        }
                    },
                ),
            );
        }
    }
    Some(card)
}

fn thread(e: &Entry<'_>, state: &State, scope: Scope, width: f32) -> El {
    let t = tokens::tokens();
    let m = e.member;
    let (phase, ink) = status(m.status);
    let important = matches!(m.status, Status::Blocked | Status::Failed | Status::Waiting);
    let expanded = important ^ state.toggled.contains(&m.name);
    let name = title(e);
    let id = m.name.clone();
    let heading = row()
        .key(format!("swarm-thread-{id}"))
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .expanded(expanded)
        .child(dot(tint(m.status)))
        .child(
            label(name)
                .grow(1.0)
                .min_w(0.0)
                .wrap_anywhere()
                .max_lines(if expanded { 0 } else { 1 })
                .help_when_truncated(name),
        )
        .child(widgets::caption(phase).color(ink))
        .child(icons::icon(
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
            14.0,
            t.text_tertiary,
        ));
    let mut card =
        surface()
            .gap(tokens::S1)
            .child(action(heading, &format!("{name}，{phase}")).on_press(
                move |r: &mut Root, _: &mut Tx| {
                    if current(r, scope) {
                        let toggled = &mut edit(r).overview.toggled;
                        if !toggled.remove(&id) {
                            toggled.insert(id.clone());
                        }
                    }
                },
            ));
    if matches!(m.status, Status::Blocked | Status::Failed) {
        card = card.border(1.0, t.card.mix(tint(m.status), 0.55));
    }
    if let Some(line) = e.brief.as_deref().filter(|&b| b != name) {
        card = card.child(
            detail(line)
                .pl(tokens::S4)
                .max_lines(if expanded { 0 } else { 2 }),
        );
    }
    if let Some(note) = &e.activity {
        card = card.child(
            widgets::caption(note)
                .pl(tokens::S4)
                .w_full()
                .wrap_anywhere()
                .max_lines(if expanded { 0 } else { 2 }),
        );
    }
    if expanded {
        let mut footer = row()
            .min_w(0.0)
            .w_full()
            .items_center()
            .gap(tokens::S2)
            .pt(tokens::S2)
            .child(owner_chip(e, width, scope, "thread-owner"));
        let seq = m.last_post_seq;
        if seq > 0 {
            let link = row()
                .key(format!("swarm-thread-post-{}", m.name))
                .items_center()
                .gap(tokens::S1)
                .h(26.0)
                .child(widgets::caption("查看消息").color(t.accent_text))
                .child(icons::icon("arrow-right", 13.0, t.accent_text));
            footer = footer.child(el().grow(1.0)).child(
                action(link, &format!("查看{}的消息", e.name)).on_press(
                    move |r: &mut Root, tx: &mut Tx| {
                        if current(r, scope) {
                            reveal_post(r, tx, seq);
                        }
                    },
                ),
            );
        }
        card = card.child(widgets::divider()).child(footer);
    }
    card
}

pub(super) fn plan(
    mut body: El,
    entries: &[&Entry<'_>],
    state: &State,
    scope: Scope,
    width: f32,
    needs: Option<El>,
) -> El {
    if let Some(card) = running(entries, state, scope, width) {
        body = body.child(card);
    }
    if let Some(card) = progress(entries, state, scope) {
        body = body.child(card);
    }
    if needs.is_some() || !entries.is_empty() {
        body = body.child(label("分工与进展").pt(tokens::S2));
    }
    if let Some(card) = needs {
        body = body.child(card);
    }
    for entry in entries {
        body = body.child(thread(entry, state, scope, width));
    }
    body
}
