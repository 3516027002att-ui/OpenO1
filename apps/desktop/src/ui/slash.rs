//! The command lives in the actual draft. The popup holds only a transient
//! selection, so undo, branch switches and retries use the same source of truth.
use super::{Root, composer, icons, motion, picker, tokens, widgets, workdesk};
use crate::app::Screen;
use openo1_protocol::WorkIntent::{self, Goal, Plan};
use rune::{
    Align, El, HasPopup, Key, KeyEvent, Mods, ScrollSpec, Side, TextEdit, Tx, col, row, text,
};

const POPUP: &str = "slash-commands";
const COMMANDS: [WorkIntent; 2] = [Plan, Goal];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Chat,
    Launch,
}

#[derive(Clone, Copy)]
pub(super) struct Menu {
    field: Field,
    active: WorkIntent,
    end: usize,
}

fn name(intent: WorkIntent) -> &'static str {
    match intent {
        Plan => "/plan",
        Goal => "/goal",
    }
}

fn title(intent: WorkIntent) -> &'static str {
    match intent {
        Plan => "只做计划",
        Goal => "持续执行",
    }
}

fn detail(intent: WorkIntent) -> &'static str {
    match intent {
        Plan => "只读分析，列出可执行的步骤和验收标准，先不做改动。",
        Goal => "持续推进目标并核对结果，需要你决定时会提问。",
    }
}

/// Match the exact text that will start the wire payload. Avoid scanning a
/// long pasted file for whitespace on every frame when it isn't a command.
pub(super) fn parse(input: &str) -> Option<(WorkIntent, &str)> {
    let input = input.trim_start();
    if !COMMANDS.iter().any(|&c| input.starts_with(name(c))) {
        return None;
    }
    WorkIntent::parse(input)
}

pub(super) fn missing_body(input: &str) -> Option<&'static str> {
    let (intent, body) = parse(input)?;
    body.is_empty().then_some(match intent {
        Plan => "请补充要规划的任务",
        Goal => "请补充要达成的目标",
    })
}

fn query(edit: &TextEdit) -> Option<&str> {
    if edit.is_composing() || edit.anchor != edit.focus || edit.focus == 0 {
        return None;
    }
    let prefix = edit.text.get(..edit.focus)?;
    COMMANDS
        .iter()
        .any(|&c| name(c).starts_with(prefix))
        .then_some(prefix)
}

impl Field {
    /// Check before adding any file text or quotes. A legacy daemon could
    /// otherwise run a plan as an ordinary, writable task.
    pub(super) fn issue(self, root: &Root) -> Option<&'static str> {
        self.issue_for(root, &self.edit(root).text)
    }

    pub(super) fn issue_for(self, root: &Root, input: &str) -> Option<&'static str> {
        let (intent, body) = parse(input)?;
        if body.is_empty() {
            return missing_body(input);
        }
        if root.app.conn.phase != crate::app::ConnPhase::Ready {
            return None;
        }
        let Some(health) = &root.app.health else {
            return Some("正在确认本机服务是否支持此命令");
        };
        if !health.work_intents || (self == Self::Launch && intent == Plan && !health.work_permissions) {
            return Some("请更新本机服务后再使用此命令");
        }
        None
    }

    pub(super) fn close(self, root: &mut Root) {
        if root.ui.slash.is_some_and(|menu| menu.field == self) {
            root.ui.slash = None;
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Chat => composer::INPUT,
            Self::Launch => workdesk::PROMPT,
        }
    }

    fn valid(self, root: &Root) -> bool {
        match self {
            Self::Chat => root.app.nav.screen == Screen::Chat,
            Self::Launch => {
                root.app.nav.screen == Screen::Work
                    && !workdesk::in_conversation(root)
                    && workdesk::drafts::bound(root)
            }
        }
    }

    fn edit(self, root: &Root) -> &TextEdit {
        match self {
            Self::Chat => &root.ui.composer,
            Self::Launch => &root.ui.new_work_prompt,
        }
    }

    fn edit_mut(self, root: &mut Root) -> &mut TextEdit {
        match self {
            Self::Chat => &mut root.ui.composer,
            Self::Launch => &mut root.ui.new_work_prompt,
        }
    }

    fn active(self, root: &Root) -> Option<WorkIntent> {
        let menu = root.ui.slash.filter(|m| m.field == self)?;
        let prefix = query(self.edit(root))?;
        (menu.end == prefix.len() && self.valid(root) && name(menu.active).starts_with(prefix))
            .then_some(menu.active)
    }

    fn changed(self, root: &mut Root) {
        let edit = self.edit(root);
        if edit.is_composing() {
            return;
        }
        root.ui.slash = query(edit).and_then(|prefix| {
            let active = COMMANDS
                .into_iter()
                .find(|&c| name(c).starts_with(prefix))?;
            self.valid(root).then_some(Menu {
                field: self,
                active,
                end: prefix.len(),
            })
        });
    }

    fn complete(self, root: &mut Root, intent: WorkIntent, tx: &mut Tx) {
        if self.active(root).is_none()
            || !query(self.edit(root)).is_some_and(|p| name(intent).starts_with(p))
        {
            return;
        }
        root.ui.slash = None;
        let edit = self.edit_mut(root);
        let end = edit.focus;
        // Typing / before existing prose may leave no delimiter. Insert one
        // when needed, but preserve every byte of the original body.
        let separator = edit.text[end..]
            .chars()
            .next()
            .filter(|c| c.is_whitespace());
        edit.set_selection(0, end);
        if let Some(separator) = separator {
            edit.insert(name(intent));
            edit.set_caret(name(intent).len() + separator.len_utf8());
        } else {
            edit.insert(&format!("{} ", name(intent)));
        }
        tx.focus(self.key(), false);
    }

    fn key_event(self, root: &mut Root, event: &KeyEvent, tx: &mut Tx) -> bool {
        if event.mods != Mods::NONE {
            return false;
        }
        let Some(active) = self.active(root) else {
            return false;
        };
        match event.key {
            Key::Escape => root.ui.slash = None,
            Key::Tab | Key::Enter => self.complete(root, active, tx),
            Key::Up | Key::Down => {
                if query(self.edit(root)) == Some("/") {
                    let active = if active == Plan { Goal } else { Plan };
                    if let Some(menu) = &mut root.ui.slash {
                        menu.active = active;
                    }
                    tx.scroll_into_view(option_key(active));
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn bind(self, root: &Root, field: El) -> El {
        let active = self.active(root);
        let field = field
            .key(self.key())
            .has_popup(HasPopup::Listbox)
            .expanded(active.is_some())
            .on_input_change(move |root: &mut Root, _| self.changed(root))
            .on_input_key(move |root: &mut Root, event, tx| self.key_event(root, event, tx))
            .on_focus_change(move |root: &mut Root, focused, _| {
                if !focused {
                    self.close(root);
                }
            });
        if let Some(active) = active {
            field.controls(POPUP).active_descendant(option_key(active))
        } else {
            field
        }
    }

    pub(super) fn with_badge(self, root: &Root, viewport: El) -> El {
        let edit = self.edit(root);
        let mut field = col().w_full().min_w(0.0).gap(4.0).child(viewport);
        if self.active(root).is_some() {
            return field;
        }
        let Some((intent, _)) = parse(&edit.text) else {
            return field;
        };
        let t = tokens::tokens();
        let badge = row()
            .key(format!("{}-command", self.key()))
            .role("button")
            .label(format!("移除 {}，保留正文", name(intent)))
            .help(detail(intent))
            .focusable(true)
            .disabled(edit.is_composing())
            .gap(4.0)
            .items_center()
            .px(7.0)
            .h(24.0)
            .radius(tokens::RADIUS_PILL)
            .fill(t.iris_a.alpha(0.09))
            .hover(t.text.alpha(0.06))
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE)
            .motion(motion::indicator())
            .child(
                text(title(intent))
                    .font(tokens::caption())
                    .color(t.accent_text),
            )
            .child(icons::icon("x", 12.0, t.accent_text))
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                if !self.valid(root) {
                    return;
                }
                let edit = self.edit_mut(root);
                if edit.is_composing()
                    || !matches!(parse(&edit.text), Some((c, _)) if c == intent)
                {
                    return;
                }
                let end = edit.text.len() - edit.text.trim_start().len() + name(intent).len();
                let end = end + usize::from(edit.text[end..].starts_with(' '));
                let caret = edit.focus.saturating_sub(end);
                edit.set_selection(0, end);
                edit.insert("");
                edit.set_caret(caret);
                root.ui.slash = None;
                tx.focus(self.key(), false);
            });
        let mut line = row()
            .w_full()
            .min_w(0.0)
            .gap(6.0)
            .items_center()
            .child(badge);
        if let Some(hint) = self.issue(root) {
            line = line.child(
                widgets::caption(hint)
                    .role("status")
                    .min_w(0.0)
                    .shrink()
                    .wrap_anywhere(),
            );
        }
        field = field.child(line);
        field
    }
}

fn option_key(intent: WorkIntent) -> String {
    format!("slash-{}", &name(intent)[1..])
}

pub(super) fn dismiss(root: &mut Root) -> bool {
    if root
        .ui
        .slash
        .is_some_and(|m| m.field.active(root).is_some())
    {
        root.ui.slash = None;
        return true;
    }
    false
}

/// Mount at the root so neither auto-grow nor the Work form scroller clips it.
pub(super) fn popup(root: &Root) -> Option<El> {
    let field = root.ui.slash?.field;
    let active = field.active(root)?;
    let prefix = query(field.edit(root))?;
    let t = tokens::tokens();
    let mut popup = col()
        .key(POPUP)
        .role("listbox")
        .label("选择命令，上下键切换，Tab 或回车补全，Esc 关闭")
        .anchored_fit(field.key(), Side::Top, Align::Start, 8.0)
        .anchored_in("stage")
        .w(340.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(5.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .preserve_focus_on_press(true)
        .hit()
        .raise();
    if !tokens::display_preferences().reduced_transparency() {
        popup = popup.shadow(5.0, 20.0, t.text.alpha(0.10));
    }
    let mut list = col()
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .shrink()
        .gap(2.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for (i, intent) in COMMANDS
        .into_iter()
        .filter(|&c| name(c).starts_with(prefix))
        .enumerate()
    {
        let item = picker::detail_option(
            &format!("{}   {}", name(intent), title(intent)),
            detail(intent),
            active == intent,
        )
        .key(option_key(intent))
        .preserve_focus_on_press(true)
        .on_hover(move |root: &mut Root| {
            if field.active(root).is_some()
                && query(field.edit(root)).is_some_and(|p| name(intent).starts_with(p))
                && let Some(menu) = &mut root.ui.slash
            {
                menu.active = intent;
            }
        })
        .on_press(move |root: &mut Root, tx: &mut Tx| field.complete(root, intent, tx));
        list = list.child(motion::popover_item(item, i));
    }
    if let Some(hint) = missing_body(&field.edit(root).text) {
        list = list.child(picker::heading(hint).role("status"));
    }
    Some(motion::popover(popup.child(list)))
}
