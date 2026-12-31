//! A single window navigation row owns the Chat and Work destinations.
//! Keep the same editor mounted when the first message acquires a branch.
mod entrance;

use rune::{El, TextStyle, col, el, row, text};
use crate::app::{Command, Screen};
use crate::ui::{Root, adapter, composer, compress, icons, library_view,
    motion, settings_view, shell, tokens, transcript, workdesk};

pub fn view(root: &Root, width: f32, compact: bool, hide_outline: bool, height: f32) -> El {
    let t = tokens::tokens();
    let body = match root.app.nav.screen {
        Screen::Chat => chat(root, width, height, compact, hide_outline),
        Screen::Work => workdesk::view(root, width, height),
        Screen::Library => library_view::view(root, width),
        Screen::Settings => settings_view::view(root, width),
    };
    let mut stage = col().key("stage").w(width).min_w(0.0).h_full().min_h(0.0)
        .fill(t.bg).clip_corners([0.0; 4])
        .child(col().key("stage-content").w_full().min_h(0.0).grow(1.0).child(motion::page(body)));
    if let Some(display) = crate::ui::editor::panels::pending(root) {
        stage = stage.child(display);
    }
    if let Some(questions) = crate::ui::questions::view(root, width, height) {
        stage = stage.child(questions);
    }
    stage
}

fn chat(root: &Root, width: f32, height: f32, compact: bool, hide_outline: bool) -> El {
    let existing = root.app.has_chat_surface();
    let rail = existing && !hide_outline && !root.app.prefs.compress_collapsed;
    let strip = if !rail { 0.0 } else if compact { tokens::COMPRESS_ICON_W } else { tokens::COMPRESS_W };
    let available = width - strip;
    let measure = if existing {
        tokens::column_width(available)
    } else {
        tokens::writing_width(available)
    };
    let mut column = col().key("chat-column").w(available).min_w(0.0).h_full().min_h(0.0).pb(tokens::S4);
    if existing {
        column = column.child(transcript::view(root, available));
    } else {
        column = column.child(el().key("chat-intro-space").grow(1.0).min_h(0.0));
        if !root.app.nav.temporary && entrance::show_intro(root, height) {
            column = column.child(entrance::intro(measure).self_center());
        }
    }
    if root.app.nav.temporary {
        column = column.child(temporary_controls(root, measure).self_center());
    }
    column = column.child(composer::view(root, measure).self_center());
    if !existing {
        column = column.child(entrance::after_editor(root, measure).self_center())
            .child(el().key("chat-intro-below").grow(1.4).min_h(0.0));
    }
    let mut body = row().key("chat-stage").w_full().grow(1.0).min_h(0.0).child(column);
    if rail { body = body.child(compress::view(root, compact)); }
    body
}

pub(super) fn context(root: &Root) -> El {
    let t = tokens::tokens();
    let screen = root.app.nav.screen;
    let in_chat = screen == Screen::Chat && root.app.has_chat_surface();
    let mut area = row().key("nav-context").min_w(0.0).grow(1.0).items_center().gap(4.0);
    let label = match screen {
        Screen::Chat if root.app.nav.temporary => Some("临时聊天".into()),
        Screen::Chat if in_chat => Some(root.app.chat_title()),
        Screen::Chat => root.app.nav.project_id.as_ref().and_then(|id|
            root.app.visible_projects().iter().find(|p| &p.id == id).map(|p| p.name.clone())),
        Screen::Work if workdesk::in_conversation(root) => root.app.selected_work()
            .map(|w| w.title.trim()).filter(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| Some("任务对话".into())),
        Screen::Work => root.app.nav.work_project().as_ref().and_then(|id|
            root.app.visible_projects().iter().find(|p| &p.id == id).map(|p| p.name.clone())) ,
        Screen::Library => Some("资料库".into()),
        Screen::Settings => Some(match root.app.nav.settings_tab {
            crate::app::state::SettingsTab::General => "设置 · 常规",
            crate::app::state::SettingsTab::Models => "设置 · 模型",
            crate::app::state::SettingsTab::Memory => "设置 · 记忆",
            crate::app::state::SettingsTab::Shortcuts => "设置 · 快捷键",
        }.into()),
    };
    if let Some(label) = label {
        area = area.child(text(label.clone()).key("stage-title").font(tokens::body())
            .color(t.text_secondary).min_w(0.0).shrink()
            .truncate_middle().help_when_truncated(label));
    }
    if in_chat {
        area = area.child(branch_button(root));
    }
    area
}

fn branch_button(root: &Root) -> El {
    icons::button("branch", "会话分支", open_tree)
        .key("stage-branch").expanded(root.ui.tree_modal_open)
}

fn temporary_controls(root: &Root, width: f32) -> El {
    use crate::ui::widgets;
    let t = tokens::tokens();
    let reference = root.app.nav.temporary_reference_memory;
    let locked = adapter::temporary_memory_locked(root);
    row().key("temporary-options").w(width).items_center().flex_wrap().gap(8.0).pb(10.0)
        .child(icons::icon("clock", 16.0, t.text_secondary))
        .child(text("临时聊天").font(tokens::body()).color(t.text))
        .child(widgets::caption(adapter::temporary_blocker(root)
            .unwrap_or("不保存到历史，不参与记忆整理")).min_w(0.0).grow(1.0).wrap())
        .child(widgets::chip(if reference { "参考记忆" } else { "不参考记忆" }, reference, |root| {
            if root.app.nav.temporary && !adapter::temporary_memory_locked(root) {
                root.app.nav.temporary_reference_memory = !root.app.nav.temporary_reference_memory;
            }
        }).key("temporary-reference-memory").role("switch").checked(reference).disabled(locked)
            .help(if locked { "本次临时聊天的记忆选择已锁定" } else { "发送第一条消息前可切换" }))
        .child(icons::button("x", "结束临时聊天", shell::new_chat).key("end-temporary-chat"))
}

pub(super) fn mode_switch(root: &Root, tab: f32, compact: bool) -> El {
    let t = tokens::tokens();
    let screen = root.app.nav.screen;
    let progress = root.ui.shell.mode_drag.unwrap_or(if screen == Screen::Work { 1.0 } else { 0.0 });
    let mut nav = row().key("stage-mode-switcher").role("tablist").label("工作模式")
        .items_center().size(tab * 2.0, 36.0).radius(18.0)
        .fill(t.bg.mix(t.text, 0.055));
    if matches!(screen, Screen::Chat | Screen::Work) || root.ui.shell.mode_drag.is_some() {
        let mut pill = el().key("stage-mode-indicator").size(tab - 6.0, 30.0)
            .pin(Some(3.0 + progress * tab), Some(3.0), None, None)
            .radius(15.0).fill(t.card).border(1.0,t.separator).motion(motion::indicator());
        if !tokens::display_preferences().reduced_transparency() {
            pill = pill.shadow(1.0, 4.0, t.text.alpha(0.09));
        }
        nav = nav.child(pill);
    }
    for (key, page, glyph, label, help) in [
        ("stage-mode-chat", Screen::Chat, "chat", "Chat", "对话   Ctrl + 1"),
        ("stage-mode-work", Screen::Work, "layers", "Work", "后台任务   Ctrl + 2")
    ] {
        let selected = screen == page;
        let color = if selected { t.accent_text } else { t.text_secondary };
        let mut item = row().key(key).role("tab").label(label).help(help).checked(selected)
            .focusable(true).size(tab, 36.0).center().gap(6.0).radius(18.0)
            .hover(t.text.alpha(0.025)).press(t.press_overlay).press_scale(motion::PRESS_SCALE);
        if !compact { item = item.child(icons::icon(glyph, 16.0, color)); }
        nav = nav.child(item
            .child(text(label).font(TextStyle::new(14.0, if selected { 590.0 } else { 460.0 }).lh(21.0))
                .color(color))
            .on_drag(move |root: &mut Root, drag, tx| {
                use rune::Phase;
                let start = if page == Screen::Work { 1.0 } else { 0.0 };
                let position = (start + drag.dx / tab).clamp(0.0, 1.0);
                match drag.phase {
                    Phase::Down => {}
                    Phase::Move if drag.dx.abs() >= 4.0 || root.ui.shell.mode_drag.is_some() => {
                        root.ui.shell.mode_drag = Some(position);
                        tx.instant();
                    }
                    Phase::Up => {
                        let dragged = root.ui.shell.mode_drag.take().is_some();
                        if !drag.cancelled() && dragged {
                            shell::go(root, if position >= 0.5 { Screen::Work } else { Screen::Chat }, tx);
                        }
                        tx.animated();
                    }
                    _ => {}
                }
            })
            .on_press(move |root: &mut Root, tx: &mut rune::Tx| shell::go(root, page, tx)));
    }
    nav
}

fn open_tree(root: &mut Root) {
    root.ui.tree_modal_open = true;
    if workdesk::online(root) && let Some(chat_id) = root.app.chat.chat_id.clone() {
        adapter::dispatch(root, Command::LoadTree { chat_id, include_reverted: true });
    }
}
