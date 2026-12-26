//! The thumb follows a drag directly. Only releasing or activating an option
//! changes the preference. Each setting has a stable, independent thumb.

use super::{Root, display, hint, motion, setting, tokens};
use crate::app::state::{SendKey, TokenDisplay};
use rune::{El, Phase, el, row, text};

const TAB: f32 = 99.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Preference {
    Send,
    Tokens,
}

impl Preference {
    fn apply(self, root: &mut Root, right: bool) {
        if root.app.prefs.display_loading {
            return;
        }
        let prefs = &mut root.app.prefs.display;
        let before = *prefs;
        match self {
            Self::Send => {
                prefs.send_key = if right {
                    SendKey::CtrlEnter
                } else {
                    SendKey::Enter
                }
            }
            Self::Tokens => {
                prefs.token_display = if right {
                    TokenDisplay::Output
                } else {
                    TokenDisplay::Total
                }
            }
        }
        if *prefs != before {
            display::save(root);
        }
    }

    pub(super) fn view(self, root: &Root) -> El {
        let prefs = root.app.prefs.display;
        let (name, label, description, options, right) = match self {
            Self::Send => (
                "send-key",
                "发送键",
                if prefs.send_key.enter_newline() {
                    "Chat 和 Work 中按回车换行。"
                } else {
                    "Chat 和 Work 中按 Shift + 回车换行。"
                },
                [("send-enter", "回车"), ("send-ctrl-enter", "Ctrl + 回车")],
                prefs.send_key == SendKey::CtrlEnter,
            ),
            Self::Tokens => (
                "token-display",
                "Token 统计",
                "显示在输入框下方，缓存命中量单独列出。",
                [("token-total", "总 Token"), ("token-output", "输出 Token")],
                prefs.token_display == TokenDisplay::Output,
            ),
        };
        let t = tokens::tokens();
        let position = root
            .ui
            .settings
            .indicator_drag
            .filter(|(kind, _)| *kind == self)
            .map_or(if right { 1.0 } else { 0.0 }, |(_, value)| value);
        let mut indicator = el()
            .key(format!("{name}-indicator"))
            .size(TAB - 6.0, 28.0)
            .pin(Some(3.0 + position * TAB), Some(3.0), None, None)
            .radius(14.0)
            .fill(t.card)
            .border(1.0, t.separator)
            .motion(motion::indicator());
        if !tokens::display_preferences().reduced_transparency() {
            indicator = indicator.shadow(1.0, 4.0, t.text.alpha(0.09));
        }
        let mut group = row()
            .key(name)
            .role("radiogroup")
            .label(label)
            .size(2.0 * TAB, 34.0)
            .radius(17.0)
            .fill(t.bg.mix(t.text, 0.055))
            .child(indicator);
        for (index, (key, option)) in options.into_iter().enumerate() {
            let selected = right == (index == 1);
            let control = el()
                .key(key)
                .role("radio")
                .label(option)
                .checked(selected)
                .focusable(true)
                .focus_ring(1.5, 1.0, t.iris_a)
                .size(TAB, 34.0)
                .center()
                .radius(17.0)
                .hover(t.text.alpha(0.025))
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(text(option).font(tokens::body()).color(if selected {
                    t.accent_text
                } else {
                    t.text_secondary
                }))
                .on_drag(move |root: &mut Root, drag, tx| {
                    let active = root
                        .ui
                        .settings
                        .indicator_drag
                        .is_some_and(|(kind, _)| kind == self);
                    let position = (index as f32 + drag.dx / TAB).clamp(0.0, 1.0);
                    match drag.phase {
                        Phase::Move if active || drag.dx.abs() >= 4.0 => {
                            root.ui.settings.indicator_drag = Some((self, position));
                            tx.instant();
                        }
                        Phase::Up if active => {
                            root.ui.settings.indicator_drag = None;
                            if !drag.cancelled() {
                                self.apply(root, position >= 0.5);
                            }
                            tx.animated();
                        }
                        _ => {}
                    }
                })
                .on_press(move |root: &mut Root| self.apply(root, index == 1));
            group = group.child(control);
        }
        setting(label, Some(hint(description)), group)
    }
}
