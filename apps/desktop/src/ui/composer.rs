//! Shared composer for a project entrance and a selected Chat branch.
//! The selection, attachment workers and pending writes live in the adapter.
mod details;
mod menus;
pub(in crate::ui) mod period;
mod usage;

pub(super) use usage::work_usage;
pub(super) use usage::work_context_ring;
pub(super) use usage::context_tooltip;
pub(super) use usage::work_context_tooltip;

use crate::app::panels::PanelWrite;
use crate::app::state::ChatWrite;
use crate::app::{Command, ConnPhase, ToastKind};
use crate::ui::{Root, adapter, icons, models_view, motion, picker, tokens};
use crate::ui::slash::Field;
use menus::Menu;
use rune::{El, TextStyle, Tx, auto_grow, col, el, row, text, text_input};

pub(super) const INPUT: &str = "composer-input";

pub(super) fn input_label(root: &Root, field: &str, action: &str) -> String {
    let key = root.app.prefs.display.send_key;
    let newline = if key.enter_newline() { "Enter" } else { "Shift + Enter" };
    format!("{field}，按 {newline} 换行，{} {action}", key.shortcut())
}

pub(super) fn send_help(root: &Root, action: &str) -> String {
    format!("{action}   {}", root.app.prefs.display.send_key.shortcut())
}

pub(in crate::ui) fn effort_name(value: crate::api::dto::ReasoningEffort) -> &'static str {
    use crate::api::dto::ReasoningEffort::*;
    match value {
        Off => "关闭",
        Minimal => "最低",
        Low => "低",
        Medium => "中",
        High => "高",
        XHigh => "超高",
        Max => "最高",
    }
}

#[derive(Default)]
pub struct ComposeUi {
    menu: Option<Menu>,
    context_hover: Option<usage::ContextTarget>,
    context_focus: Option<usage::ContextTarget>,
    pub(in crate::ui) chat_period: period::Guard,
    pub(in crate::ui) inject_period: period::Guard,
}

impl ComposeUi {
    pub fn dismiss(&mut self) -> bool {
        let showing_detail = self.context_hover.is_some() || self.context_focus.is_some();
        self.context_hover = None;
        self.context_focus = None;
        self.menu.take().is_some() || showing_detail
    }
}

fn online(root: &Root) -> bool {
    root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && !root.app.conn.epoch_changed()
        && root.app.client().is_some()
        && !root.app.is_preview()
}

fn posting(root: &Root) -> bool {
    adapter::first_turn_pending(root) || root.app.composer.sending.is_some()
}

fn has_message(root: &Root) -> bool {
    !root.ui.composer.text.trim().is_empty()
        || !root.app.composer.attachments.is_empty()
        || !root.app.composer.annotations.is_empty()
}

fn send_blocker(root: &Root) -> Option<&'static str> {
    if let Some(hint) = Field::Chat.issue(root) {
        return Some(hint);
    }
    let app = &root.app;
    let draft = &app.composer;
    if !online(root) {
        return Some(match app.conn.phase {
            ConnPhase::Connecting | ConnPhase::Idle => "连接后即可发送",
            ConnPhase::Unauthorized => "验证通过后即可发送",
            ConnPhase::Ready if app.conn.resync_pending.is_some() => "同步完成后即可发送",
            _ => "重新连接后即可发送",
        });
    }
    if let Some(reason) = adapter::temporary_blocker(root) {
        return Some(reason);
    }
    if crate::ui::shell::restoring_chat(root) {
        return Some("正在恢复会话，请稍候");
    }
    if posting(root) {
        return Some("正在发送，可以继续输入");
    }
    if app.visible_live().is_some_and(|live| live.active) {
        return Some("回复结束后即可发送");
    }
    if app.panel_write_pending(&PanelWrite::Binding) {
        return Some("正在更新模型");
    }
    if app.chat.chat_id.is_some() && app.draft_owner.is_none() {
        return Some("请选择可用的会话分支");
    }
    if app
        .chat
        .chat_id
        .as_deref()
        .is_some_and(|id| app.tree_write_pending(id))
    {
        return Some("会话更新完成后即可发送");
    }
    if root.ui.editor.receiving(app) {
        return Some("请等待文件识别完成，或取消拖入");
    }
    if draft.attachments.iter().any(|file| root.ui.editor.updating(file)) {
        return Some("附件更新完成后即可发送");
    }
    if draft.attachments.iter().any(|file| file.uploading) {
        return Some("附件上传完成后即可发送");
    }
    if draft.attachments.iter().any(|file| {
        file.error.is_some()
            || file.inline_text.is_none() && file
                .artifact_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
    }) {
        return Some("请重试或移除失败的附件");
    }
    if root.ui.composer.is_composing()
        || root
            .ui
            .annotation_notes
            .values()
            .any(rune::TextEdit::is_composing)
    {
        return Some("请先确认输入的文字");
    }
    if !has_message(root) {
        return Some("输入消息或添加附件");
    }
    if adapter::send_review(root).is_some() {
        return Some("请先核对上次请求的结果");
    }
    if crate::ui::slash::is_compact_only(&root.ui.composer.text) {
        return app.chat.compacting.then_some("正在压缩上下文，请稍候");
    }
    app.models.submission_blocker()
}

pub(super) fn send(root: &mut Root, tx: &mut Tx) {
    if let Some(reason) = send_blocker(root) {
        if has_message(root) && !posting(root) && !root.ui.composer.is_composing() {
            root.app.toast(ToastKind::Info, reason);
        }
        return;
    }
    if crate::ui::slash::is_compact_only(&root.ui.composer.text) {
        root.ui.compose.dismiss();
        if let Some(chat_id) = root.app.chat.chat_id.clone() {
            adapter::dispatch(
                root,
                Command::CompactChat {
                    chat_id,
                    expected_branch_id: root.app.chat.branch_id.clone(),
                },
            );
        }
        tx.focus(INPUT, false);
        return;
    }
    root.ui.compose.dismiss();
    adapter::send_composer(root);
    tx.focus(INPUT, false);
}

pub fn view(root: &Root, content_width: f32) -> El {
    let t = tokens::tokens();
    let entrance = !root.app.has_chat_surface();
    let compact = content_width < 438.0;
    let gutter = tokens::writing_gutter(content_width);
    let gutter = if entrance { gutter } else { gutter.min(tokens::S3) };
    let mut composer = col().key("composer").w(content_width).min_w(0.0).gap(6.0);
    if let Some(status) = crate::ui::editor::receiving(root) {
        composer = composer.child(status);
    }
    if let Some(details) = details::view(root, content_width) {
        composer = composer.child(details);
    }
    let placeholder = if posting(root) {
        "可以继续写下一条消息"
    } else if root.app.composer.branch_from.is_some() {
        "从这里开始新的分支"
    } else if root.app.visible_live().is_some_and(|live| live.active) {
        "写下后续问题"
    } else if !root.app.composer.annotations.is_empty() {
        "补充说明，或直接发送批注"
    } else {
        ""
    };
    let style = if entrance { TextStyle::new(16.0, 400.0).lh(24.0) }
        else { TextStyle::new(15.0, 400.0).lh(22.0) };
    let lines = if entrance { 3 } else { 1 };
    let input = text_input(&root.ui.composer, style)
        .min_h(lines as f32 * style.line_px())
        .label(input_label(root, "消息", if root.app.composer.branch_from.is_some() { "分叉并发送" } else { "发送" }))
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .placeholder(placeholder, t.text_tertiary)
        .color(t.text)
        .caret_blink(false)
        .w_full()
        .min_w(0.0)
        .no_focus_ring()
        .on_edit(|root: &mut Root| &mut root.ui.composer)
        .on_submit(send);
    let input = Field::Chat.bind(root, input);
    let field = col()
        .key("composer-field")
        .w_full()
        .min_w(0.0)
        .min_h(40.0)
        .px(5.0)
        .py(10.0)
        .child(Field::Chat.with_badge(
            root,
            auto_grow(input, lines, if compact { 5 } else { 7 })
                .key("composer-viewport")
                .motion(motion::container()),
        ));
    let mut paper = col()
        .key("composer-surface")
        .w_full()
        .min_w(0.0)
        .px(gutter)
        .pt(if entrance { 12.0 } else { 6.0 })
        .pb(if entrance { 14.0 } else { 10.0 })
        .radius(tokens::RADIUS_COMPOSER)
        .fill(t.card)
        .border(1.0, t.card.mix(t.text, 0.15))
        .focus_within_ring(1.0, 0.0, t.iris_a)
        .focus_within_flat()
        .motion(motion::container())
        .child(field)
        .child(footer(root, content_width - 2.0 * gutter - 2.0, compact));
    if !tokens::display_preferences().reduced_transparency() {
        paper = paper.shadow(5.0, 16.0, t.text.alpha(0.048));
    }
    composer = composer.child(paper);
    if let Some(usage) = usage::chat_usage(root) {
        composer = composer.child(usage);
    }
    if let Some(menu) = root.ui.compose.menu
        && (menu != Menu::Effort || !needs_hidden_effort(root)) {
        composer = composer.child(menus::popup(root, menu));
    }
    composer
}

fn footer(root: &Root, width: f32, compact: bool) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("composer-footer")
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .items_center()
        .child(menus::trigger(root, Menu::Add, None, 28.0));
    let status = if adapter::first_turn_pending(root) {
        Some("正在创建对话")
    } else if root.app.composer.sending.is_some() {
        Some("正在发送")
    } else if root.app.panel_write_pending(&PanelWrite::Binding) {
        Some("正在更新模型")
    } else if root.app.chat.chat_id.is_some()
        && root.app.draft_owner.is_none()
        && root.app.chat.loading
    {
        Some("正在读取分支")
    } else {
        None
    };
    let fork = root.app.composer.branch_from.is_some();
    let context = usage::context_ring(root);
    if status.is_none()
        && online(root)
        && has_message(root)
        && !root.app.visible_live().is_some_and(|turn| turn.active)
        && root.ui.compose.menu != Some(Menu::Model)
        && root.app.models.needs_llm()
        && !crate::ui::slash::is_compact_only(&root.ui.composer.text)
    {
        return bar
            .child(el().key("composer-footer-spacer").min_w(0.0).grow(1.0))
            .children(context)
            .child(models_view::setup_button());
    }
    let show_effort = !fork && !needs_hidden_effort(root);
    let fixed = 28.0 + 1.0 + 34.0 + 4.0 * 4.0;
    let available = width - fixed
        - if context.is_some() { 72.0 } else { 0.0 }
        - if status.is_some() { 80.0 } else { 0.0 };
    let compact = compact || available < picker::MODEL_MIN_W + 88.0 + 4.0;
    let effort_width = if compact { 28.0 } else { 88.0 };
    let model_space = available - if show_effort { effort_width + 4.0 } else { 0.0 };
    let max_model = model_space.clamp(picker::MODEL_MIN_W, 192.0);
    bar = bar
        .child(el().key("composer-model-divider").w(1.0).h(16.0).fill(t.separator))
        .child(menus::trigger(root, Menu::Model, Some(menus::model_label(root)), max_model));
    if show_effort {
        let label = (!compact).then(|| menus::effort_label(root));
        bar = bar.child(menus::trigger(root, Menu::Effort, label, effort_width));
    }
    if let Some(status) = status {
        bar = bar.child(
            text(status)
                .key("composer-sending")
                .role("status")
                .font(tokens::caption())
                .color(t.text_tertiary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .grow(1.0),
        );
    } else {
        bar = bar.child(el().key("composer-footer-spacer").min_w(0.0).grow(1.0));
    }
    if let Some(ring) = context {
        bar = bar.child(ring);
    }
    bar.child(action(root))
}

fn needs_hidden_effort(root: &Root) -> bool {
    let models = &root.app.models;
    models.chat_choice().map_or(models.providers_ready, |choice| choice.capabilities().efforts.is_empty())
}

pub(in crate::ui) fn send_arrow_button(
    key: &'static str,
    label: &'static str,
    help: String,
    enabled: bool,
    posting: bool,
    on_press: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    let t = tokens::tokens();
    let button = el()
        .role("button")
        .size(34.0, 34.0)
        .center()
        .radius(tokens::RADIUS_MD)
        .focus_ring(2.0, 2.0, t.iris_a)
        .motion(motion::indicator())
        .key(key)
        .label(label)
        .help(help)
        .focusable(enabled)
        .disabled(!enabled)
        .fill(if enabled {
            t.accent_text
        } else {
            t.card.mix(t.accent, 0.18)
        })
        .child(icons::icon(
            if posting { "clock" } else { "arrow-up" },
            18.0,
            if enabled { t.card } else { t.accent_text },
        ));
    if enabled {
        button
            .hover(t.text_secondary)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .on_press(on_press)
    } else {
        button
    }
}

fn action(root: &Root) -> El {
    let t = tokens::tokens();
    let button = el()
        .role("button")
        .size(34.0, 34.0)
        .center()
        .radius(tokens::RADIUS_MD)
        .focus_ring(2.0, 2.0, t.iris_a)
        .motion(motion::indicator());
    if let Some(live) = root.app.visible_live().filter(|live| live.active) {
        let pending = root.app.chat.chat_id.as_deref().is_some_and(|id| {
            root.app
                .chat_write_busy(id, ChatWrite::Interrupt(live.turn_id.clone()))
        });
        let turn_id = live.turn_id.clone().filter(|id| !id.trim().is_empty());
        let supported = root.app.health.as_ref().is_some_and(|health| health.chat_interrupt_turn_id);
        let enabled = online(root) && !pending && supported && turn_id.is_some();
        let label = if pending {
            "正在停止生成"
        } else if !online(root) {
            "恢复连接后可停止生成"
        } else if !supported {
            "请更新本机服务后再停止指定回合"
        } else if turn_id.is_none() {
            "正在确认当前回合"
        } else {
            "停止生成"
        };
        let turn = root.app.chat.turn_generation;
        let selection = root.app.chat.generation;
        return button
            .key("composer-stop")
            .label(label)
            .help(label)
            .focusable(enabled)
            .disabled(!enabled)
            .fill(if enabled { t.text } else { t.text_tertiary })
            .hover(t.text_secondary)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .child(el().size(10.0, 10.0).radius(2.0).fill(t.card))
            .on_press(move |r: &mut Root| {
                if enabled && online(r)
                    && selection == r.app.chat.generation
                    && turn == r.app.chat.turn_generation
                    && r.app.chat.live.as_ref().is_some_and(|live| live.active)
                    && let Some(chat_id) = r.app.chat.chat_id.clone()
                {
                    if let Some(turn_id) = turn_id.clone() {
                        adapter::dispatch(r, Command::Interrupt { chat_id, turn_id });
                    }
                }
            });
    }
    let blocked = send_blocker(root);
    let fork = root.app.composer.branch_from.is_some();
    let label = if fork {
        "分叉并发送"
    } else {
        "发送消息"
    };
    let enabled = blocked.is_none();
    send_arrow_button(
        if fork {
            "composer-send-fork"
        } else {
            "composer-send"
        },
        label,
        blocked.map_or_else(|| send_help(root, label), str::to_owned),
        enabled,
        posting(root),
        send,
    )
}
