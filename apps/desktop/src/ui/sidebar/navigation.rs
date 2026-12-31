use super::{ROW_H, button, search, search_field, selected_surface};
use crate::app::Screen;
use crate::ui::{Root, icons, shell, tokens};
use rune::{El, TextStyle, col, el, row, text};

pub(in crate::ui) fn rail(root: &Root, width: f32) -> El {
    col()
        .key("sidebar-rail")
        .role("navigation")
        .label("快捷导航")
        .w(width)
        .min_w(width)
        .h_full()
        .py(8.0)
        .items_center()
        .fill(tokens::tokens().sidebar_bg)
        .child(tools(root, true))
        .child(el().grow(1.0))
        .child(footer(root, true))
}

fn shortcut(icon: &'static str, label: &str, keys: &str, current: bool, rail: bool) -> El {
    let t = tokens::tokens();
    let ink = if current { t.accent_text } else { t.text };
    let glyph = icons::icon(
        icon,
        if rail { 19.0 } else { 16.0 },
        if current {
            t.accent_text
        } else {
            t.text_secondary
        },
    );
    let mut control = button(label, false).radius(tokens::RADIUS_SM).gap(8.0);
    control = if rail {
        let tip = if keys.is_empty() {
            label.to_owned()
        } else {
            format!("{label}   {keys}")
        };
        control
            .size(ROW_H, ROW_H)
            .px(0.0)
            .center()
            .help(tip)
            .child(glyph)
    } else {
        let mut line = control.w_full().h(34.0).child(glyph).child(
            text(label)
                .font(TextStyle::new(14.0, if current { 580.0 } else { 450.0 }).lh(20.0))
                .color(ink)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
        if !keys.is_empty() {
            line = line.child(text(keys).font(tokens::caption()).color(t.text_tertiary));
        }
        line
    };
    if current {
        selected_surface(control)
    } else {
        control
    }
}

pub(super) fn tools(root: &Root, rail: bool) -> El {
    let t = tokens::tokens();
    let nav = &root.app.nav;
    let work = nav.screen == Screen::Work;
    let create = shortcut(
        "compose",
        if work { "新建任务" } else { "新对话" },
        "Ctrl + N",
        false,
        rail,
    )
    .h(ROW_H)
    .fill(t.card)
    .border(1.0, t.separator);
    let mut tools = col()
        .w_full()
        .gap(if rail { 6.0 } else { 2.0 })
        .items_center()
        .child(if work {
            create.key("sidebar-new-work").on_press(shell::new_work)
        } else {
            create.key("sidebar-new-chat").on_press(shell::new_chat)
        })
        .child(if !rail && root.ui.shell.searching {
            search_field(root)
        } else {
            shortcut(
                "search",
                if work { "查找任务" } else { "查找会话" },
                "Ctrl + K",
                false,
                rail,
            )
            .key("sidebar-search")
            .expanded(false)
            .on_press(search)
        });
    if !work {
        let label = if nav.temporary {
            "结束临时聊天"
        } else {
            "临时聊天"
        };
        tools = tools.child(
            shortcut(
                "clock",
                label,
                "",
                nav.temporary && nav.screen == Screen::Chat,
                rail,
            )
            .key("sidebar-temporary-chat")
            .checked(nav.temporary)
            .on_press(shell::temporary_chat),
        );
    }
    let library = nav.screen == Screen::Library;
    tools.child(
        shortcut("library", "资料库", "", library, rail)
            .key("sidebar-library")
            .checked(library)
            .on_press(|root: &mut Root, tx: &mut rune::Tx| shell::go(root, Screen::Library, tx)),
    )
}

pub(super) fn footer(root: &Root, rail: bool) -> El {
    let prefs = root.app.nav.screen == Screen::Settings;
    let settings = shortcut("settings", "设置", "", prefs, rail)
        .key("sidebar-preferences")
        .checked(prefs)
        .on_press(|root: &mut Root, tx: &mut rune::Tx| shell::go(root, Screen::Settings, tx));
    let keyboard = el()
        .key("sidebar-shortcuts")
        .role("button")
        .label("键盘快捷键")
        .help("键盘快捷键   ?")
        .focusable(true)
        .size(ROW_H, ROW_H)
        .radius(tokens::RADIUS_SM)
        .center()
        .hover(tokens::tokens().text.alpha(0.06))
        .press(tokens::tokens().press_overlay)
        .press_scale(crate::ui::motion::PRESS_SCALE)
        .child(icons::icon("keyboard", 16.0, tokens::tokens().text))
        .on_press(|root: &mut Root, tx: &mut rune::Tx| {
            shell::go_settings(root, crate::app::state::SettingsTab::Shortcuts, tx)
        });
    let divider = el().h(1.0).fill(tokens::tokens().separator);
    if rail {
        col()
            .items_center()
            .gap(4.0)
            .child(divider.w(26.0))
            .child(keyboard)
            .child(settings)
    } else {
        col().w_full().gap(8.0).child(divider.w_full()).child(
            row()
                .w_full()
                .items_center()
                .gap(4.0)
                .child(settings.grow(1.0).min_w(0.0))
                .child(keyboard),
        )
    }
}
