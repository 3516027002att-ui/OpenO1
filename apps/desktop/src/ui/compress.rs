//! Frosted compression navigation strip hugging the right edge of the stage.
//!
//! One hairline per outline item: loaded turns are longer, compressed history
//! is shorter. Hover shows the 7–8 character preview; click springs to the
//! target turn and loads the surrounding window.

use std::borrow::Cow;

use rune::{El, GrowthSpec, ScrollSpec, Side, col, el, memo, text};

use crate::api::dto::{ChatNode, ChatOutlineItem, ChatRole};
use crate::app::window::WindowRequest;
use crate::app::{Command, Screen};
use crate::ui::Root;
use crate::ui::adapter;
use crate::ui::motion;
use crate::ui::tokens;

const LINE_HEIGHT: f32 = 14.0;

pub fn view(root: &Root, compact: bool) -> El {
    if root.app.nav.screen != Screen::Chat
        || root.app.prefs.compress_collapsed
        || !root.app.has_chat_surface()
    {
        return el().key("compress").w(0.0).h_full();
    }
    let t = tokens::tokens();
    let display = tokens::display_preferences();
    let opaque = display.reduced_transparency();
    let mut strip = col()
        .key("compress")
        .w(if compact {
            tokens::COMPRESS_ICON_W
        } else {
            tokens::COMPRESS_W
        })
        .h_full()
        .py(tokens::S3)
        .gap(3.0)
        .items_center()
        .fill(if opaque { t.bg } else { t.bg.alpha(0.72) });
    if !opaque {
        strip = strip.backdrop_blur(12.0);
    }

    strip = strip.child(
        el().key("compress-collapse")
            .role("button")
            .label("收起压缩导航")
            .focusable(true)
            .w(20.0)
            .h(20.0)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .child(text("›").font(tokens::caption()).color(t.text_tertiary))
            .on_press(|root: &mut Root| root.app.prefs.compress_collapsed = true),
    );

    let count = root.app.visible_outline().len();
    if count == 0 {
        return strip;
    }
    let display = tokens::display_preferences();
    let revision = outline_revision(root);
    let lines = col()
        .key("compress-lines")
        .w_full()
        .growth(GrowthSpec::default())
        .whole_rows()
        .virtual_rows(
            count,
            LINE_HEIGHT,
            |root: &Root, i| Cow::Owned(format!("outline-{}", root.app.visible_outline()[i].id)),
            move |root: &Root, i| {
                tokens::with_display_preferences(display, || line(root, i, revision, display))
            },
        )
        // Without a version, Rune must rescan every key on each view commit.
        // The row identity remains stable while scrolling. Per-row memo
        // versions below handle the active marker without rescanning the outline.
        .virtual_rows_version(revision)
        .virtual_overscan(0.25, 0.10);
    strip.child(
        col()
            .key("compress-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .child(lines),
    )
}

fn outline_revision(root: &Root) -> (u64, u64) {
    let chat = &root.app.chat;
    (chat.generation, chat.outline_revision)
}

// The window is a validated contiguous lineage. Check identity as well as
// depth: another branch can have a different node at the same depth. The
// optimistic tail can temporarily sit beyond a gap in an older window.
fn loaded(nodes: &[ChatNode], item: &ChatOutlineItem) -> bool {
    nodes.last().is_some_and(|n| n.id == item.id)
        || nodes
            .first()
            .and_then(|first| item.depth.checked_sub(first.depth))
            .and_then(|offset| nodes.get(offset as usize))
            .is_some_and(|n| n.id == item.id)
}

pub(super) fn anchor_changed(root: &Root, range: &std::ops::Range<usize>) -> bool {
    anchor_id(root, &root.ui.visible_message_rows) != anchor_id(root, range)
}

fn anchor_id<'a>(root: &'a Root, range: &std::ops::Range<usize>) -> Option<&'a str> {
    let nodes = root.app.visible_nodes();
    let node = if !nodes.is_empty() && !range.is_empty() {
        let mid = (range.start + range.end.saturating_sub(1)) / 2;
        let has_before = usize::from(root.app.chat.has_more_before);
        nodes
            .get(mid.saturating_sub(has_before))
            .or_else(|| nodes.last())
    } else {
        nodes.last()
    };
    node.map(|n| n.id.as_str())
}

fn line(root: &Root, i: usize, revision: (u64, u64), display: tokens::Display) -> El {
    let outline = root.app.visible_outline();
    let item = &outline[i];
    let nodes = root.app.visible_nodes();
    let is_loaded = loaded(nodes, item);
    let is_active = anchor_id(root, &root.ui.visible_message_rows) == Some(item.id.as_str());
    let version = (
        revision,
        root.ui.inline_files.len(),
        is_loaded,
        is_active,
        display.local.appearance as u8,
        display.reduced_motion(),
        display.reduced_transparency(),
    );
    memo(format!("outline-{}", item.id), version, || {
        let t = tokens::tokens();
        let id = item.id.clone();
        let depth = item.depth;
        let preview = preview_text(root, outline, i);
        el().role("button")
            .label(format!("跳转到第 {} 条消息，{preview}", i + 1))
            .help(preview)
            .help_side(Side::Left)
            .help_delay(0.14)
            .focusable(true)
            .w_full()
            .h(LINE_HEIGHT)
            .center()
            .child(
                el().w(if is_active {
                    24.0
                } else if is_loaded {
                    19.0
                } else {
                    10.0
                })
                .h(if is_active { 3.0 } else { 2.0 })
                .radius(1.5)
                .linear_gradient(
                    std::f32::consts::FRAC_PI_2,
                    [
                        (
                            0.0,
                            if is_active {
                                t.accent
                            } else {
                                t.bg.mix(t.text, 0.14)
                            },
                        ),
                        (
                            1.0,
                            if is_active {
                                t.accent_text
                            } else {
                                t.bg.mix(t.text, 0.34)
                            },
                        ),
                    ],
                )
                .motion(motion::indicator()),
            )
            .on_press(move |root: &mut Root| {
                if revision == outline_revision(root) {
                    jump_to(root, id.clone(), depth);
                }
            })
    })
}

fn preview_text(root: &Root, outline: &[ChatOutlineItem], i: usize) -> String {
    let item = &outline[i];
    let previous = i.checked_sub(1).and_then(|idx| outline.get(idx));
    let source = previous
        .filter(|p| {
            item.role == ChatRole::Assistant
                && p.role == ChatRole::User
                && item.parent_id.as_deref() == Some(p.id.as_str())
                && !p.preview_text.is_empty()
        })
        .unwrap_or(item);
    if source.preview_text.is_empty() {
        return if source.has_attachments {
            "附件消息"
        } else {
            "无文字预览"
        }
        .into();
    }
    super::inline_files::preview(root, &source.id, &source.preview_text).chars().take(8).collect()
}

fn jump_to(root: &mut Root, node_id: String, depth: u32) {
    let already_loaded = root.app.visible_nodes().iter().any(|n| n.id == node_id);
    if already_loaded {
        root.app.chat.invalidate_window();
        root.app.chat.scroll_to_node = Some(node_id);
    } else {
        adapter::dispatch(
            root,
            Command::LoadNodeWindow(WindowRequest::Around { node_id, depth }),
        );
    }
}
