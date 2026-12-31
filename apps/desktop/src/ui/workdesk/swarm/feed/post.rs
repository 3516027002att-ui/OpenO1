use super::super::{display_name, kind, open_member, plain_excerpt, report_note, reveal_post};
use super::{Root, SCROLL, Scope, current, edit, everyone, get, message_key, online, supported};
use crate::ui::{icons, tokens, widgets};
use openo1_protocol::{SwarmBoard, SwarmMemberStatus as Status, SwarmPost, SwarmPostKind as Kind};
use rune::{El, TextStyle, Tx, col, el, row, text};
use std::borrow::Cow;

const AVATAR: f32 = 32.0;
const LINE: f32 = 20.0;
const LIMIT: f32 = 5.0 * LINE;

pub(super) fn view(
    root: &Root,
    board: &SwarmBoard,
    post: &SwarmPost,
    width: f32,
    divider: bool,
) -> El {
    let scope = Scope::current(root);
    let t = tokens::tokens();
    let feed = &get(root).feed;
    let seq = post.seq;
    let author = display_name(root, &post.sender);
    let label = format!("查看成员 {author}");
    let status = board
        .state
        .members
        .iter()
        .find(|m| m.name == post.sender)
        .map_or(Status::Completed, |m| m.status);
    let id = post.sender.clone();
    let avatar = get(root)
        .palette
        .lookup(&board.state, &post.sender)
        .view(status, AVATAR)
        .role("button")
        .label(&label)
        .help(&label)
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if current(root, scope) {
                open_member(root, tx, &id);
            }
        });
    let body_width = (width - AVATAR - tokens::S3).max(1.0);
    let recipients = if post.recipients.is_empty() {
        "公开留言".to_owned()
    } else if post.recipients.len() > 2 && everyone(post, board.state.members.len()) {
        "全体成员".to_owned()
    } else {
        post.recipients
            .iter()
            .map(|id| format!("@{}", display_name(root, id)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let stamp = crate::platform::time::format_local(post.ts_ms);
    let mut content = col().grow(1.0).min_w(0.0).gap(2.0).child(header(
        post,
        &author,
        &recipients,
        &stamp,
        body_width,
        scope,
    ));
    if let Some(reply) = post.reply_to {
        content = content.child(reference(root, board, seq, reply, scope));
    }
    content = content.child(body(root, post, body_width, scope));
    let mut line = row()
        .w_full()
        .min_w(0.0)
        .items_start()
        .py(10.0)
        .gap(tokens::S3)
        .child(avatar)
        .child(content);
    if feed.focus == Some(seq) {
        line = line.fill(t.accent_soft).radius(tokens::RADIUS_SM);
    } else if feed.unread_after.is_some_and(|seen| seq > seen) {
        line = line.fill(t.accent.alpha(0.05));
    }
    let mut item = col()
        .key(message_key(seq))
        .role("article")
        .label(format!(
            "{author} 发给 {recipients}，{stamp}，{}",
            kind(post.kind)
        ))
        .w_full()
        .min_w(0.0);
    if divider {
        let rule = || el().grow(1.0).h(1.0).fill(t.accent.alpha(0.35));
        item = item.child(
            row()
                .key("swarm-unread")
                .w_full()
                .items_center()
                .gap(tokens::S2)
                .child(rule())
                .child(widgets::caption("以下是新消息").color(t.accent_text))
                .child(rule()),
        );
    }
    item.child(line)
}

fn header(
    post: &SwarmPost,
    sender: &str,
    recipients: &str,
    stamp: &str,
    width: f32,
    scope: Scope,
) -> El {
    let t = tokens::tokens();
    let max = (width - 52.0).max(28.0);
    let id = post.sender.clone();
    let who = format!("@{sender}");
    let author = row()
        .key(format!("swarm-author-{}", post.seq))
        .role("button")
        .focusable(true)
        .label(format!("查看成员 {sender}"))
        .max_w(max)
        .min_w(0.0)
        .hover(t.press_overlay)
        .radius(tokens::S1)
        .child(
            text(&who)
                .font(TextStyle::new(13.0, 600.0).lh(18.0))
                .color(t.text)
                .max_w(max)
                .truncate()
                .help_when_truncated(&who),
        )
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if current(root, scope) {
                open_member(root, tx, &id);
            }
        });
    let mut route = row()
        .min_w(0.0)
        .grow(1.0)
        .items_center()
        .gap(tokens::S1)
        .flex_wrap()
        .child(author);
    if matches!(
        post.kind,
        Kind::Blocker | Kind::Question | Kind::Review | Kind::Final
    ) {
        let color = match post.kind {
            Kind::Blocker => t.warn,
            Kind::Final => t.accent_text,
            _ => t.text_secondary,
        };
        route = route.child(widgets::caption(kind(post.kind)).color(color));
    }
    let mut target = row().items_center().gap(tokens::S1).max_w(max);
    if !post.recipients.is_empty() {
        target = target.child(icons::icon("arrow-right", 11.0, t.text_tertiary));
    }
    let target = target.child(
        text(recipients)
            .font(tokens::caption())
            .color(t.text_secondary)
            .max_w((max - 16.0).max(12.0))
            .wrap_anywhere()
            .max_lines(2)
            .help(recipients),
    );
    let clock = stamp
        .split_whitespace()
        .find(|s| s.contains(':'))
        .unwrap_or(stamp);
    row()
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(tokens::S2)
        .child(route.child(target))
        .child(
            text(clock)
                .key(format!("swarm-time-{}", post.seq))
                .font(tokens::tabular(TextStyle::new(11.0, 400.0).mono().lh(18.0)))
                .color(t.text_tertiary)
                .help(stamp),
        )
}

fn reference(root: &Root, board: &SwarmBoard, seq: u64, reply: u64, scope: Scope) -> El {
    let t = tokens::tokens();
    let original = board
        .posts
        .binary_search_by_key(&reply, |p| p.seq)
        .ok()
        .map(|index| &board.posts[index]);
    let label = original.map_or_else(
        || "查看原消息".to_owned(),
        |parent| {
            let excerpt: String = plain_excerpt(visible_text(parent))
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(96)
                .collect();
            format!("回复 {} · {excerpt}", display_name(root, &parent.sender))
        },
    );
    let available = original.is_some() || (online(root) && supported(root) && !get(root).failed);
    row()
        .key(format!("swarm-reply-{seq}"))
        .role("button")
        .focusable(available)
        .label(&label)
        .disabled(!available)
        .w_full()
        .min_w(0.0)
        .items_center()
        .hover(t.press_overlay)
        .gap(tokens::S2)
        .py(2.0)
        .child(el().w(2.0).h(16.0).fill(t.accent.alpha(0.35)))
        .child(
            widgets::caption(&label)
                .min_w(0.0)
                .grow(1.0)
                .truncate()
                .help_when_truncated(&label),
        )
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if current(root, scope) && available {
                reveal_post(root, tx, reply);
            }
        })
}

pub(super) fn visible_text(post: &SwarmPost) -> Cow<'_, str> {
    let body = post.body.as_str();
    if matches!(post.kind, Kind::Brief | Kind::Message | Kind::Question)
        || !body.trim_start().starts_with(['{', '['])
    {
        return Cow::Borrowed(body);
    }
    let Ok(data) = serde_json::from_str::<serde_json::Value>(body) else {
        return Cow::Borrowed(body);
    };
    if !internal_fields(&data) {
        return Cow::Borrowed(body);
    }
    report_note(&data).map_or_else(|| Cow::Borrowed(kind(post.kind)), Cow::Owned)
}

fn internal_fields(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, child)| {
            matches!(
                key.as_str(),
                "worker_id"
                    | "node_id"
                    | "branch_id"
                    | "work_id"
                    | "last_read_seq"
                    | "last_post_seq"
                    | "head_seq"
            ) || internal_fields(child)
        }),
        serde_json::Value::Array(values) => values.iter().any(internal_fields),
        _ => false,
    }
}

fn body(root: &Root, post: &SwarmPost, width: f32, scope: Scope) -> El {
    let t = tokens::tokens();
    let feed = &get(root).feed;
    let seq = post.seq;
    let long = feed.long.contains(&seq);
    let expanded = feed.expanded.contains(&seq);
    let shown = visible_text(post);
    let inner = col()
        .key(format!("swarm-body-{seq}"))
        .w_full()
        .min_w(0.0)
        .shrink_by(0.0)
        .child(super::super::markdown(seq, &shown, width))
        .on_layout_tx(move |root: &mut Root, [_, _, _, height], tx| {
            if !current(root, scope) {
                tx.live_only();
                return;
            }
            let feed = &mut edit(root).feed;
            let changed = if height > LIMIT + 0.5 {
                feed.long.insert(seq)
            } else {
                feed.expanded.remove(&seq);
                feed.long.remove(&seq)
            };
            if !changed {
                tx.live_only();
            }
        });
    let mut clip = col()
        .key(format!("swarm-excerpt-{seq}"))
        .w_full()
        .min_w(0.0);
    if !expanded {
        clip = clip
            .max_h(LIMIT)
            .clip_fade(0.0, 0.0, 0.0, if long { LINE } else { 0.0 });
    }
    let mut block = col().w_full().min_w(0.0).child(clip.child(inner));
    if long {
        let label = if expanded { "收起" } else { "展开全文" };
        let toggle = row()
            .key(format!("swarm-expand-{seq}"))
            .role("button")
            .label(label)
            .expanded(expanded)
            .focusable(true)
            .self_start()
            .h(24.0)
            .gap(2.0)
            .items_center()
            .radius(tokens::S1)
            .hover(t.press_overlay)
            .child(text(label).font(tokens::caption()).color(t.accent_text))
            .child(icons::icon(
                if expanded {
                    "chevron-up"
                } else {
                    "chevron-down"
                },
                11.0,
                t.accent_text,
            ))
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                if !current(root, scope) {
                    return;
                }
                let feed = &mut edit(root).feed;
                if !feed.expanded.remove(&seq) {
                    feed.expanded.insert(seq);
                    feed.detached = true;
                    tx.release_stick_bottom(SCROLL);
                }
                tx.keep_on_screen(message_key(seq));
            });
        block = block.child(toggle);
    }
    block
}
