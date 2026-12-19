//! Centre stage: chat header, virtualized message list, composer.
//!
//! Non-chat screens (memory centre, model pool, settings) replace the whole
//! stage; the compression strip stays with the chat only.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};

use crate::api::dto::ChatNode;
use crate::app::window::WindowRequest;

use rune::{El, ScrollSpec, col, el, row, text};

use crate::app::{Command, Screen};
use crate::ui::Root;
use crate::ui::{
    adapter, composer, memory_view, message, models_view, settings_view, tokens, widgets,
};

pub fn view(root: &Root, narrow: bool) -> El {
    match root.app.nav.screen {
        Screen::Chat => chat_stage(root, narrow),
        Screen::Memory => memory_view::view(root),
        Screen::Models => models_view::view(root),
        Screen::Settings => settings_view::view(root),
    }
    .min_w(tokens::STAGE_MIN_W)
}

fn chat_stage(root: &Root, narrow: bool) -> El {
    let t = tokens::tokens();
    let mut stage = col()
        .key("stage")
        .grow(1.0)
        .min_h(0.0)
        .h_full()
        .fill(t.bg)
        .child(header(root, narrow));

    if !root.app.has_chat_surface() {
        stage = stage.child(col().key("stage-empty").grow(1.0).center().child(
            widgets::empty_state("选择或新建一个会话", "左侧选择项目与会话，或直接开始新对话"),
        ));
    } else {
        stage = stage.child(message_list(root));
        if root.app.is_preview() || root.app.draft_owner.is_some() {
            stage = stage.child(composer::view(root));
        }
    }
    stage
}

fn header(root: &Root, narrow: bool) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("stage-header")
        .w_full()
        .h(40.0)
        .px(tokens::S3)
        .gap(tokens::S2)
        .items_center()
        .child(
            text(root.app.chat_title()).key("stage-title")
                .font(tokens::section())
                .color(t.text)
                .truncate()
                .grow(1.0),
        );

    if let Some(branch) = root.app.chat.branch_id.clone() {
        bar = bar.child(
            text(branch).key("stage-branch")
                .font(tokens::caption())
                .color(t.text_tertiary)
                .max_w(180.0)
                .truncate(),
        );
    }
    if root.app.chat.loading {
        bar = bar.child(
            text("加载中…").key("stage-loading")
                .font(tokens::caption())
                .color(t.text_tertiary),
        );
    }

    bar.child(
        el().key("stage-navigation").role("button")
            .label("压缩导航")
            .focusable(true)
            .h(24.0)
            .px(tokens::S2)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .press_scale(crate::ui::motion::PRESS_SCALE)
            .child(text("导航").font(tokens::caption()).color(t.text_secondary))
            .on_press(|root: &mut Root| {
                root.app.prefs.compress_collapsed = !root.app.prefs.compress_collapsed;
            }),
    )
    .child(
        el().key("stage-panel").role("button")
            .label("右侧面板")
            .focusable(true)
            .h(24.0)
            .px(tokens::S2)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .press_scale(crate::ui::motion::PRESS_SCALE)
            .child(text("面板").font(tokens::caption()).color(t.text_secondary))
            .on_press(move |root: &mut Root| crate::ui::shell::toggle_right(root, narrow)),
    )
}

#[derive(Clone, Copy)]
enum Row {
    MoreBefore,
    Node(usize),
    MoreAfter,
    Live,
}

#[derive(Clone, Copy)]
struct Rows {
    before: usize,
    nodes: usize,
    after: bool,
}

impl Rows {
    fn at(self, index: usize) -> Row {
        if index < self.before {
            Row::MoreBefore
        } else if index < self.before + self.nodes {
            Row::Node(index - self.before)
        } else if self.after {
            Row::MoreAfter
        } else {
            Row::Live
        }
    }
}

// The window can be replaced or reordered without changing its length.
// Hash only its ordered IDs, so a text delta does not allocate a formatted
// key for every row. Pager and live rows are part of the version below.
struct NodeKeys<'a>(&'a [ChatNode]);

impl Hash for NodeKeys<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for node in self.0 {
            node.id.hash(state);
        }
    }
}

fn message_list(root: &Root) -> El {
    let t = tokens::tokens();
    let prefs = tokens::display_preferences();
    let rows = Rows {
        before: usize::from(!root.app.is_preview() && root.app.chat.has_more_before),
        nodes: root.app.visible_nodes().len(),
        after: !root.app.is_preview() && root.app.chat.has_more_after,
    };
    let live = !rows.after && root.app.visible_live().is_some();
    let count = rows.before + rows.nodes + usize::from(rows.after || live);

    let list = col()
        .key("messages")
        .w_full()
        // Rune requires a growth stack on the element that carries virtual rows.
        .growth(rune::GrowthSpec::default())
        .whole_rows()
        .virtual_rows(
            count,
            96.0,
            move |root: &Root, index: usize| -> Cow<'_, str> {
                // Keys come from stable node ids, never from indices.
                match rows.at(index) {
                    Row::Node(i) => Cow::Owned(root.app.visible_nodes().get(i)
                        .map(|n| format!("node-{}", n.id))
                        .unwrap_or_else(|| format!("stale-{index}"))),
                    Row::MoreBefore => Cow::Borrowed("more-before"),
                    Row::MoreAfter => Cow::Borrowed("more-after"),
                    Row::Live => Cow::Borrowed("live"),
                }
            },
            move |root: &Root, index: usize| -> El {
                tokens::with_display_preferences(prefs, || build_row(root, rows.at(index)))
            },
        )
        .virtual_rows_version((rows.before, rows.after, live, NodeKeys(root.app.visible_nodes())))
        .virtual_overscan(2.0, 1.75)
        .on_visible_rows(|root: &mut Root, range| {
            #[cfg(all(debug_assertions, feature = "perf"))]
            crate::perf::record_visible_rows(root, range.clone());
            adapter::visible_rows(root, range);
            false
        });

    let container = col()
        .key("messages-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: !rows.after })
        .child(list);

    if let Some(error) = &root.app.chat.error {
        // Keep recovery reachable even when the list is empty or scrolled away.
        return col().grow(1.0).min_h(0.0).w_full()
            .child(row().items_center().gap(tokens::S2)
                .child(
                    col().grow(1.0).min_w(0.0).max_h(56.0)
                        .scroll(ScrollSpec { stick_bottom: false })
                        .child(widgets::banner(error, widgets::Tone::Danger)),
                )
                .child(widgets::button("重新加载最新消息", widgets::Tone::Primary, |root: &mut Root| {
                    root.app.chat.invalidate_window();
                    adapter::dispatch(root, Command::LoadNodeWindow(WindowRequest::Latest));
                })))
            .child(container.fill(t.bg));
    }
    container.fill(t.bg)
}

fn build_row(root: &Root, entry: Row) -> El {
    match entry {
        Row::MoreBefore | Row::MoreAfter => {
            let older = matches!(entry, Row::MoreBefore);
            let label = if older { "加载更早的消息" } else { "加载更新的消息" };
            let t = tokens::tokens();
            row().w_full().center().padding(tokens::S2).child(
                el().role("button")
                    .label(label)
                    .focusable(true)
                    .h(26.0)
                    .px(tokens::S3)
                    .center()
                    .radius(tokens::RADIUS_PILL)
                    .fill(t.sidebar_bg)
                    .press(t.press_overlay)
                    .press_scale(crate::ui::motion::PRESS_SCALE)
                    .child(
                        text(label)
                            .font(tokens::caption())
                            .color(t.text_secondary),
                    )
                    .on_press(move |root: &mut Root| {
                        let request = if older { WindowRequest::Older } else { WindowRequest::Newer };
                        adapter::dispatch(root, Command::LoadNodeWindow(request));
                    }),
            )
        }
        Row::Node(index) => {
            // The virtual list owns the stable node key, including on memo hits.
            match root.app.visible_nodes().get(index) {
                Some(node) => message::node_row(root, node).arrives_whole(),
                None => el().key(format!("stale-{index}")).w_full().h(0.0),
            }
        }
        Row::Live => match root.app.visible_live() {
            Some(live) => message::live_row(live).streaming(true),
            None => el().key("live-empty").w_full().h(0.0),
        },
    }
}
