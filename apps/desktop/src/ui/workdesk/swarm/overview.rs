mod streams;

use super::{
    Root, Scope, Status, SwarmPhase, SwarmRole, Tab, WorkStatus, edit, get, members::Entry, online,
    open_member, report_source, reveal_post, status,
};
use crate::api::dto::{PendingApprovalView, WorkRecord};
use crate::app::RightTab;
use crate::ui::{icons, shell, tokens, widgets, workdesk};
use openo1_protocol::SwarmBoard;
use rune::{Align, Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use std::collections::HashSet;

const SCROLL: &str = "swarm-overview-scroll";

#[derive(Debug, Clone, Default)]
pub(super) struct State {
    owner: Option<String>,
    more_owners: bool,
    more_running: bool,
    progress: bool,
    toggled: HashSet<String>,
}

pub(super) fn approvals(root: &Root) -> impl Iterator<Item = &PendingApprovalView> {
    let work = root.app.selected_work();
    root.app
        .visible_approvals()
        .iter()
        .filter(move |item| work.is_some_and(|w| workdesk::approval_for(w, item)))
}

fn current(root: &Root, scope: Scope) -> bool {
    scope == Scope::current(root) && get(root).tab == Tab::Overview
}

fn surface() -> El {
    let t = tokens::tokens();
    col()
        .w_full()
        .min_w(0.0)
        .px(14.0)
        .py(tokens::S3)
        .radius(tokens::RADIUS_LG)
        .border(1.0, t.separator)
        .fill(t.card)
}

fn label(value: &str) -> El {
    text(value)
        .font(TextStyle::new(13.0, 600.0).lh(19.0))
        .color(tokens::tokens().text)
}

fn detail(value: &str) -> El {
    text(value)
        .font(TextStyle::new(13.0, 400.0).lh(19.0))
        .color(tokens::tokens().text_secondary)
        .w_full()
        .wrap_anywhere()
}

fn action(element: El, name: &str) -> El {
    let t = tokens::tokens();
    element
        .role("button")
        .label(name)
        .focusable(true)
        .focus_ring(1.5, 1.0, t.accent)
        .hover(t.text.alpha(0.04))
        .press(t.press_overlay)
}

fn dot(color: Color) -> El {
    el().size(8.0, 8.0).radius(4.0).fill(color)
}

fn goal(work: &WorkRecord) -> El {
    let t = tokens::tokens();
    let goal = match work.prompt.trim() {
        "" => work.title.trim(),
        value => value,
    };
    let (headline, note) = goal.split_once('\n').unwrap_or((goal, ""));
    let mut card = surface()
        .key("swarm-goal")
        .gap(3.0)
        .child(
            text("目标")
                .font(TextStyle::new(11.0, 600.0).lh(16.0))
                .color(t.text_secondary),
        )
        .child(
            text(headline)
                .font(tokens::section())
                .color(t.text)
                .w_full()
                .wrap_anywhere()
                .max_lines(3)
                .selectable(true),
        );
    if !note.trim().is_empty() {
        card = card.child(detail(note.trim()).max_lines(2).selectable(true));
    }
    card
}

fn lead_button(button: El, scope: Scope) -> El {
    action(button.key("swarm-lead"), "查看协调者").on_press(move |r: &mut Root, tx: &mut Tx| {
        if current(r, scope) {
            open_member(r, tx, "coordinator");
        }
    })
}

fn starting(lead: Option<&Entry<'_>>, scope: Scope) -> El {
    let t = tokens::tokens();
    let mut intro = col()
        .key("swarm-starting")
        .w_full()
        .items_center()
        .py(tokens::S8)
        .gap(tokens::S3);
    if let Some(lead) = lead {
        intro = intro.child(lead.avatar.view(lead.member.status, 56.0));
    }
    intro = intro
        .child(text("正在准备分工").font(tokens::title()).color(t.text))
        .child(
            detail("协调者会拆分目标，分配给团队成员。\n分工确定后，进展会显示在这里。")
                .align(Align::Center)
                .max_w(322.0),
        );
    if let Some(lead) = lead {
        let link = row()
            .items_center()
            .gap(tokens::S1)
            .px(tokens::S2)
            .h(28.0)
            .radius(tokens::RADIUS_SM)
            .child(widgets::caption("查看协调者").color(t.accent_text))
            .child(icons::icon("chevron-right", 14.0, t.accent_text));
        let mut link = lead_button(link, scope);
        if let Some(note) = lead.activity.as_deref().or(lead.brief.as_deref()) {
            link = link.help(note);
        }
        intro = intro.child(link);
    }
    intro
}

fn attention(root: &Root, scope: Scope) -> Option<El> {
    let t = tokens::tokens();
    let mut items = approvals(root).peekable();
    items.peek()?;
    let mut card = surface()
        .key("swarm-approvals")
        .gap(tokens::S2)
        .border(1.0, t.card.mix(t.warn, 0.45))
        .child(
            row()
                .items_center()
                .gap(tokens::S2)
                .child(dot(t.warn))
                .child(label("需要你审批")),
        );
    for item in items {
        let id = item.approval_id.clone();
        let reason = match item.reason.trim() {
            "Shell command may modify workspace state" => "命令可能修改工作区",
            reason if !reason.is_empty() && !reason.starts_with(['{', '[']) => reason,
            _ => "请确认是否允许下一步操作",
        };
        let line = row()
            .key(format!("swarm-approval-{id}"))
            .w_full()
            .min_w(0.0)
            .items_center()
            .gap(tokens::S2)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.card.mix(t.warn, 0.055))
            .child(
                label(reason)
                    .min_w(0.0)
                    .grow(1.0)
                    .wrap_anywhere()
                    .max_lines(2),
            )
            .child(widgets::caption("查看审批").color(t.warn))
            .child(icons::icon("chevron-right", 14.0, t.warn));
        card = card.child(
            action(line, &format!("查看审批，{reason}"))
                .disabled(!online(root))
                .on_press(move |r: &mut Root, tx: &mut Tx| {
                    if current(r, scope) && online(r) && approvals(r).any(|a| a.approval_id == id) {
                        shell::show_panel(r, RightTab::Approvals);
                        tx.scroll_center_in("approvals-tab", format!("approval-{id}"));
                    }
                }),
        );
    }
    Some(card)
}

fn outcome(board: &SwarmBoard, scope: Scope, width: f32) -> Option<El> {
    let t = tokens::tokens();
    let (heading, color) = match board.state.phase {
        SwarmPhase::Completed => ("交付结果", t.success),
        SwarmPhase::Revising => ("核验意见", t.warn),
        SwarmPhase::Blocked => ("任务受阻", t.warn),
        SwarmPhase::Failed => ("执行失败", t.error),
        SwarmPhase::Cancelled => ("已取消", t.text_tertiary),
        _ => return None,
    };
    let summary = board.state.summary.as_deref().and_then(report_source)?;
    let mut card = surface()
        .key("swarm-outcome")
        .gap(tokens::S1)
        .child(
            row()
                .items_center()
                .gap(tokens::S2)
                .child(dot(color))
                .child(label(heading)),
        )
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .max_h(100.0)
                .clip_fade(0.0, 0.0, 0.0, 0.0)
                .child(super::markdown(0, &summary, (width - 28.0).max(1.0)).shrink_by(0.0)),
        );
    if let Some(post) = board.posts.iter().rev().find(|p| p.body.trim() == summary) {
        let seq = post.seq;
        card = action(card, &format!("在消息板中查看{heading}"))
            .child(widgets::caption("查看完整消息").color(t.accent_text))
            .on_press(move |r: &mut Root, tx: &mut Tx| {
                if current(r, scope) {
                    reveal_post(r, tx, seq);
                }
            });
    }
    Some(card)
}

fn filter_tile(scope: Scope, entry: Option<&Entry<'_>>, selected: bool) -> El {
    let t = tokens::tokens();
    let name = entry.map_or("全部", |e| &e.name);
    let id = entry.map(|e| e.member.name.clone());
    let icon = if let Some(e) = entry {
        e.avatar.view(e.member.status, 40.0)
    } else {
        el().size(40.0, 40.0)
            .center()
            .fill(if selected {
                t.accent_soft
            } else {
                t.sidebar_bg
            })
            .radius(tokens::RADIUS_PILL)
            .child(icons::icon(
                "swarm",
                22.0,
                if selected {
                    t.accent_text
                } else {
                    t.text_secondary
                },
            ))
    };
    let mut marker = el()
        .size(48.0, 48.0)
        .radius(tokens::RADIUS_PILL)
        .center()
        .child(icon);
    if selected {
        marker = marker.border(2.0, t.accent);
    }
    let tile = col()
        .key(format!("swarm-filter-{}", id.as_deref().unwrap_or("all")))
        .items_center()
        .gap(3.0)
        .w(56.0)
        .radius(tokens::RADIUS_MD)
        .checked(selected)
        .child(marker)
        .child(
            text(name)
                .font(TextStyle::new(11.0, 400.0).lh(16.0))
                .color(if selected { t.text } else { t.text_secondary })
                .max_w(54.0)
                .truncate()
                .help_when_truncated(name),
        );
    action(tile, &format!("筛选分工，{name}")).on_press(move |r: &mut Root, tx: &mut Tx| {
        if current(r, scope) {
            edit(r).overview.owner = id.clone();
            tx.scroll_to_instant(SCROLL, 0.0, 0.0);
        }
    })
}

fn roster(team: &[Entry<'_>], state: &State, owner: Option<&Entry<'_>>, scope: Scope) -> El {
    let mut body = col()
        .w_full()
        .gap(tokens::S3)
        .pt(tokens::S3)
        .child(label("团队"));
    if let Some(lead) = team
        .iter()
        .find(|e| e.member.role == SwarmRole::Coordinator)
    {
        let note = lead
            .activity
            .as_deref()
            .or(lead.brief.as_deref())
            .unwrap_or(status(lead.member.status).0);
        let line = row()
            .w_full()
            .min_w(0.0)
            .items_center()
            .gap(tokens::S3)
            .padding(10.0)
            .radius(tokens::RADIUS_MD)
            .fill(tokens::tokens().card)
            .border(1.0, tokens::tokens().separator)
            .child(lead.avatar.view(lead.member.status, 48.0))
            .child(
                col()
                    .min_w(0.0)
                    .grow(1.0)
                    .gap(tokens::S1)
                    .child(label(&lead.name))
                    .child(detail(note).max_lines(2)),
            );
        body = body.child(lead_button(line, scope));
    }
    let mut crew: Vec<_> = team
        .iter()
        .filter(|e| e.member.role != SwarmRole::Coordinator && e.member.status != Status::Cancelled)
        .collect();
    if crew.is_empty() {
        return body;
    }
    let count = crew.len();
    if count > 6 && !state.more_owners {
        crew.truncate(5);
        if let Some(owner) = owner
            && !crew.iter().any(|e| e.member.name == owner.member.name)
        {
            crew[4] = owner;
        }
    }
    let mut tiles = row()
        .w_full()
        .flex_wrap()
        .gap(tokens::S2)
        .child(filter_tile(scope, None, owner.is_none()));
    for entry in crew {
        let selected = owner.is_some_and(|e| e.member.name == entry.member.name);
        tiles = tiles.child(filter_tile(scope, Some(entry), selected));
    }
    if count > 6 {
        let title = if state.more_owners {
            "收起".to_string()
        } else {
            format!("+{}", count - 5)
        };
        tiles = tiles.child(
            action(
                row()
                    .key("swarm-more-owners")
                    .center()
                    .size(48.0, 48.0)
                    .radius(tokens::RADIUS_PILL)
                    .fill(tokens::tokens().sidebar_bg)
                    .expanded(state.more_owners)
                    .child(label(&title)),
                "显示或收起其他成员",
            )
            .on_press(move |r: &mut Root, _: &mut Tx| {
                if current(r, scope) {
                    edit(r).overview.more_owners = !get(r).overview.more_owners;
                }
            }),
        );
    }
    body.child(tiles)
}

pub(super) fn view(root: &Root, board: &SwarmBoard, width: f32) -> El {
    let scope = Scope::current(root);
    let state = &get(root).overview;
    let mut body = col()
        .key(SCROLL)
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .pt(tokens::S4)
        .pb(tokens::S6)
        .gap(tokens::S3)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let Some(work) = root.app.selected_work() else {
        return body;
    };
    let mut team: Vec<_> = board
        .state
        .members
        .iter()
        .map(|m| Entry::new(root, board, m))
        .collect();
    team.sort_by_key(|e| streams::order(e.member.status));
    let owner = team.iter().find(|e| {
        Some(&e.member.name) == state.owner.as_ref() && e.member.status != Status::Cancelled
    });
    let has_assignment = team.iter().any(|e| e.member.role == SwarmRole::Worker);
    let needs = attention(root, scope);
    let onboarding = !has_assignment
        && board.state.phase == SwarmPhase::Planning
        && matches!(work.status, WorkStatus::Queued | WorkStatus::Running)
        && needs.is_none()
        && board.posts.is_empty();
    if onboarding {
        let single = match team.as_slice() {
            [lead] if lead.member.role == SwarmRole::Coordinator => Some(lead),
            _ => None,
        };
        body = body.child(starting(single, scope));
        if single.is_some() {
            return body;
        }
    } else {
        body = body.child(goal(work));
        if let Some(card) = outcome(board, scope, width) {
            body = body.child(card);
        }
        if let Some(e) = owner {
            let clear = row()
                .key("swarm-clear-owner")
                .items_center()
                .gap(tokens::S2)
                .w_full()
                .min_w(0.0)
                .py(tokens::S1)
                .child(e.avatar.view(e.member.status, 24.0))
                .child(label(&e.name).grow(1.0).min_w(0.0).truncate())
                .child(widgets::caption("查看全部"))
                .child(icons::icon("x", 14.0, tokens::tokens().text_secondary));
            body = body.child(action(clear, "清除成员筛选").on_press(
                move |r: &mut Root, _: &mut Tx| {
                    if current(r, scope) {
                        edit(r).overview.owner = None;
                    }
                },
            ));
        }
        let entries: Vec<_> = team
            .iter()
            .filter(|e| {
                e.member.role != SwarmRole::Coordinator
                    && owner.is_none_or(|who| e.member.name == who.member.name)
                    && (e.member.role != SwarmRole::Verifier
                        || e.member.status != Status::Queued
                        || owner.is_some())
            })
            .collect();
        body = streams::plan(body, &entries, state, scope, width, needs);
    }
    if !team.is_empty() {
        body = body.child(roster(&team, state, owner, scope));
    }
    body
}
