use super::{
    Root, Scope, Status, SwarmPhase, Tab, WorkStatus, current_board, edit, feed, get, graph,
    members, online, overview, select, supported,
};
use crate::app::ConnPhase;
use crate::ui::{motion, tokens, widgets};
use openo1_protocol::SwarmBoard;
use rune::{Color, Cycle, El, TextStyle, Tx, col, el, row, text};

fn connection(root: &Root, board: Option<&SwarmBoard>) -> El {
    let t = tokens::tokens();
    let ui = get(root);
    let (label, color) = if !online(root) {
        if root.app.conn.phase == ConnPhase::Connecting || root.app.conn.resync_pending.is_some() {
            ("重新连接", t.warn)
        } else {
            ("离线", t.text_tertiary)
        }
    } else if !supported(root) {
        ("不可用", t.text_tertiary)
    } else if ui.failed {
        ("同步失败", t.warn)
    } else if board.is_none() || ui.stale {
        ("同步中", t.text_tertiary)
    } else if board.is_some_and(|b| {
        matches!(
            b.state.phase,
            SwarmPhase::Completed
                | SwarmPhase::Blocked
                | SwarmPhase::Failed
                | SwarmPhase::Cancelled
        )
    }) || root.app.selected_work().is_some_and(|work| {
        matches!(
            work.status,
            WorkStatus::Completed | WorkStatus::Failed | WorkStatus::Cancelled
        )
    }) {
        ("已结束", t.text_tertiary)
    } else if root.app.selected_work().is_some_and(|w| {
        matches!(
            w.status,
            WorkStatus::Paused | WorkStatus::InterruptedResumable
        )
    }) {
        ("已暂停", t.text_secondary)
    } else {
        ("实时", t.success)
    };
    let mut dot = el().size(6.0, 6.0).radius(3.0).fill(color);
    if label == "实时" && !tokens::display_preferences().reduced_motion() {
        dot = dot.cycle(Cycle {
            period: 2.4,
            phase: 0.0,
            fps: 12.0,
            still: 1.0,
            stops: &[(0.0, 1.0), (0.48, 0.55), (1.0, 1.0)],
        });
    }
    row()
        .key("swarm-connection")
        .role("status")
        .label(label)
        .items_center()
        .gap(6.0)
        .child(dot)
        .child(text(label).font(tokens::caption()).color(t.text_secondary))
}

fn tab_number(count: u64, badge: bool, color: Color) -> El {
    let number = text(count.to_string())
        .font(tokens::tabular(
            TextStyle::new(if badge { 11.0 } else { 12.0 }, 500.0).lh(16.0),
        ))
        .color(color);
    if badge {
        row()
            .h(16.0)
            .min_w(16.0)
            .px(4.0)
            .center()
            .radius(8.0)
            .fill(tokens::tokens().separator)
            .child(number)
    } else {
        number
    }
}

fn tabs(root: &Root, board: Option<&SwarmBoard>, width: f32) -> El {
    let scope = Scope::current(root);
    let t = tokens::tokens();
    let mut strip = row()
        .role("tablist")
        .label("团队协作")
        .focus_group()
        .min_w(0.0)
        .w(width)
        .gap(if width < 302.0 { 12.0 } else { 20.0 });
    let needs = overview::approvals(root).count() as u64;
    for (tab, label, key, count) in [
        (
            Tab::Overview,
            "概览",
            "swarm-overview",
            (needs > 0).then_some(needs),
        ),
        (
            Tab::Posts,
            "消息板",
            "swarm-posts",
            board.map(|b| b.state.head_seq),
        ),
        (
            Tab::Members,
            "成员",
            "swarm-members",
            board.map(|b| {
                b.state
                    .members
                    .iter()
                    .filter(|m| m.status != Status::Cancelled)
                    .count() as u64
            }),
        ),
        (Tab::Graph, "关系图", "swarm-graph", None),
    ] {
        let selected = get(root).tab == tab;
        let color = if selected { t.text } else { t.text_secondary };
        let mut line = row().items_center().h(32.0).gap(5.0).child(
            text(label)
                .color(color)
                .font(TextStyle::new(13.0, 500.0).lh(19.0)),
        );
        if let Some(n) = count {
            line = line.child(tab_number(n, tab == Tab::Overview, color));
        }
        let mut underline = el().h(2.0).w_full();
        if selected {
            underline = underline.fill(t.text);
        }
        strip = strip.child(
            col()
                .key(key)
                .role("tab")
                .label(label)
                .checked(selected)
                .focusable(true)
                .focus_selected(selected)
                .focus_ring(1.5, 1.0, t.accent)
                .h(34.0)
                .hover(t.text.alpha(0.035))
                .press(t.press_overlay)
                .child(line)
                .child(underline)
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    if scope == Scope::current(root) && tab != get(root).tab {
                        select(root, tx, tab);
                    }
                }),
        );
    }
    strip
}

fn notice(root: &Root, cached: bool) -> Option<El> {
    let scope = Scope::current(root);
    let ui = get(root);
    let (message, retry) = if !online(root) {
        (
            if cached {
                "连接恢复前，仅显示上次同步的记录。"
            } else {
                "连接恢复后即可查看团队记录。"
            },
            false,
        )
    } else if !supported(root) {
        ("请更新本机服务后再查看团队记录。", false)
    } else if ui.failed {
        ("团队记录未能同步。", true)
    } else if !cached {
        ("正在读取团队记录…", false)
    } else {
        return None;
    };
    let mut line = row()
        .min_w(0.0)
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .py(tokens::S2)
        .child(
            widgets::caption(message)
                .role("status")
                .min_w(0.0)
                .grow(1.0)
                .wrap_anywhere(),
        );
    if retry {
        line = line.child(
            widgets::button_tx("重试", widgets::Tone::Secondary, move |r, tx| {
                if scope == Scope::current(r) && !get(r).pending && online(r) && supported(r) {
                    edit(r).retry = true;
                    tx.request_poll();
                }
            })
            .key("swarm-refresh")
            .disabled(ui.pending),
        );
    }
    Some(line)
}

pub(in crate::ui) fn view(root: &Root, width: f32, focused: bool) -> El {
    let board = current_board(root);
    let title = root
        .app
        .selected_work()
        .map(|work| work.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or("未命名任务");
    let inset = if width <= 420.0 { 14.0 } else { 16.0 };
    let measure = (width - 2.0 * inset).clamp(1.0, 760.0);
    let mut panel = col()
        .key("swarm-panel")
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .items_center()
        .child(
            row()
                .h(42.0)
                .w(measure)
                .gap(tokens::S3)
                .items_center()
                .child(
                    text(title)
                        .key("swarm-work-title")
                        .font(TextStyle::new(14.0, 600.0).lh(20.0))
                        .color(tokens::tokens().text)
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate()
                        .help_when_truncated(title),
                )
                .child(connection(root, board)),
        )
        .child(tabs(root, board, measure))
        .child(widgets::divider());
    if let Some(message) = notice(root, board.is_some()) {
        panel = panel.child(message.w(measure));
    }
    if let Some(board) = board {
        let (key, body) = match get(root).tab {
            Tab::Overview => ("swarm-plan", overview::view(root, board, measure)),
            Tab::Posts => ("swarm-feed", feed::view(root, board, measure)),
            Tab::Members => ("swarm-roster", members::view(root, board, measure, focused)),
            Tab::Graph => ("swarm-map", graph::view(root, board, measure)),
        };
        panel = panel.child(motion::page(
            col()
                .key(key)
                .role("tabpanel")
                .w(measure)
                .min_w(0.0)
                .min_h(0.0)
                .grow(1.0)
                .child(body),
        ));
    }
    panel
}
