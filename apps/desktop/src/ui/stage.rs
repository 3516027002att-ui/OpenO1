//! Centre stage: chat header, find bar, inbox, virtualized message list, composer.
//!
//! Non-chat screens (memory centre, model pool, settings) replace the whole
//! stage; the compression strip stays with the chat only.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};

use crate::api::dto::ChatNode;
use crate::app::window::WindowRequest;

use rune::{El, ScrollSpec, col, el, row, text, text_input};

use crate::app::{Command, RightTab, Screen};
use crate::ui::Root;
use crate::ui::{
    adapter, composer, memory_view, message, models_view, motion, settings_view, tokens, widgets,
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

    if root.ui.find_open && root.app.has_chat_surface() {
        stage = stage.child(find_bar(root));
    }

    if !root.app.has_chat_surface() {
        stage = stage.child(col().key("stage-empty").grow(1.0).center().child(
            widgets::empty_state("选择或新建一个会话", "左侧选择项目与会话，或直接开始新对话"),
        ));
    } else {
        stage = stage.child(message_list(root));
        if !root.app.chat.inbox.is_empty() {
            stage = stage.child(inbox_tray(root, narrow));
        }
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
            text(root.app.chat_title())
                .key("stage-title")
                .font(tokens::section())
                .color(t.text)
                .truncate()
                .grow(1.0),
        );

    if let Some(branch) = root.app.chat.branch_id.clone() {
        bar = bar.child(
            el().key("stage-branch")
                .role("button")
                .label("查看会话分支树")
                .focusable(true)
                .h(22.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.sidebar_bg)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(
                    text(branch)
                        .font(tokens::caption())
                        .color(t.text_tertiary)
                        .max_w(140.0)
                        .truncate(),
                )
                .on_press(|root: &mut Root| {
                    root.ui.tree_modal_open = !root.ui.tree_modal_open;
                    if root.ui.tree_modal_open
                        && let Some(chat_id) = root.app.chat.chat_id.clone()
                    {
                        adapter::dispatch(
                            root,
                            Command::LoadTree {
                                chat_id,
                                include_reverted: true,
                            },
                        );
                    }
                }),
        );
    }
    if root.app.chat.loading {
        bar = bar.child(motion::status_text(
            text("加载中…")
                .key("stage-loading")
                .font(tokens::caption())
                .color(t.text_tertiary),
        ));
    }

    // Chat / Work quick mode switch.
    let work_open = root.app.nav.right_tab == RightTab::Work
        && ((!narrow && !root.app.prefs.right_collapsed) || (narrow && root.ui.right_drawer_open));
    bar = bar
        .child(
            widgets::chip("Chat", !work_open, move |root: &mut Root| {
                root.app.nav.screen = Screen::Chat;
                if narrow {
                    root.ui.right_drawer_open = false;
                } else {
                    root.app.prefs.right_collapsed = true;
                }
            })
            .key("stage-mode-chat")
            .h(24.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip("Work", work_open, move |root: &mut Root| {
                root.app.nav.right_tab = RightTab::Work;
                if narrow {
                    root.ui.right_drawer_open = true;
                } else {
                    root.app.prefs.right_collapsed = false;
                }
            })
            .key("stage-mode-work")
            .h(24.0)
            .px(tokens::S2),
        );

    bar.child(
        el().key("stage-navigation")
            .role("button")
            .label("压缩导航")
            .focusable(true)
            .h(24.0)
            .px(tokens::S2)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .child(text("导航").font(tokens::caption()).color(t.text_secondary))
            .on_press(|root: &mut Root| {
                root.app.prefs.compress_collapsed = !root.app.prefs.compress_collapsed;
            }),
    )
    .child(
        el().key("stage-panel")
            .role("button")
            .label("右侧面板")
            .focusable(true)
            .h(24.0)
            .px(tokens::S2)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .child(text("面板").font(tokens::caption()).color(t.text_secondary))
            .on_press(move |root: &mut Root| crate::ui::shell::toggle_right(root, narrow)),
    )
}

fn find_bar(root: &Root) -> El {
    let t = tokens::tokens();
    let needle = root.ui.find.text.trim().to_lowercase();
    let matches: Vec<String> = if needle.is_empty() {
        Vec::new()
    } else {
        root.app
            .visible_nodes()
            .iter()
            .filter(|n| n.content_text.to_lowercase().contains(&needle))
            .map(|n| n.id.clone())
            .collect()
    };
    let count = matches.len();
    let idx = if count == 0 {
        0
    } else {
        root.ui.find_match_index % count
    };
    let status = if needle.is_empty() {
        "输入关键词搜索已加载消息".to_string()
    } else if count == 0 {
        "0 条匹配".to_string()
    } else {
        format!("{} / {} 条匹配", idx + 1, count)
    };
    let prev_matches = matches.clone();
    let next_matches = matches;
    row()
        .key("stage-find")
        .w_full()
        .px(tokens::S3)
        .py(tokens::S1)
        .gap(tokens::S2)
        .items_center()
        .fill(t.sidebar_bg)
        .child(
            text_input(&root.ui.find, tokens::caption())
                .key("stage-find-input")
                .label("查找消息")
                .placeholder("在当前已加载消息中查找…", t.text_tertiary)
                .color(t.text)
                .h(24.0)
                .px(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .grow(1.0)
                .on_edit(|root: &mut Root| &mut root.ui.find)
                .on_submit(move |root: &mut Root, _| {
                    jump_find(root, 1);
                }),
        )
        .child(
            text(status)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        )
        .child(widgets::button("上一个", widgets::Tone::Ghost, move |root| {
            if !prev_matches.is_empty() {
                let len = prev_matches.len();
                root.ui.find_match_index = (root.ui.find_match_index + len - 1) % len;
                root.app.chat.scroll_to_node = Some(prev_matches[root.ui.find_match_index].clone());
            }
        }))
        .child(widgets::button("下一个", widgets::Tone::Ghost, move |root| {
            if !next_matches.is_empty() {
                let len = next_matches.len();
                root.ui.find_match_index = (root.ui.find_match_index + 1) % len;
                root.app.chat.scroll_to_node = Some(next_matches[root.ui.find_match_index].clone());
            }
        }))
        .child(widgets::button("关闭", widgets::Tone::Ghost, |root| {
            root.ui.find_open = false;
            root.ui.find_match_index = 0;
        }))
}

fn jump_find(root: &mut Root, delta: isize) {
    let needle = root.ui.find.text.trim().to_lowercase();
    if needle.is_empty() {
        return;
    }
    let matches: Vec<String> = root
        .app
        .visible_nodes()
        .iter()
        .filter(|n| n.content_text.to_lowercase().contains(&needle))
        .map(|n| n.id.clone())
        .collect();
    if matches.is_empty() {
        return;
    }
    let len = matches.len() as isize;
    let next = (root.ui.find_match_index as isize + delta).rem_euclid(len) as usize;
    root.ui.find_match_index = next;
    root.app.chat.scroll_to_node = Some(matches[next].clone());
}

fn inbox_tray(root: &Root, narrow: bool) -> El {
    let t = tokens::tokens();
    let mut box_el = col()
        .key("chat-inbox")
        .w_full()
        .px(tokens::S3)
        .py(tokens::S1)
        .gap(tokens::S1)
        .fill(t.sidebar_bg)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(tokens::S2)
                .child(widgets::caption(&format!(
                    "子 Work 汇报 · {} 条",
                    root.app.chat.inbox.len()
                )))
                .child(el().grow(1.0))
                .child(widgets::button("清空", widgets::Tone::Ghost, |root| {
                    root.app.chat.inbox.clear();
                })),
        );
    for note in root.app.chat.inbox.iter().rev().take(3) {
        let work_id = note.work_id.clone();
        let when = crate::platform::time::format_local(note.at_ms);
        box_el = box_el.child(
            row()
                .key(format!("inbox-{}-{}", note.work_id, note.at_ms))
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(
                    text(format!("{} · {} · {}", when, note.status, note.summary))
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .truncate()
                        .grow(1.0),
                )
                .child(widgets::button("查看", widgets::Tone::Secondary, move |root| {
                    if !root
                        .app
                        .visible_works()
                        .iter()
                        .any(|w| w.id == work_id && root.app.work_in_scope(w))
                    {
                        root.app.nav.work_scope_project_only = true;
                    }
                    root.app.nav.right_tab = RightTab::Work;
                    if narrow {
                        root.ui.right_drawer_open = true;
                    } else {
                        root.app.prefs.right_collapsed = false;
                    }
                    root.app.works.select(work_id.clone());
                    root.bind_injection();
                    adapter::dispatch(root, Command::LoadWork { work_id: work_id.clone() });
                    adapter::dispatch(root, Command::LoadDiff { work_id: work_id.clone() });
                })),
        );
    }
    if root.app.chat.inbox.len() > 3 {
        box_el = box_el.child(widgets::caption(&format!(
            "另有 {} 条较早汇报",
            root.app.chat.inbox.len() - 3
        )));
    }
    box_el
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
        .role("log")
        .label("对话消息")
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
                    Row::Node(i) => Cow::Owned(
                        root.app
                            .visible_nodes()
                            .get(i)
                            .map(|n| format!("node-{}", n.id))
                            .unwrap_or_else(|| format!("stale-{index}")),
                    ),
                    Row::MoreBefore => Cow::Borrowed("more-before"),
                    Row::MoreAfter => Cow::Borrowed("more-after"),
                    Row::Live => Cow::Borrowed("live"),
                }
            },
            move |root: &Root, index: usize| -> El {
                tokens::with_display_preferences(prefs, || build_row(root, rows.at(index)))
            },
        )
        .virtual_rows_version((
            rows.before,
            rows.after,
            live,
            NodeKeys(root.app.visible_nodes()),
        ))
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
        .scroll(ScrollSpec {
            stick_bottom: !rows.after,
        })
        .child(list);

    if let Some(error) = &root.app.chat.error {
        let has_nodes = !root.app.visible_nodes().is_empty();
        // Keep recovery reachable without discarding the user's current reading position.
        return col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .child(
                row()
                    .items_center()
                    .gap(tokens::S2)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .max_h(56.0)
                            .scroll(ScrollSpec {
                                stick_bottom: false,
                            })
                            .child(widgets::banner(error, widgets::Tone::Danger)),
                    )
                    .child(widgets::button(
                        if has_nodes {
                            "重试当前位置"
                        } else {
                            "重新加载最新消息"
                        },
                        widgets::Tone::Primary,
                        |root: &mut Root| {
                            let req = if root.app.visible_nodes().is_empty() {
                                root.app.chat.invalidate_window();
                                WindowRequest::Latest
                            } else {
                                root.app
                                    .chat
                                    .refresh_request(root.ui.visible_message_rows.clone())
                            };
                            adapter::dispatch(root, Command::LoadNodeWindow(req));
                        },
                    )),
            )
            .child(container.fill(t.bg));
    }
    container.fill(t.bg)
}

fn build_row(root: &Root, entry: Row) -> El {
    match entry {
        Row::MoreBefore | Row::MoreAfter => {
            let older = matches!(entry, Row::MoreBefore);
            let label = if older {
                "加载更早的消息"
            } else {
                "加载更新的消息"
            };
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
                    .press_scale(motion::PRESS_SCALE)
                    .child(text(label).font(tokens::caption()).color(t.text_secondary))
                    .on_press(move |root: &mut Root| {
                        let request = if older {
                            WindowRequest::Older
                        } else {
                            WindowRequest::Newer
                        };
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
            Some(live) => message::live_row(root, live).streaming(true),
            None => el().key("live-empty").w_full().h(0.0),
        },
    }
}
