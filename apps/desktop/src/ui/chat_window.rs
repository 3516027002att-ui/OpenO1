//! Secondary native windows opened via Rune's `SharedWindowSpec<Root>`.
//!
//! Each window keeps its own chat state and composer draft inside
//! `Root.ui.chat_windows` while sharing `Root.ui.images`, the daemon client,
//! and the primary window's SSE event stream. Secondary windows never install
//! a tray icon, never register global shortcuts, and closing one never calls
//! `tray::hide`.

use std::collections::HashMap;
use std::time::Instant;

use rune::{
    CloseResponse, Color, Cx, El, Image, Key, KeyEvent, Mods, ScrollSpec, SharedWindowSpec,
    TextEdit, Tx, WindowHandle, col, el, row, text, text_input,
};

use crate::api::dto::{
    ChatNode, ChatRole, ContentItem, EventMsg, EventScope, ReasoningEffort, SendMessageRequest,
};
use crate::app::state::{LiveTurn, StoppedReply, ToolCallView, abort_reason_label};
use crate::app::{ConnPhase, ToastKind};
use crate::features::{artifacts, chat as chat_api};
use crate::ui::adapter::local_image;
use crate::ui::{Root, icons, kit, motion, tokens, widgets};

const MIN_SIZE: (f32, f32) = (520.0, 420.0);
const DEFAULT_SIZE: (f32, f32) = (920.0, 700.0);
const PAGE_LIMIT: u32 = 60;

pub struct ChatWindowState {
    pub window_key: String,
    pub handle: Option<WindowHandle>,
    pub chat_id: String,
    pub title: String,
    pub temporary: bool,
    pub branch_id: Option<String>,
    pub nodes: Vec<ChatNode>,
    pub live: Option<LiveTurn>,
    pub stopped: Option<StoppedReply>,
    pub loading: bool,
    pub stale: bool,
    pub error: Option<String>,
    pub composer: TextEdit,
    pub sending: bool,
    pub send_error: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub effort_menu_open: bool,
    pub daemon_generation: u64,
    pub load_generation: u64,
    pub preview_loading: std::collections::HashSet<String>,
    pub preview_failed: std::collections::HashSet<String>,
    pub previews: HashMap<String, Image>,
}

impl ChatWindowState {
    fn new(window_key: String, chat_id: String, title: String, temporary: bool, daemon: u64) -> Self {
        Self {
            window_key,
            handle: None,
            chat_id,
            title,
            temporary,
            branch_id: None,
            nodes: Vec::new(),
            live: None,
            stopped: None,
            loading: false,
            stale: true,
            error: None,
            composer: TextEdit::new(""),
            sending: false,
            send_error: None,
            effort: None,
            effort_menu_open: false,
            daemon_generation: daemon,
            load_generation: 0,
            preview_loading: std::collections::HashSet::new(),
            preview_failed: std::collections::HashSet::new(),
            previews: HashMap::new(),
        }
    }
}

fn online(root: &Root) -> bool {
    root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && !root.app.conn.epoch_changed()
        && root.app.client().is_some()
        && !root.app.is_preview()
}

pub(in crate::ui) fn open(root: &mut Root, chat_id: String, tx: &mut Tx) {
    let key = format!("chat-win-{chat_id}");
    if let Some(existing) = root.ui.chat_windows.get_mut(&key) {
        if let Some(handle) = &existing.handle {
            handle.open();
        }
        existing.stale = true;
        tx.focus_window(&key);
        return;
    }
    let meta = root
        .app
        .chats
        .iter()
        .find(|c| c.id == chat_id)
        .or_else(|| root.app.active_chat().filter(|c| c.id == chat_id));
    let title = meta
        .map(|c| c.display_title().to_owned())
        .unwrap_or_else(|| "新对话".to_owned());
    let temporary = meta.is_some_and(|c| c.temporary);
    let daemon = root.app.conn.daemon_generation;

    let mut state = ChatWindowState::new(key.clone(), chat_id, title.clone(), temporary, daemon);
    let spec = SharedWindowSpec::new(key.clone(), title, DEFAULT_SIZE, view)
        .min_size(MIN_SIZE)
        .titlebar(rune::Titlebar::new(tokens::CHROME_H))
        .on_close_request(|_, _| CloseResponse::Close)
        .on_close(on_close)
        .on_key(on_key);
    let handle = tx.open_shared_window(spec);
    state.handle = Some(handle);
    root.ui.chat_windows.insert(key.clone(), state);
    if online(root) {
        load_chat(root, key);
    }
}

pub(in crate::ui) fn close_for_chat(root: &mut Root, chat_id: &str) {
    let key = format!("chat-win-{chat_id}");
    if let Some(win) = root.ui.chat_windows.remove(&key)
        && let Some(handle) = win.handle
    {
        handle.close();
    }
}

pub(in crate::ui) fn poll(root: &mut Root) -> bool {
    if root.ui.chat_windows.is_empty() {
        return false;
    }
    let daemon = root.app.conn.daemon_generation;
    let is_online = online(root);
    let mut to_load = Vec::new();
    let mut to_preview = Vec::new();
    let mut changed = false;

    for (key, win) in &mut root.ui.chat_windows {
        if win.daemon_generation != daemon {
            win.daemon_generation = daemon;
            win.live = None;
            win.stopped = None;
            win.sending = false;
            win.stale = true;
            win.load_generation = win.load_generation.wrapping_add(1);
            win.loading = false;
            win.previews.clear();
            win.preview_loading.clear();
            win.preview_failed.clear();
            changed = true;
        }
        if is_online && win.stale && !win.loading {
            to_load.push(key.clone());
        }
        if is_online && root.ui.images.is_some() {
            for node in &win.nodes {
                for item in &node.attachments {
                    if let ContentItem::ImageArtifact { artifact_id, .. } = item
                        && artifact_id.starts_with("art_")
                        && !root.ui.previews.contains_key(artifact_id)
                        && !win.previews.contains_key(artifact_id)
                        && !win.preview_loading.contains(artifact_id)
                        && !win.preview_failed.contains(artifact_id)
                        && to_preview.len() < 4
                    {
                        to_preview.push((key.clone(), artifact_id.clone()));
                    }
                }
            }
        }
    }

    for key in to_load {
        load_chat(root, key);
        changed = true;
    }
    for (key, artifact_id) in to_preview {
        load_preview(root, key, artifact_id);
        changed = true;
    }
    changed
}

pub(in crate::ui) fn observe_event(root: &mut Root, scope: &EventScope, event: &EventMsg) {
    if root.ui.chat_windows.is_empty() {
        return;
    }
    if matches!(event, EventMsg::ResyncRequired { .. }) {
        for win in root.ui.chat_windows.values_mut() {
            win.live = None;
            win.stale = true;
        }
        return;
    }
    if scope.work_id.is_some() {
        return;
    }
    let Some(chat_id) = scope.chat_id.as_deref() else {
        return;
    };
    let key = format!("chat-win-{chat_id}");
    let Some(win) = root.ui.chat_windows.get_mut(&key) else {
        return;
    };
    match event {
        EventMsg::TurnStarted { turn_id } => {
            win.stopped = None;
            win.live = Some(LiveTurn {
                turn_id: Some(turn_id.clone()),
                active: true,
                started_at: Some(Instant::now()),
                ..Default::default()
            });
        }
        EventMsg::SessionConfigured { model, .. } => {
            ensure_live(win).model = Some(model.clone());
        }
        EventMsg::AgentMessageDelta { delta } => {
            if !delta.is_empty() {
                ensure_live(win).message.push_str(delta);
            }
        }
        EventMsg::AgentReasoningDelta { delta } => {
            ensure_live(win).reasoning.append(delta);
        }
        EventMsg::AgentReasoning { text } if !text.trim().is_empty() => {
            let live = ensure_live(win);
            if live.reasoning.text().is_empty() {
                live.reasoning.append(text);
            }
            live.reasoning.end_step();
        }
        EventMsg::AgentMessage { message, .. } if !message.trim().is_empty() => {
            let live = ensure_live(win);
            live.reasoning.end_step();
            live.message = message.clone();
            live.final_reply = true;
        }
        EventMsg::ToolCallBegin {
            call_id,
            tool_name,
            arguments_preview,
        } => {
            let live = ensure_live(win);
            if !live.tool_calls.iter().any(|t| t.call_id == *call_id) {
                live.tool_calls.push(ToolCallView {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments_preview: arguments_preview.clone(),
                    ..Default::default()
                });
            }
        }
        EventMsg::ToolCallEnd {
            call_id,
            tool_name,
            success,
            duration_ms,
            output_preview,
            ..
        } => {
            let live = ensure_live(win);
            if let Some(call) = live.tool_calls.iter_mut().find(|t| t.call_id == *call_id) {
                call.success = Some(*success);
                call.duration_ms = Some(*duration_ms);
                call.output_preview = Some(output_preview.clone());
            } else {
                live.tool_calls.push(ToolCallView {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    success: Some(*success),
                    duration_ms: Some(*duration_ms),
                    output_preview: Some(output_preview.clone()),
                    ..Default::default()
                });
            }
        }
        EventMsg::TokenCount(usage) => {
            ensure_live(win).usage = *usage;
        }
        EventMsg::TurnComplete { .. } => {
            if let Some(mut live) = win.live.take() {
                live.active = false;
            }
            win.stale = true;
        }
        EventMsg::TurnAborted { turn_id, reason, .. } => {
            let live = win.live.take();
            let (message, reasoning, tool_calls) = match live {
                Some(l) => (l.message, l.reasoning, l.tool_calls),
                None => (String::new(), Default::default(), Vec::new()),
            };
            win.stopped = Some(StoppedReply {
                turn_id: turn_id.clone(),
                reason: *reason,
                message,
                reasoning,
                tool_calls,
                segments: Vec::new(),
            });
            win.stale = true;
        }
        EventMsg::ChatNodeUpdated { .. } => {
            win.stale = true;
        }
        _ => {}
    }
}

fn ensure_live(win: &mut ChatWindowState) -> &mut LiveTurn {
    if win.live.is_none() {
        win.stopped = None;
        win.live = Some(LiveTurn {
            active: true,
            ..Default::default()
        });
    }
    win.live.as_mut().expect("live turn just created")
}

fn on_close(root: &mut Root, tx: &mut Tx) {
    if let Some(key) = tx.window_key() {
        root.ui.chat_windows.remove(key);
    }
}

fn on_key(root: &mut Root, event: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(key) = tx.window_key().map(str::to_owned) else {
        return false;
    };
    if event.key == Key::Escape && event.mods == Mods::NONE {
        if let Some(win) = root.ui.chat_windows.get_mut(&key) {
            if win.effort_menu_open {
                win.effort_menu_open = false;
                return true;
            }
            if !win.composer.is_composing() && win.live.as_ref().is_some_and(|l| l.active) {
                interrupt(root, key);
                return true;
            }
        }
    }
    false
}

fn load_chat(root: &mut Root, key: String) {
    let (Some(client), Some(handle)) = (root.app.client().cloned(), root.ui.handle.clone()) else {
        return;
    };
    let Some(win) = root.ui.chat_windows.get_mut(&key) else {
        return;
    };
    win.loading = true;
    win.stale = false;
    win.load_generation = win.load_generation.wrapping_add(1);
    let generation = win.load_generation;
    let daemon = root.app.conn.daemon_generation;
    let chat_id = win.chat_id.clone();

    let _ = rune::task::spawn("openo1-subwin-load", move || {
        let result = (|| {
            let meta = chat_api::get(&client, &chat_id)?;
            let page = chat_api::node_window(
                &client,
                &chat_id,
                Some(&meta.chat.active_branch_id),
                chat_api::NodeCursor::Latest,
                PAGE_LIMIT,
            )?;
            Ok::<_, crate::api::ApiError>((meta.chat, page))
        })();
        handle.update(move |root, tx| {
            let Some(win) = root.ui.chat_windows.get_mut(&key) else {
                return;
            };
            if win.load_generation != generation || root.app.conn.daemon_generation != daemon {
                return;
            }
            win.loading = false;
            match result {
                Ok((chat, page)) => {
                    win.title = chat.display_title().to_owned();
                    win.temporary = chat.temporary;
                    win.branch_id = Some(page.branch_id);
                    win.nodes = page.nodes;
                    win.error = None;
                }
                Err(err) => {
                    win.error = Some(err.user_message());
                }
            }
            tx.instant();
        });
    });
}

fn load_preview(root: &mut Root, key: String, artifact_id: String) {
    let (Some(client), Some(handle), Some(cache)) = (
        root.app.client().cloned(),
        root.ui.handle.clone(),
        root.ui.images.clone(),
    ) else {
        return;
    };
    if let Some(win) = root.ui.chat_windows.get_mut(&key) {
        win.preview_loading.insert(artifact_id.clone());
    }
    let daemon = root.app.conn.daemon_generation;
    let _ = rune::task::spawn("openo1-subwin-preview", move || {
        let result = artifacts::download(&client, &artifact_id)
            .map(|bytes| local_image(&cache, std::sync::Arc::from(bytes)));
        handle.update(move |root, _| {
            if let Some(win) = root.ui.chat_windows.get_mut(&key)
                && win.daemon_generation == daemon
            {
                win.preview_loading.remove(&artifact_id);
                match result {
                    Ok(img) => {
                        win.preview_failed.remove(&artifact_id);
                        win.previews.insert(artifact_id, img);
                    }
                    Err(_) => {
                        win.preview_failed.insert(artifact_id);
                    }
                }
            }
        });
    });
}

fn send_message(root: &mut Root, key: String) {
    if !online(root) {
        root.app.toast(ToastKind::Warning, "连接恢复后再发送");
        return;
    }
    let (Some(client), Some(handle)) = (root.app.client().cloned(), root.ui.handle.clone()) else {
        return;
    };
    let idem = root.app.next_idempotency_key();
    let daemon = root.app.conn.daemon_generation;
    let Some(win) = root.ui.chat_windows.get_mut(&key) else {
        return;
    };
    if win.sending || win.composer.is_composing() {
        return;
    }
    if win.live.as_ref().is_some_and(|l| l.active) {
        return;
    }
    let text_body = win.composer.text.trim().to_owned();
    if text_body.is_empty() {
        return;
    }
    let chat_id = win.chat_id.clone();
    let req = SendMessageRequest {
        content: text_body.clone(),
        expected_branch_id: win.branch_id.clone(),
        attachments: Vec::new(),
        annotations: Vec::new(),
        reasoning_effort: win.effort,
        refresh_memory_snapshot: false,
    };
    let raw_sent = win.composer.text.clone();
    win.sending = true;
    win.send_error = None;

    let _ = rune::task::spawn("openo1-subwin-send", move || {
        let result = chat_api::send_message(&client, &chat_id, &req, &idem);
        handle.update(move |root, tx| {
            let Some(win) = root.ui.chat_windows.get_mut(&key) else {
                return;
            };
            if root.app.conn.daemon_generation != daemon {
                win.sending = false;
                return;
            }
            win.sending = false;
            match result {
                Ok(resp) => {
                    // Only clear the composer if the user has not typed a new draft while in flight.
                    if win.composer.text == raw_sent {
                        win.composer = TextEdit::new("");
                    }
                    win.send_error = None;
                    if let Some(title) = resp.chat_title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        win.title = title.to_owned();
                    }
                    if !win.nodes.iter().any(|n| n.id == resp.user_node.id) {
                        win.nodes.push(resp.user_node);
                    }
                    if win.live.is_none() {
                        win.stopped = None;
                        win.live = Some(LiveTurn {
                            turn_id: Some(resp.turn_id),
                            active: true,
                            started_at: Some(Instant::now()),
                            ..Default::default()
                        });
                    }
                    win.stale = true;
                    tx.request_poll();
                }
                Err(err) => {
                    win.send_error = Some(err.user_message());
                }
            }
            tx.instant();
        });
    });
}

fn interrupt(root: &mut Root, key: String) {
    let (Some(client), Some(handle)) = (root.app.client().cloned(), root.ui.handle.clone()) else {
        return;
    };
    let Some(win) = root.ui.chat_windows.get(&key) else {
        return;
    };
    let Some(turn_id) = win.live.as_ref().filter(|l| l.active).and_then(|l| l.turn_id.clone()) else {
        return;
    };
    let chat_id = win.chat_id.clone();
    let _ = rune::task::spawn("openo1-subwin-interrupt", move || {
        let result = chat_api::interrupt(&client, &chat_id, &turn_id);
        if let Err(err) = result {
            handle.update(move |root, _| {
                if let Some(win) = root.ui.chat_windows.get_mut(&key) {
                    win.send_error = Some(err.user_message());
                }
            });
        }
    });
}

pub(in crate::ui) fn view(root: &Root, cx: &mut Cx<Root>) -> El {
    let display = motion::apply_preferences(root, cx);
    cx.help_look(rune::HelpLook::system(false).on_focus(true));
    let win_key = cx.window_key().unwrap_or_default().to_owned();
    let width = cx.window_width();
    let insets = cx.chrome_insets();
    tokens::with_display_preferences(display, || {
        let t = tokens::tokens();
        cx.caption_color(t.text);
        let Some(win) = root.ui.chat_windows.get(&win_key) else {
            return col()
                .w_full()
                .h_full()
                .fill(t.bg)
                .center()
                .child(widgets::caption("此对话窗口已关闭"));
        };
        let mut header = row()
            .key(format!("{win_key}-header"))
            .w_full()
            .h(tokens::CHROME_H)
            .window_drag()
            .pl(insets.leading + 16.0)
            .pr(insets.trailing + 12.0)
            .items_center()
            .gap(8.0)
            .fill(t.bg)
            .child(icons::icon("chat", 16.0, t.accent_text))
            .child(
                text(win.title.clone())
                    .font(tokens::section())
                    .color(t.text)
                    .min_w(0.0)
                    .grow(1.0)
                    .truncate_middle(),
            );
        if win.temporary {
            header = header.child(
                text("临时聊天")
                    .font(tokens::caption())
                    .color(t.text_tertiary)
                    .px(6.0)
                    .py(2.0)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.sidebar_bg),
            );
        }
        let refresh_key = win_key.clone();
        header = header.child(
            icons::button("refresh-cw", "刷新对话", move |r| {
                if online(r) {
                    load_chat(r, refresh_key.clone());
                }
            })
            .disabled(!online(root) || win.loading),
        );

        let column_w = tokens::column_width(width);
        let mut feed = col()
            .key(format!("{win_key}-messages"))
            .w_full()
            .max_w(column_w)
            .self_center()
            .py(tokens::S4)
            .px(tokens::S4)
            .gap(tokens::S4);
        if let Some(err) = &win.error {
            feed = feed.child(widgets::banner(err, widgets::Tone::Danger));
        }
        if win.nodes.is_empty() && win.live.is_none() {
            feed = feed.child(widgets::caption(if win.loading {
                "正在加载对话…"
            } else {
                "暂无消息，发送第一条消息开始对话。"
            }));
        }
        for node in &win.nodes {
            feed = feed.child(node_view(root, win, node, column_w));
        }
        if let Some(live) = &win.live {
            feed = feed.child(live_view(&win_key, live, column_w));
        } else if let Some(stopped) = &win.stopped {
            feed = feed.child(stopped_view(&win_key, stopped, column_w));
        }

        let transcript = col()
            .key(format!("{win_key}-scroll"))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .child(feed);

        let mut root_col = col()
            .key(win_key.clone())
            .w_full()
            .h_full()
            .fill(t.bg)
            .child(header)
            .child(widgets::divider())
            .child(transcript)
            .child(composer_view(root, win, column_w));
        if win.effort_menu_open {
            let close_key = win_key.clone();
            root_col = root_col.child(
                effort_menu(root, win).modal(true, move |r: &mut Root| {
                    if let Some(w) = r.ui.chat_windows.get_mut(&close_key) {
                        w.effort_menu_open = false;
                    }
                }),
            );
        }
        root_col
    })
}

fn node_view(root: &Root, win: &ChatWindowState, node: &ChatNode, width: f32) -> El {
    let t = tokens::tokens();
    let is_user = node.role == ChatRole::User;
    let mut body = col().w_full().gap(tokens::S2);
    for item in &node.attachments {
        if let ContentItem::ImageArtifact { artifact_id, .. } = item {
            if let Some(img) = root
                .ui
                .previews
                .get(artifact_id)
                .or_else(|| win.previews.get(artifact_id))
            {
                body = body.child(
                    el().size(280.0, 200.0)
                        .radius(tokens::RADIUS_SM)
                        .clip_corners([tokens::RADIUS_SM; 4])
                        .pixels_fit(img.pixels(), rune::SurfaceFit::Fit),
                );
            }
        }
    }
    if is_user {
        body = body.child(
            text(&node.content_text)
                .font(tokens::body())
                .color(t.text)
                .wrap_anywhere(),
        );
        return row().w_full().child(el().grow(1.0)).child(
            body.max_w((width * 0.78).max(200.0))
                .px(tokens::S3)
                .py(tokens::S2)
                .radius(tokens::RADIUS_LG)
                .fill(t.sidebar_bg),
        );
    }
    if !node.tool_calls.is_empty() {
        let count = node.tool_calls.len();
        body = body.child(widgets::caption(&format!("调用了 {count} 次工具")));
    }
    if !node.content_text.trim().is_empty() {
        body = body.child(kit::markdown_block(
            &format!("{}-{}", win.window_key, node.id),
            &node.content_text,
            width,
            false,
            false,
        ));
    }
    body
}

fn live_view(win_key: &str, live: &LiveTurn, width: f32) -> El {
    let mut body = col().w_full().gap(tokens::S2);
    if !live.reasoning.text().trim().is_empty() {
        let key = win_key.to_owned();
        let expanded = live.reasoning.expanded;
        body = body.child(
            row()
                .role("button")
                .label("思考过程")
                .focusable(true)
                .gap(4.0)
                .items_center()
                .child(icons::icon(
                    if expanded { "chevron-down" } else { "chevron-right" },
                    14.0,
                    tokens::tokens().text_tertiary,
                ))
                .child(widgets::caption(if live.active { "思考中…" } else { "思考过程" }))
                .on_press(move |r: &mut Root| {
                    if let Some(w) = r.ui.chat_windows.get_mut(&key)
                        && let Some(l) = &mut w.live
                    {
                        l.reasoning.expanded = !l.reasoning.expanded;
                    }
                }),
        );
        if expanded {
            body = body.child(
                widgets::caption(&live.reasoning.text())
                    .wrap_anywhere()
                    .pl(tokens::S3),
            );
        }
    }
    if !live.tool_calls.is_empty() {
        let mut tools = row().w_full().gap(6.0).flex_wrap();
        for call in &live.tool_calls {
            let status = match call.success {
                Some(true) => "完成",
                Some(false) => "失败",
                None => "执行中",
            };
            tools = tools.child(widgets::caption(&format!("{} · {status}", call.tool_name)));
        }
        body = body.child(tools);
    }
    if !live.message.trim().is_empty() {
        body = body.child(kit::markdown_block(
            &format!("{win_key}-live"),
            &live.message,
            width,
            live.active,
            false,
        ));
    } else if live.active {
        body = body.child(widgets::caption("正在思考…"));
    }
    body
}

fn stopped_view(win_key: &str, stopped: &StoppedReply, width: f32) -> El {
    let mut body = col()
        .w_full()
        .gap(tokens::S2)
        .child(widgets::caption(abort_reason_label(stopped.reason)));
    if !stopped.message.trim().is_empty() {
        body = body.child(kit::markdown_block(
            &format!("{win_key}-stopped"),
            &stopped.message,
            width,
            false,
            false,
        ));
    }
    body
}

fn composer_view(root: &Root, win: &ChatWindowState, width: f32) -> El {
    let t = tokens::tokens();
    let active = win.live.as_ref().is_some_and(|l| l.active);
    let can_send = online(root) && !win.sending && !active && !win.composer.text.trim().is_empty();
    let enter_newline = root.app.prefs.display.send_key.enter_newline();
    let edit_key = win.window_key.clone();
    let submit_key = win.window_key.clone();
    let action_key = win.window_key.clone();
    let menu_key = win.window_key.clone();
    let model_label = root
        .app
        .models
        .chat_choice()
        .map(|c| c.id.to_owned())
        .unwrap_or_else(|| "自动选择".to_owned());
    let effort_label = win
        .effort
        .map_or("默认", crate::ui::composer::effort_name);

    let mut box_col = col()
        .w_full()
        .max_w(width)
        .self_center()
        .gap(6.0)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_COMPOSER)
        .fill(t.card)
        .border(1.0, t.separator);
    if let Some(err) = &win.send_error {
        box_col = box_col.child(
            text(err)
                .role("alert")
                .font(tokens::caption())
                .color(t.error)
                .wrap_anywhere(),
        );
    }
    box_col = box_col.child(
        text_input(&win.composer, tokens::body())
            .key(format!("{}-input", win.window_key))
            .label("输入消息")
            .placeholder(
                if enter_newline {
                    "输入消息（Enter 换行，Ctrl + Enter 发送）"
                } else {
                    "输入消息（Enter 发送，Shift + Enter 换行）"
                },
                t.text_tertiary,
            )
            .return_inserts_newline(enter_newline)
            .color(t.text)
            .w_full()
            .min_h(44.0)
            .max_h(160.0)
            .on_edit_opt(move |r: &mut Root| {
                r.ui.chat_windows.get_mut(&edit_key).map(|w| &mut w.composer)
            })
            .on_submit(move |r: &mut Root, _| {
                send_message(r, submit_key.clone());
            }),
    );

    let footer = row()
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .child(widgets::caption(&model_label).truncate())
        .child(
            widgets::chip(&format!("思考：{effort_label}"), win.effort_menu_open, move |r| {
                if let Some(w) = r.ui.chat_windows.get_mut(&menu_key) {
                    w.effort_menu_open = !w.effort_menu_open;
                }
            })
            .key(format!("{}-effort", win.window_key)),
        )
        .child(el().grow(1.0))
        .child(if active {
            icons::button("stop", "停止生成", move |r| interrupt(r, action_key.clone()))
                .key(format!("{}-stop", win.window_key))
        } else {
            row()
                .key(format!("{}-send", win.window_key))
                .role("button")
                .label("发送消息")
                .focusable(can_send)
                .size(30.0, 30.0)
                .radius(15.0)
                .center()
                .fill(if can_send { t.accent } else { t.sidebar_bg })
                .child(icons::icon(
                    "arrow-up",
                    16.0,
                    if can_send { Color::WHITE } else { t.text_tertiary },
                ))
                .disabled(!can_send)
                .on_press(move |r: &mut Root| {
                    send_message(r, action_key.clone());
                })
        });
    col()
        .w_full()
        .px(tokens::S4)
        .pb(tokens::S4)
        .pt(tokens::S2)
        .child(box_col.child(footer))
}

fn effort_menu(root: &Root, win: &ChatWindowState) -> El {
    let t = tokens::tokens();
    let efforts = root
        .app
        .models
        .chat_choice()
        .map(|c| c.capabilities().efforts)
        .unwrap_or_default();
    let mut menu = col()
        .key(format!("{}-effort-menu", win.window_key))
        .role("menu")
        .label("思考强度")
        .w(180.0)
        .padding(6.0)
        .gap(2.0)
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .anchored_fit(
            format!("{}-effort", win.window_key),
            rune::Side::Top,
            rune::Align::Start,
            4.0,
        );
    for level in std::iter::once(None).chain(efforts.iter().copied().map(Some)) {
        let label = level.map_or("模型默认", crate::ui::composer::effort_name);
        let selected = win.effort == level;
        let k = win.window_key.clone();
        menu = menu.child(
            row()
                .role("menuitem")
                .checked(selected)
                .focusable(true)
                .w_full()
                .h(30.0)
                .px(10.0)
                .radius(8.0)
                .items_center()
                .hover(t.sidebar_bg)
                .child(text(label).font(tokens::body()).color(if selected {
                    t.accent_text
                } else {
                    t.text
                }))
                .on_press(move |r: &mut Root| {
                    if let Some(w) = r.ui.chat_windows.get_mut(&k) {
                        w.effort = level;
                        w.effort_menu_open = false;
                    }
                }),
        );
    }
    motion::popover(menu)
}
