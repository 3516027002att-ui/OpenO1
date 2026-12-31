use super::replay::{Action, Player, complete};
use super::{Root, Scope, Tx, active, edit, get, online, supported};
use crate::ui::{icons, motion, tokens, widgets};
use openo1_protocol::SwarmBoard;
use rune::{El, Key, Phase, Shape, col, el, row, text};

pub(super) fn apply(root: &mut Root, tx: &mut Tx, scope: Scope, action: Action) {
    if !active(root, scope) {
        return;
    }
    let ui = edit(root);
    if let Some(board) = ui.board.as_deref() {
        ui.graph.player.apply(board, action);
        if ui.graph.player.playing {
            tx.request_poll();
        } else {
            tx.cancel_wake(super::REPLAY_WAKE);
        }
    }
}

fn transport(scope: Scope, id: &'static str, label: &str, action: Action, enabled: bool) -> El {
    let t = tokens::tokens();
    let ink = if enabled { t.text } else { t.text.alpha(0.32) };
    let glyph = match id {
        "start" => el().size(16.0, 16.0).shape(
            Shape::new()
                .rect([2.0, 3.0, 1.6, 10.0], ink)
                .fill([[13.0, 3.0], [5.0, 8.0], [13.0, 13.0]], ink),
        ),
        "pause" => el().size(16.0, 16.0).shape(
            Shape::new()
                .rounded_rect([4.0, 3.0, 2.5, 10.0], 0.8, ink)
                .rounded_rect([9.5, 3.0, 2.5, 10.0], 0.8, ink),
        ),
        "prev" => icons::icon("chevron-left", 16.0, ink),
        "next" => icons::icon("chevron-right", 16.0, ink),
        _ => icons::icon("run", 16.0, ink),
    };
    let primary = matches!(action, Action::Toggle);
    let button = el()
        .key(format!(
            "swarm-replay-{}",
            if primary { "play" } else { id }
        ))
        .role("button")
        .label(label)
        .help(label)
        .focusable(enabled)
        .disabled(!enabled)
        .size(28.0, 28.0)
        .radius(tokens::RADIUS_SM)
        .center()
        .child(glyph)
        .hover(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .on_press(move |root: &mut Root, tx: &mut Tx| apply(root, tx, scope, action));
    if primary {
        button.fill(t.sidebar_bg)
    } else {
        button
    }
}

fn slider(scope: Scope, at: usize, total: usize, enabled: bool) -> El {
    let t = tokens::tokens();
    let ratio = if total <= 1 {
        1.0
    } else {
        (at - 1) as f32 / (total - 1) as f32
    };
    let color = if enabled { t.accent } else { t.text_tertiary };
    let max = total.max(1);
    el().key("swarm-replay-slider")
        .role("slider")
        .label("按消息跳转")
        .a11y_value(format!("第 {at} 条，共 {total} 条"))
        .range_value(at.max(1) as f64, 1.0, max as f64)
        .range_step(1.0)
        .grow(1.0)
        .min_w(36.0)
        .h(28.0)
        .shape_with(move |[w, _], _| {
            let span = (w - 12.0).max(1.0);
            Shape::new()
                .rounded_rect([6.0, 12.5, span, 3.0], 1.5, t.bg.mix(t.text, 0.15))
                .rounded_rect([6.0, 12.5, span * ratio, 3.0], 1.5, color)
                .rounded_rect([span * ratio, 8.0, 12.0, 12.0], 6.0, color)
        })
        .on_step(move |r: &mut Root, delta, tx| apply(r, tx, scope, Action::Step(delta)))
        .on_step_limit(move |r: &mut Root, end, tx| {
            apply(r, tx, scope, Action::Seek(if end { max } else { 1 }))
        })
        .on_set_value(move |r: &mut Root, value, tx| {
            apply(r, tx, scope, Action::Seek(value.round() as usize))
        })
        .on_drag(move |r: &mut Root, d, tx| {
            if !enabled || !active(r, scope) {
                return;
            }
            if matches!(d.phase, Phase::Down) {
                d.data = get(r).graph.player.cursor.unwrap_or_default() as f32;
            }
            let action = if d.cancelled() {
                if d.data == 0.0 {
                    Action::Live
                } else {
                    Action::Seek(d.data as usize)
                }
            } else {
                let fraction = ((d.x - 6.0) / (d.w - 12.0).max(1.0)).clamp(0.0, 1.0);
                Action::Seek(1 + (fraction * (max - 1) as f32).round() as usize)
            };
            apply(r, tx, scope, action);
            tx.instant();
        })
        .on_key(move |r: &mut Root, key, tx| {
            if enabled && key.mods.is_empty() && matches!(&key.key,Key::Text(c) if c==" ") {
                apply(r, tx, scope, Action::Toggle);
                return true;
            }
            false
        })
        .focusable(enabled)
        .disabled(!enabled)
}

fn option(scope: Scope, id: &str, label: &str, help: &str, action: Action) -> El {
    let t = tokens::tokens();
    el().key(format!("swarm-replay-{id}"))
        .role("button")
        .label(format!("{label}，{help}"))
        .focusable(true)
        .help(help)
        .px(tokens::S2)
        .h(28.0)
        .center()
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .child(
            text(label)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary),
        )
        .on_press(move |r: &mut Root, tx: &mut Tx| apply(r, tx, scope, action))
}

fn view_modes(root: &Root, scope: Scope) -> El {
    let network = get(root).graph.network;
    let mut tabs = row()
        .role("tablist")
        .label("关系图类型")
        .focus_group()
        .fill(tokens::tokens().sidebar_bg)
        .radius(tokens::RADIUS_MD)
        .padding(2.0);
    for (value, key, name) in [
        (false, "swarm-team-map", "分工图"),
        (true, "swarm-mentions", "提及网络"),
    ] {
        let chosen = network == value;
        let mut item = widgets::tab_chip_tx(name, chosen, move |r, tx| {
            if active(r, scope) && get(r).graph.network != value {
                edit(r).graph.network = value;
                tx.scroll_to_instant(super::SCROLL, 0.0, 0.0);
            }
        })
        .key(key)
        .focus_selected(chosen)
        .px(tokens::S2)
        .radius(tokens::RADIUS_SM);
        if chosen {
            item = item.fill(tokens::tokens().card)
        }
        tabs = tabs.child(item);
    }
    tabs
}

pub(super) fn bar(root: &Root, board: &SwarmBoard, scope: Scope) -> El {
    let ui = get(root);
    let player: &Player = &ui.graph.player;
    let ready = complete(board) && !board.posts.is_empty();
    let total = board.state.head_seq as usize;
    let at = player.position(board);
    let i = at.unwrap_or(total);
    let live = online(root) && supported(root) && !ui.stale && !ui.failed;
    let label = if live { "实时" } else { "最新" };
    let mut controls = col().w_full().min_w(0.0).gap(tokens::S1);
    if total > 0 {
        let play = if player.playing {
            ("pause", "暂停回放")
        } else {
            ("play", "播放消息")
        };
        controls = controls.child(
            row()
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(tokens::S1)
                .child(transport(
                    scope,
                    "start",
                    "回到第一条",
                    Action::Seek(1),
                    ready,
                ))
                .child(transport(
                    scope,
                    "prev",
                    "上一条消息",
                    Action::Step(-1),
                    ready && i > 1,
                ))
                .child(transport(
                    scope,
                    play.0,
                    play.1,
                    Action::Toggle,
                    ready && total > 1,
                ))
                .child(transport(
                    scope,
                    "next",
                    "下一条消息",
                    Action::Step(1),
                    ready && i < total,
                ))
                .child(slider(scope, i, total, ready && total > 1))
                .child(
                    widgets::chip_tx(label, at.is_none(), move |r, tx| {
                        apply(r, tx, scope, Action::Live)
                    })
                    .key("swarm-replay-live")
                    .px(tokens::S2)
                    .help("结束回放，跟随最新记录")
                    .disabled(!ready),
                ),
        );
    }
    let count = if let Some(i) = at {
        format!("回放 {i}/{total}")
    } else {
        format!("{total} 条消息")
    };
    let mut settings = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .flex_wrap()
        .gap(tokens::S1)
        .child(view_modes(root, scope))
        .child(
            widgets::caption(&count)
                .font(tokens::tabular(tokens::caption()))
                .grow(1.0),
        );
    if ready && total > 1 {
        let pacing = if player.original_gaps {
            "原间隔"
        } else {
            "等间隔"
        };
        settings = settings
            .child(option(
                scope,
                "pacing",
                pacing,
                "切换等间隔与原消息间隔",
                Action::Pacing,
            ))
            .child(option(
                scope,
                "speed",
                &format!("{}×", player.speed()),
                "切换速度，0.5× 至 8×",
                Action::Speed,
            ));
    }
    controls = controls.child(settings);
    if total > 0 && !ready {
        let note = if !live || ui.failed {
            "记录未齐，完整同步后可以回放"
        } else {
            "正在补齐历史消息，完成后可以回放"
        };
        controls = controls.child(widgets::caption(note).role("status").wrap_anywhere());
    }
    controls
}
