use super::layout::{self, Layout, NODE_H, Point};
use super::replay::Edge;
use super::{Graph, MAP, Root, SCROLL, Status, SwarmRole, Tx, active, edit, get, node_key, select};
use crate::ui::{tokens, widgets};
use rune::{
    Align, Color, Cursor, Curve, Easing, El, LineCap, Path, Phase, Shape, TextStyle, Transition,
    col, el, row, text,
};
use std::{cell::Cell, f32::consts::TAU, rc::Rc};

const MAP_HEIGHT: f32 = 400.0;

fn controls(graph: &Graph<'_>, layout: &Layout, order: &[usize], width: f32) -> El {
    let scope = graph.scope;
    let mut bar = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S1)
        .flex_wrap();
    let n = order.len();
    let note = if graph.frame.replay {
        format!("{n} 位参与者 · 仅回放消息")
    } else if graph.state.network {
        format!("{n} 位成员 · {} 组提及", graph.frame.edges.len())
    } else {
        let done = graph
            .board
            .state
            .members
            .iter()
            .filter(|m| m.role == SwarmRole::Worker && m.status == Status::Completed)
            .count();
        let total = graph
            .board
            .state
            .members
            .iter()
            .filter(|m| m.role == SwarmRole::Worker)
            .count();
        if total == 0 {
            "等待分工".to_owned()
        } else {
            format!("已完成 {done}/{total} 项分工")
        }
    };
    bar = bar.child(
        widgets::caption(&note)
            .font(tokens::tabular(tokens::caption()))
            .grow(1.0),
    );
    if graph.state.network && !graph.frame.replay {
        let hide = graph.state.hide_inactive;
        return bar.child(
            widgets::chip_tx("仅看有互动的成员", hide, move |r, tx| {
                if active(r, scope) {
                    edit(r).graph.hide_inactive = !hide;
                    edit(r).graph.selected = None;
                    tx.scroll_to_instant(SCROLL, 0.0, 0.0);
                }
            })
            .key("swarm-graph-active")
            .px(tokens::S2),
        );
    }
    if layout.max_zoom > 0 {
        let zoom = graph.state.zoom.min(layout.max_zoom);
        let center = graph
            .selected
            .and_then(|i| order.iter().position(|&item| item == i))
            .unwrap_or_default();
        for (name, id, help, target) in [
            ("−", "out", "缩小分工图", zoom.saturating_sub(1)),
            ("适应", "fit", "显示全部分工", 0),
            ("＋", "in", "放大分工图", (zoom + 1).min(layout.max_zoom)),
        ] {
            bar = bar.child(
                widgets::button_tx(name, widgets::Tone::Ghost, move |r, tx| {
                    if active(r, scope) {
                        set_zoom(r, tx, target, center, n, width);
                    }
                })
                .label(help)
                .help(help)
                .key(format!("swarm-zoom-{id}"))
                .px(tokens::S2)
                .disabled(target == zoom),
            );
        }
    }
    bar
}

fn node(graph: &Graph<'_>, i: usize, content: El, [x, y]: Point, [w, h]: Point) -> El {
    let scope = graph.scope;
    let id = graph.board.state.members[i].name.clone();
    let label = graph.label(i);
    content
        .key(node_key(i))
        .size(w, h)
        .absolute(x - w / 2.0, y - h / 2.0)
        .role("button")
        .label(format!("{label}，查看分工"))
        .help(label)
        .focusable(true)
        .checked(graph.selected == Some(i))
        .press_on_return()
        .on_press(move |r: &mut Root, tx: &mut Tx| select(r, tx, scope, &id))
}

fn portrait(graph: &Graph<'_>, i: usize, size: f32) -> El {
    let entry = &graph.entries[i];
    let face = if graph.frame.replay {
        entry.avatar.portrait(size)
    } else {
        entry.avatar.view(entry.member.status, size)
    };
    face.a11y_hidden()
}

fn guides(layout: &Layout, y: f32) -> Shape {
    let t = tokens::tokens();
    let ink = t.card.mix(t.accent, 0.25);
    let mut shape = Shape::new();
    let x = layout.width * 0.5;
    for &[rx, ry] in &layout.rings {
        let steps = ((rx.max(ry) * 0.5) as usize).clamp(48, 160);
        let points = (0..=steps)
            .map(|i| {
                let (s, c) = (0.18 + (TAU - 0.66) * i as f32 / steps as f32).sin_cos();
                [x + c * rx, y + s * ry]
            })
            .collect::<Vec<_>>();
        shape = shape.stroke(points, 1.25, ink);
    }
    if layout.rings.is_empty() && layout.centers.len() >= 2 {
        let first = layout.centers[0];
        for peer in &layout.centers[1..] {
            let path = Path::new()
                .move_to([first[0], y])
                .quad_to([(first[0] + peer[0]) * 0.5, y - 32.0], [peer[0], y]);
            shape = shape.stroke_path(&path, 1.25, LineCap::Round, ink);
        }
    }
    shape
}

fn team(graph: &Graph<'_>, layout: &Layout, order: &[usize]) -> (Shape, Vec<El>) {
    let t = tokens::tokens();
    let [w, h] = layout.node;
    let status = w >= 56.0 && h >= 71.0;
    let named = w >= 44.0 && h >= 40.0;
    let compact = h < 54.0;
    let line_height = if compact { 16.0 } else { 18.0 };
    let second_line = w >= 138.0 && h >= 118.0;
    let lines = if second_line { 2 } else { 1 };
    let labels = if status {
        line_height * lines as f32 + 17.0
    } else if named {
        line_height
    } else {
        0.0
    };
    let diameter = (h - labels).min(w).min(64.0);
    let shape = guides(layout, (layout.height - labels) * 0.5);
    let mut nodes = Vec::with_capacity(order.len());
    for (&i, &center) in order.iter().zip(&layout.centers) {
        let member = graph.entries[i].member;
        let lead = member.role == SwarmRole::Coordinator;
        let selected = graph.selected == Some(i);
        let current = graph.active_message(i);
        let gap = if compact { 6.0 } else { 8.0 };
        let size = (diameter - gap).min(if lead { 56.0 } else { 44.0 });
        let mut halo = el()
            .size(size + gap, size + gap)
            .radius(tokens::RADIUS_PILL)
            .fill(t.card)
            .center()
            .child(portrait(graph, i, size));
        if selected {
            halo = halo
                .border(2.5, t.accent_text)
                .fill(t.card.mix(t.accent, 0.18));
        } else if current {
            halo = halo.border(1.5, t.accent);
        } else {
            halo = halo.border(1.5, Color::TRANSPARENT);
        }
        halo = halo
            .group_border(t.accent)
            .group_fill(t.card.mix(t.accent, 0.18));
        let mut cell = col()
            .center()
            .hover_group()
            .cursor(Cursor::Pointer)
            .radius(tokens::RADIUS_LG)
            .child(
                el().size(diameter, diameter)
                    .center()
                    .fill(t.card)
                    .radius(tokens::RADIUS_PILL)
                    .child(halo),
            );
        if named {
            let title = graph.title(i);
            let color = if selected { t.accent_text } else { t.text };
            let mut label = text(title)
                .font(
                    TextStyle::new(
                        if compact || w < 80.0 { 12.0 } else { 13.0 },
                        if lead || selected { 600.0 } else { 500.0 },
                    )
                    .lh(line_height),
                )
                .color(color)
                .group_color(t.accent_text)
                .max_w(w - 4.0)
                .align(Align::Center);
            label = if second_line {
                label.wrap_anywhere().max_lines(lines)
            } else {
                label.truncate()
            };
            let mut caption = col()
                .items_center()
                .max_w(w)
                .px(2.0)
                .h(labels)
                .fill(t.card)
                .radius(tokens::S1)
                .child(label);
            if status {
                let (state, ink) = graph.member_state(i);
                let note = match graph.frame.post {
                    Some(p) if !graph.frame.replay && w >= 88.0 && p.sender == member.name => {
                        format!("发出 · {state}")
                    }
                    Some(p)
                        if !graph.frame.replay
                            && w >= 88.0
                            && p.recipients.contains(&member.name) =>
                    {
                        format!("收到 · {state}")
                    }
                    _ => state.to_owned(),
                };
                caption =
                    caption.child(widgets::caption(&note).color(ink).max_w(w - 4.0).truncate());
            }
            cell = cell.child(caption);
        }
        nodes.push(node(graph, i, cell, center, layout.node));
    }
    (shape, nodes)
}

fn pill(graph: &Graph<'_>, i: usize, center: Point, width: f32) -> El {
    let t = tokens::tokens();
    let selected = graph.selected == Some(i);
    let marked = graph.active_message(i);
    let button = row()
        .items_center()
        .gap(tokens::S1)
        .px(tokens::S2)
        .radius(tokens::RADIUS_PILL)
        .fill(if selected {
            t.card.mix(t.accent, 0.16)
        } else {
            t.card
        })
        .border(
            if selected { 2.0 } else { 1.0 },
            if marked || selected {
                t.accent
            } else {
                t.bg.mix(t.text, 0.24)
            },
        )
        .hover(t.press_overlay)
        .child(portrait(graph, i, 20.0))
        .child(
            widgets::caption(&graph.entries[i].name)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .align(Align::Center)
                .truncate(),
        );
    node(graph, i, button, center, [width, NODE_H])
}

fn on_route(graph: &Graph<'_>, edge: &Edge) -> bool {
    let members = &graph.board.state.members;
    graph.frame.post.is_some_and(|post| {
        post.sender == members[edge.from].name && post.recipients.contains(&members[edge.to].name)
    })
}

fn boundary(center: Point, control: Point, [w, h]: Point) -> Point {
    let dx = control[0] - center[0];
    let dy = control[1] - center[1];
    let scale = 1.0 / (dx.abs() / w).max(dy.abs() / h).max(1.0);
    [center[0] + dx * scale, center[1] + dy * scale]
}

fn arrow(
    shape: Shape,
    a: Point,
    b: Point,
    half: Point,
    stroke: f32,
    color: Color,
) -> (Shape, Point) {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = dx.hypot(dy).max(1.0);
    let bend = (len * 0.16).min(30.0);
    let c = [
        (a[0] + b[0]) * 0.5 - bend * dy / len,
        (a[1] + b[1]) * 0.5 + bend * dx / len,
    ];
    let start = boundary(a, c, half);
    let end = boundary(b, c, half);
    let d = (end[0] - c[0]).hypot(end[1] - c[1]).max(1.0);
    let (x, y) = ((end[0] - c[0]) / d, (end[1] - c[1]) / d);
    let base = [end[0] - x * 7.0, end[1] - y * 7.0];
    let triangle = [
        end,
        [base[0] - y * 3.5, base[1] + x * 3.5],
        [base[0] + y * 3.5, base[1] - x * 3.5],
    ];
    let path = Path::new().move_to(start).quad_to(c, base);
    let mid = [
        (start[0] + 2.0 * c[0] + end[0]) * 0.25,
        (start[1] + 2.0 * c[1] + end[1]) * 0.25,
    ];
    (
        shape
            .stroke_path(&path, stroke, LineCap::Round, color)
            .fill(triangle, color),
        mid,
    )
}

fn routes(graph: &Graph<'_>, layout: &Layout, order: &[usize], mut drawing: El) -> El {
    let t = tokens::tokens();
    let mut centers = vec![[0.0; 2]; graph.board.state.members.len()];
    for (&i, &point) in order.iter().zip(&layout.centers) {
        centers[i] = point;
    }
    let half = [layout.node[0] * 0.5 + 3.0, NODE_H * 0.5 + 3.0];
    let mut edges = graph
        .frame
        .edges
        .iter()
        .filter(|e| graph.selected.is_none_or(|i| e.from == i || e.to == i))
        .collect::<Vec<_>>();
    let max = edges.iter().map(|e| e.count).max().unwrap_or(1);
    if graph.selected.is_none() && edges.len() > 32 {
        edges.sort_unstable_by_key(|e| std::cmp::Reverse((on_route(graph, e), e.count)));
        edges.truncate(32);
    }
    let mut normal = Shape::new();
    let mut latest = Shape::new();
    let mut occupied = Vec::<Point>::new();
    let mut labels = Vec::new();
    for edge in &edges {
        let fresh = on_route(graph, edge);
        let (src, dst) = (centers[edge.from], centers[edge.to]);
        let thickness = 1.0 + 2.6 * (edge.count as f32 / max as f32).sqrt();
        let ink = if fresh { &mut latest } else { &mut normal };
        let (shape, mid) = arrow(
            std::mem::take(ink),
            src,
            dst,
            half,
            thickness,
            if fresh {
                t.accent
            } else {
                t.text_secondary
                    .alpha(if graph.selected.is_some() { 0.68 } else { 0.42 })
            },
        );
        *ink = shape;
        if edge.count > 1
            && edges.len() <= 18
            && layout.centers.iter().all(|q| {
                (mid[0] - q[0]).abs() > half[0] + 14.0 || (mid[1] - q[1]).abs() > half[1] + 10.0
            })
            && occupied
                .iter()
                .all(|q| (mid[0] - q[0]).abs() > 36.0 || (mid[1] - q[1]).abs() > 18.0)
        {
            occupied.push(mid);
            labels.push(
                widgets::caption(&edge.count.to_string())
                    .key(format!("swarm-count-{}-{}", edge.from, edge.to))
                    .font(tokens::tabular(tokens::caption()))
                    .align(Align::Center)
                    .size(32.0, 18.0)
                    .absolute(mid[0] - 16.0, mid[1] - 9.0)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.bg)
                    .color(if fresh {
                        t.accent_text
                    } else {
                        t.text_secondary
                    })
                    .a11y_hidden(),
            );
        }
    }
    let layer = |shape: Shape| {
        el().a11y_hidden()
            .size(layout.width, layout.height)
            .absolute(0.0, 0.0)
            .shape(shape.view_box(layout.width, layout.height))
    };
    if !normal.is_empty() {
        drawing = drawing.child(layer(normal).key("swarm-graph-links"));
    }
    if !latest.is_empty()
        && let Some(post) = graph.frame.post
    {
        let mut beam = layer(latest).key(format!("swarm-graph-beam-{}", post.seq));
        if !tokens::display_preferences().reduced_motion() {
            beam = beam
                .transition(Transition::asymmetric(
                    Transition::draw(),
                    Transition::opacity(),
                ))
                .transition_motion(
                    Curve::tween(0.24, Easing::LINEAR),
                    Curve::tween(0.06, Easing::LINEAR),
                );
        }
        drawing = drawing.child(beam);
    }
    for label in labels {
        drawing = drawing.child(label);
    }
    drawing
}

fn set_zoom(root: &mut Root, tx: &mut Tx, level: u8, center: usize, count: usize, width: f32) {
    edit(root).graph.zoom = level;
    if level == 0 {
        tx.scroll_to_instant(SCROLL, 0.0, 0.0);
    } else {
        let target = layout::team(count, width, level);
        if let Some(&[x, y]) = target.centers.get(center) {
            tx.scroll_to_instant(
                MAP,
                x - width * 0.5,
                y - target.height.min(MAP_HEIGHT) * 0.5,
            );
        }
    }
}

fn viewport(graph: &Graph<'_>, layout: &Layout, width: f32, mut drawing: El) -> El {
    let limit = layout.max_zoom;
    if limit == 0 {
        return drawing;
    }
    let scope = graph.scope;
    let points = layout.centers.clone();
    let delta = Cell::new(0.0_f32);
    drawing = drawing.on_magnify(move |r: &mut Root, event, tx| {
        if !active(r, scope) || event.cancelled {
            return false;
        }
        let step = delta.get() + event.delta;
        if step.abs() < 0.15 {
            delta.set(step);
            tx.live_only();
            return true;
        }
        delta.set(0.0);
        let level = get(r).graph.zoom.min(limit);
        let target = if step > 0.0 {
            (level + 1).min(limit)
        } else {
            level.saturating_sub(1)
        };
        if target != level
            && let Some((center, _)) = points.iter().enumerate().min_by(|(_, a), (_, b)| {
                let distance = |p: &Point| (event.x - p[0]).hypot(event.y - p[1]);
                distance(a).total_cmp(&distance(b))
            })
        {
            set_zoom(r, tx, target, center, points.len(), width);
        }
        true
    });
    if graph.state.zoom == 0 {
        return drawing;
    }
    let offset = Rc::new(Cell::new([0.0_f32; 2]));
    let start = Rc::clone(&offset);
    let height = layout.height.min(MAP_HEIGHT);
    el().key(MAP)
        .w_full()
        .min_w(0.0)
        .h(height)
        .min_h(height)
        .scroll_xy()
        .on_scroll_offset(move |at| offset.set(at.offset))
        .child(drawing.cursor(Cursor::Grab).drag_threshold(5.0).on_drag(
            move |r: &mut Root, d, tx| {
                if !active(r, scope) {
                    return;
                }
                if matches!(d.phase, Phase::Down) {
                    d.set_data_xy(start.get());
                } else {
                    let [x, y] = d.data_xy();
                    let [dx, dy] = if d.cancelled() {
                        [0.0; 2]
                    } else {
                        [d.dx, d.dy]
                    };
                    tx.scroll_to_instant(MAP, x - dx, y - dy);
                }
                tx.live_only();
            },
        ))
}

pub(super) fn render(mut body: El, graph: &Graph<'_>, width: f32) -> El {
    let network = graph.state.network;
    let mut order = (0..graph.board.state.members.len()).collect::<Vec<_>>();
    order.sort_by_key(|&i| match graph.board.state.members[i].role {
        SwarmRole::Coordinator => 0,
        SwarmRole::Worker => 1,
        SwarmRole::Verifier => 2,
    });
    order.retain(|&i| graph.visible(i));
    let layout = if network {
        layout::network(order.len(), width)
    } else {
        layout::team(order.len(), width, graph.state.zoom)
    };
    body = body.child(controls(graph, &layout, &order, width));
    if order.is_empty() {
        return body
            .child(widgets::caption("还没有成员发言，关闭筛选可查看全部成员。").wrap_anywhere());
    }
    let scope = graph.scope;
    let (shape, nodes) = if network {
        let nodes = order
            .iter()
            .zip(&layout.centers)
            .map(|(&i, &p)| pill(graph, i, p, layout.node[0]))
            .collect();
        (Shape::new(), nodes)
    } else {
        team(graph, &layout, &order)
    };
    let mut drawing = el()
        .key("swarm-graph-drawing")
        .size(layout.width, layout.height)
        .min_w(layout.width)
        .min_h(layout.height)
        .on_background_press(move |r: &mut Root| {
            if active(r, scope) && get(r).graph.selected.is_some() {
                edit(r).graph.selected = None;
            }
        })
        .role("group")
        .focusable(true)
        .label("关系图，左右键逐条查看消息，空格播放或暂停");
    if !shape.is_empty() {
        drawing = drawing.shape(shape.view_box(layout.width, layout.height));
    }
    if network {
        drawing = routes(graph, &layout, &order, drawing);
    }
    for item in nodes {
        drawing = drawing.child(item);
    }
    if !network {
        drawing = viewport(graph, &layout, width, drawing);
    }
    body = body.child(drawing);
    if !network && graph.selected.is_some() {
        return body;
    }
    let legend = if network {
        if graph.frame.edges.is_empty() {
            "尚未产生定向提及，公开留言不连线。"
        } else if graph.selected.is_some() {
            "仅显示与所选成员有关的提及，箭头指向收件人。"
        } else if graph.frame.edges.len() > 32 {
            "展示当前消息和高频提及，最多 32 组。选择成员查看完整往来。"
        } else {
            "箭头指向收件人，线越粗提及越多。绿色标记当前消息。"
        }
    } else if graph.state.zoom > 0 && layout.max_zoom > 0 {
        "拖动空白处平移，按住 Ctrl 滚动缩放。选择分工查看详情。"
    } else if graph.frame.replay {
        "按发言与提及顺序显示成员。切回最新可查看执行状态。"
    } else if layout.node[0] < 44.0 || layout.node[1] < 40.0 {
        "悬停查看成员，放大后可查看分工和状态。"
    } else if graph.frame.post.is_some() {
        "绿环标出当前消息的收发成员，选择头像查看分工。"
    } else {
        "选择头像查看分工。"
    };
    body.child(widgets::caption(legend).wrap_anywhere())
}
