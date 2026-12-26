//! The local shell and the daemon's agent receipts share a pane, never an
//! input stream. Opening this pane or staging a file starts no subprocess.
mod agent;
mod process;
mod screen;

use super::{Space, explorer};
use crate::app::{RightTab, ToastKind};
use crate::ui::{Root, icons, motion, shell, tokens, widgets};
use portable_pty::PtySize;
use process::{HISTORY_ROWS, Session};
use rune::{
    El, GrowthSpec, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;
use widgets::Tone;

const INPUT: &str = "terminal-input";
const SHELL: &str = if cfg!(windows) { "PowerShell" } else { "sh" };

#[derive(Default)]
pub(super) struct Terminal {
    session: Option<Session>,
    cwd: Option<PathBuf>,
    ready: bool,
    stopping: bool,
    agent: bool,
    commands: agent::History,
    direct: bool,
    draft: TextEdit,
    staged: Option<PathBuf>,
    size: PtySize,
    status: Option<String>,
    issue: Option<String>,
    history: VecDeque<(String, String)>,
    sequence: u64,
    clipped: bool,
    alternate: bool,
    screen: String,
    styles: Vec<process::Run>,
    application_cursor: bool,
}

impl Terminal {
    pub(super) fn source(&self) -> &'static str {
        if self.agent {
            "terminal:agent"
        } else {
            "terminal:local"
        }
    }
}

fn interpreter(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "py" if cfg!(windows) => Some("python"),
        "py" => Some("python3"),
        "js" | "mjs" | "cjs" => Some("node"),
        "rb" => Some("ruby"),
        "php" => Some("php"),
        "sh" => Some("bash"),
        "ps1" if cfg!(windows) => Some("&"),
        "ps1" => Some("pwsh -File"),
        _ => None,
    }
}

pub(super) fn supports(path: &Path) -> bool {
    interpreter(path).is_some()
}

fn command_line(path: &Path) -> Option<String> {
    let interpreter = interpreter(path)?;
    let path = path.to_str()?;
    if path.chars().any(char::is_control) {
        return None;
    }
    // PowerShell recognises typographic single quotes as delimiters too.
    #[cfg(windows)]
    let path = {
        if path.contains(['\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}']) {
            return None;
        }
        path.replace('\'', "''")
    };
    #[cfg(not(windows))]
    let path = path.replace('\'', "'\\''");
    Some(format!("{interpreter} '{path}'"))
}

pub(super) fn prepare_script(root: &mut Root, path: PathBuf, tx: &mut Tx) {
    let Ok(path) = std::path::absolute(&path) else {
        root.app.toast(ToastKind::Warning, "无法确定脚本路径。");
        return;
    };
    let Some(command) = command_line(&path) else {
        root.app
            .toast(ToastKind::Warning, "暂不支持此脚本类型或路径。");
        return;
    };
    let ed = &mut root.ui.editor;
    ed.space = Space::Terminal;
    let term = &mut ed.terminal;
    term.agent = false;
    term.direct = false;
    if !term.draft.text.is_empty() || term.draft.is_composing() {
        root.app.toast(
            ToastKind::Info,
            "已保留终端输入。请先清空输入框，再选择脚本。",
        );
    } else {
        term.draft = TextEdit::new(command);
        term.staged = Some(path);
    }
    shell::show_panel(root, RightTab::Editor);
    tx.focus_when_shown(INPUT, false);
    tx.request_poll();
}

fn start_directory(root: &Root) -> Option<PathBuf> {
    let ed = &root.ui.editor;
    ed.terminal
        .staged
        .as_ref()
        .and_then(|p| p.parent())
        .map(Path::to_owned)
        .or_else(|| explorer::directory(root))
        .or_else(|| {
            ed.docs
                .get(&ed.active?)
                .filter(|d| !d.scratch)?
                .path
                .parent()
                .map(Path::to_owned)
        })
        .or_else(std::env::home_dir)
        .and_then(|path| {
            if path.is_absolute() {
                Some(path)
            } else {
                std::path::absolute(path).ok()
            }
        })
}

fn start(root: &mut Root, tx: &mut Tx) {
    if root.app.is_preview() || root.ui.editor.terminal.session.is_some() {
        return;
    }
    let Some(directory) = start_directory(root) else {
        root.app.toast(ToastKind::Warning, "请先选择一个启动目录。");
        return;
    };
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let t = &mut root.ui.editor.terminal;
    match Session::start(directory.clone(), t.size, move || handle.wake()) {
        Ok(session) => {
            t.session = Some(session);
            t.cwd = Some(directory);
            t.ready = false;
            t.direct = false;
            t.stopping = false;
            t.issue = None;
            t.status = None;
            t.history.clear();
            t.screen.clear();
            t.styles.clear();
            t.application_cursor = false;
            t.clipped = false;
            t.alternate = false;
            tx.focus_when_shown(INPUT, false);
        }
        Err(error) => t.issue = Some(format!("无法启动终端。{error}")),
    }
}

fn stop(root: &mut Root) {
    let t = &mut root.ui.editor.terminal;
    if let Some(session) = &t.session {
        t.stopping = true;
        t.direct = false;
        session.stop();
    }
}

fn send(term: &mut Terminal, bytes: Vec<u8>) -> bool {
    let Some(session) = term
        .session
        .as_ref()
        .filter(|_| term.ready && !term.stopping)
    else {
        term.issue = Some("请先启动本机终端。".into());
        return false;
    };
    match session.send(bytes) {
        Ok(()) => {
            term.issue = None;
            true
        }
        Err(e) => {
            term.issue = Some(e.into());
            false
        }
    }
}

fn submit(root: &mut Root, tx: &mut Tx) {
    let ed = &mut root.ui.editor;
    let t = &mut ed.terminal;
    if t.agent || t.draft.is_composing() || t.direct {
        return;
    }
    if let Some(path) = &t.staged
        && ed
            .docs
            .values()
            .any(|doc| doc.path == *path && (doc.dirty() || doc.saving))
    {
        t.issue = Some("脚本有未保存的更改，请先返回编辑器保存。".into());
        return;
    }
    if t.draft.text.chars().any(char::is_control) {
        t.issue = Some("每次只发送一行，输入中不能包含控制字符。".into());
        return;
    }
    let mut bytes = t.draft.text.as_bytes().to_vec();
    bytes.push(b'\r');
    if send(t, bytes) {
        t.draft.replace_text("");
        t.staged = None;
        tx.focus(INPUT, false);
    }
}

fn input_key(root: &mut Root, event: &KeyEvent, _: &mut Tx) -> bool {
    let t = &mut root.ui.editor.terminal;
    if t.draft.is_composing() || t.agent || !t.ready || t.stopping {
        return false;
    }
    if event.is_command('c') && t.draft.selected().is_empty() {
        send(t, vec![3]);
        return true;
    }
    if !t.direct {
        return false;
    }
    let arrow = |code| vec![27, if t.application_cursor { b'O' } else { b'[' }, code];
    let bytes = match &event.key {
        Key::Enter => b"\r".to_vec(),
        Key::Tab if !event.mods.shift => b"\t".to_vec(),
        Key::Backspace => vec![127],
        Key::Delete => b"\x1b[3~".to_vec(),
        Key::Escape => vec![27],
        Key::Up => arrow(b'A'),
        Key::Down => arrow(b'B'),
        Key::Right => arrow(b'C'),
        Key::Left => arrow(b'D'),
        Key::Home => arrow(b'H'),
        Key::End => arrow(b'F'),
        Key::PageUp => b"\x1b[5~".to_vec(),
        Key::PageDown => b"\x1b[6~".to_vec(),
        Key::Command('v') => return false,
        Key::Command(c) if c.is_ascii_lowercase() && !event.mods.alt && !event.mods.shift => {
            vec![*c as u8 - b'a' + 1]
        }
        // Committed text is sent through on_change, including IME commits.
        _ => return false,
    };
    send(t, bytes);
    true
}

fn input_changed(root: &mut Root, _: &mut Tx) {
    let t = &mut root.ui.editor.terminal;
    if t.draft.is_composing() {
        return;
    }
    if t.draft.text.is_empty() {
        t.staged = None;
    }
    if t.direct && !t.draft.text.is_empty() {
        let bytes = t.draft.text.as_bytes().to_vec();
        if !t.draft.text.chars().any(char::is_control) && send(t, bytes) {
            t.draft.replace_text("");
        } else {
            t.direct = false;
        }
    }
}

fn resize(root: &mut Root, [_, _, width, height]: [f32; 4]) {
    let term = &mut root.ui.editor.terminal;
    let size = PtySize {
        rows: ((height - 12.0) / 19.0).floor().clamp(4.0, 600.0) as u16,
        cols: ((width - 24.0) / 8.0).floor().clamp(20.0, 600.0) as u16,
        pixel_width: width as u16,
        pixel_height: height as u16,
    };
    if (size.cols, size.rows) != (term.size.cols, term.size.rows) {
        term.size = size;
        if let Some(session) = term.session.as_ref().filter(|_| !term.stopping) {
            session.resize(size);
        }
    }
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let history_changed = agent::poll(root, tx);
    let term = &mut root.ui.editor.terminal;
    let Some(session) = &term.session else {
        return history_changed;
    };
    let visible = root.app.nav.right_tab == RightTab::Editor
        && !root.app.prefs.right_collapsed
        && root.ui.editor.space == Space::Terminal
        && !term.agent;
    // While covered, keep output on the reader thread. A session exit
    // still wakes the UI; reopening the panel requests a fresh frame.
    let frame = match session.take(visible) {
        Ok(Some(frame)) => frame,
        Ok(None) => return history_changed,
        Err(()) => {
            tx.wake_after(Duration::from_millis(12));
            return history_changed;
        }
    };
    let first = frame.ready && !term.ready;
    term.ready = frame.ready;
    term.alternate = frame.alternate;
    term.screen = frame.screen;
    term.styles = frame.styles;
    term.application_cursor = frame.application_cursor;
    term.clipped |= frame.hidden_lines;
    for line in frame.lines {
        if term.history.len() == HISTORY_ROWS {
            term.history.pop_front();
            term.clipped = true;
        }
        term.sequence = term.sequence.wrapping_add(1);
        term.history
            .push_back((format!("pty-{}", term.sequence), line));
    }
    if frame.error.is_some() {
        term.issue = frame.error;
    }
    if let Some(result) = frame.end {
        term.status = Some(match result {
            _ if term.stopping => "已停止".into(),
            Ok(code) => format!("已退出 · {code}"),
            Err(e) => {
                term.issue = Some(e);
                "终端已关闭".into()
            }
        });
        term.session = None;
        term.ready = false;
        term.direct = false;
        term.stopping = false;
    }
    if visible && first && term.ready && !term.stopping {
        tx.focus_when_shown(INPUT, false);
    }
    visible || history_changed
}

fn output(root: &Root) -> El {
    let term = &root.ui.editor.terminal;
    let palette = tokens::tokens();
    let mut viewport = col()
        .key("terminal-output")
        .role("log")
        .label("本机终端输出")
        .on_mount(|_: &mut Root, tx| tx.request_poll())
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .w_full()
        .padding(10.0)
        .fill(palette.sidebar_bg)
        .radius(9.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .on_layout(resize);
    if term.session.is_none() && term.screen.is_empty() && term.history.is_empty() {
        return viewport
            .items_center()
            .justify_center()
            .gap(8.0)
            .child(icons::icon("terminal", 23.0, palette.accent_text))
            .child(text(SHELL).font(tokens::section()).color(palette.text))
            .child(widgets::caption("使用本机用户权限，命令和输出不会自动发给 AI。").wrap());
    }
    if !term.alternate && !term.history.is_empty() {
        let color = palette.text;
        if term.clipped {
            viewport = viewport.child(widgets::caption("仅显示最近的终端输出。"));
        }
        viewport = viewport.child(
            col()
                .key("terminal-scrollback")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    term.history.len(),
                    19.0,
                    |root: &Root, i| root.ui.editor.terminal.history[i].0.as_str().into(),
                    move |root: &Root, i| {
                        let line = &root.ui.editor.terminal.history[i].1;
                        text(line.clone())
                            .font(tokens::mono())
                            .color(color)
                            .min_h(19.0)
                            .w_full()
                            .wrap_anywhere()
                            .selectable(true)
                    },
                )
                .virtual_rows_version(term.sequence)
                .virtual_overscan(0.6, 0.25),
        );
    }
    viewport.child(
        text(&term.screen)
            .key("terminal-screen")
            .font(tokens::mono())
            .spans(screen::spans(&term.styles, term.ready && term.direct))
            .w_full()
            .color(palette.text)
            .wrap_anywhere()
            .selectable(true),
    )
}

fn command_bar(t: &Terminal) -> El {
    let palette = tokens::tokens();
    let available = t.ready && !t.stopping;
    let mut field = text_input(&t.draft, tokens::mono())
        .key(INPUT)
        .single_line()
        .label("本机终端输入")
        .placeholder(
            if t.direct {
                "按键直接发送"
            } else {
                "输入命令或回复程序"
            },
            palette.text_tertiary,
        )
        .color(palette.text)
        .min_w(0.0)
        .grow(1.0)
        .h(30.0)
        .on_edit(|root: &mut Root| &mut root.ui.editor.terminal.draft)
        .on_input_key(input_key)
        .on_input_paste(|root: &mut Root, paste, _| {
            let t = &mut root.ui.editor.terminal;
            // Never stream pasted text directly into a live shell.
            t.direct = false;
            if paste.text().chars().any(char::is_control) {
                t.issue = Some("请一次粘贴一行命令，避免意外执行多条命令。".into());
                true
            } else {
                false
            }
        })
        .on_input_change(input_changed)
        .on_submit(submit);
    if !available {
        field = field.help("启动后按回车发送");
    }
    let mut bar = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .pl(8.0)
        .pr(3.0)
        .gap(6.0)
        .h(38.0)
        .radius(9.0)
        .border(
            1.0,
            if t.draft.focused {
                palette.accent
            } else {
                palette.separator
            },
        )
        .child(icons::icon("terminal", 15.0, palette.text_tertiary))
        .child(field);
    if !t.direct {
        bar = bar.child(
            widgets::button_tx("发送", Tone::Secondary, submit)
                .key("terminal-send")
                .help("发送到本机终端    Enter")
                .px(8.0)
                .disabled(!available),
        );
    }
    bar
}

pub(super) fn view(root: &Root, width: f32) -> El {
    let term = &root.ui.editor.terminal;
    let palette = tokens::tokens();
    let mut tabs = row()
        .key("terminal-mode")
        .role("tablist")
        .label("终端来源")
        .w_full()
        .items_center()
        .gap(3.0)
        .px(9.0)
        .h(42.0)
        .child(
            widgets::tab_chip("本机", !term.agent, |root| {
                root.ui.editor.terminal.agent = false;
            })
            .key("terminal-local")
            .px(9.0),
        )
        .child(
            widgets::tab_chip("Agent 记录", term.agent, |root| {
                let term = &mut root.ui.editor.terminal;
                term.agent = true;
                term.direct = false;
            })
            .key("terminal-agent")
            .px(9.0),
        )
        .child(el().grow(1.0));
    if !term.agent {
        if term.session.is_some() {
            tabs = tabs
                .child(
                    widgets::button("中断", Tone::Ghost, |root| {
                        send(&mut root.ui.editor.terminal, vec![3]);
                    })
                    .key("terminal-interrupt")
                    .help("发送 Ctrl + C")
                    .px(7.0)
                    .disabled(!term.ready || term.stopping),
                )
                .child(
                    widgets::button("停止", Tone::Secondary, stop)
                        .key("terminal-stop")
                        .px(7.0)
                        .disabled(term.stopping)
                        .help("结束此终端及其子进程"),
                );
        } else {
            tabs = tabs.child(
                widgets::button_tx(
                    if width > 390.0 {
                        "启动终端"
                    } else {
                        "启动"
                    },
                    Tone::Secondary,
                    start,
                )
                .key("terminal-start")
                .px(9.0)
                .disabled(root.app.is_preview()),
            );
        }
    }
    let pane = col()
        .key("terminal")
        .role("region")
        .label("命令行")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(tabs);
    if term.agent {
        return pane.child(agent::view(root));
    }
    let directory = if term.session.is_some() {
        term.cwd.clone()
    } else {
        start_directory(root)
    };
    let path = directory
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "未选择目录".into());
    let state = if term.stopping {
        "停止中…"
    } else if term.ready {
        SHELL
    } else if term.session.is_some() {
        "启动中…"
    } else {
        term.status.as_deref().unwrap_or(SHELL)
    };
    let mut body = col()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .px(10.0)
        .pb(10.0)
        .gap(7.0)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(7.0)
                .child(motion::status_text(widgets::caption(state).color(
                    if term.ready {
                        palette.success
                    } else {
                        palette.text_secondary
                    },
                )))
                .child(
                    widgets::caption(&format!("启动目录 · {path}"))
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate_middle()
                        .help(path),
                ),
        )
        .child(crate::ui::annotations::selectable(
            output(root),
            term.source().into(),
            None,
        ));
    if let Some(issue) = &term.issue {
        body = body.child(widgets::caption(issue).color(palette.error).wrap_anywhere());
    }
    if term.staged.is_some() {
        body = body
            .child(widgets::caption("将运行磁盘中的脚本。请核对命令后发送。").wrap())
            .child(widgets::mono(&term.draft.text).wrap_anywhere().max_h(76.0));
    }
    if term.session.is_some() {
        body = body.child(
            row()
                .w_full()
                .gap(4.0)
                .items_center()
                .child(
                    widgets::caption("本机用户权限")
                        .help("命令不受 Agent 项目权限限制，内容不会自动发送给 AI。"),
                )
                .child(el().grow(1.0))
                .child(
                    widgets::button_tx(
                        "按键直通",
                        if term.direct {
                            Tone::Secondary
                        } else {
                            Tone::Ghost
                        },
                        |root, tx| {
                            let term = &mut root.ui.editor.terminal;
                            term.direct = !term.direct;
                            tx.focus(INPUT, false);
                        },
                    )
                    .key("terminal-direct")
                    .checked(term.direct)
                    .px(8.0)
                    .help("方向键、Tab、文字直接发送给程序，粘贴仍需确认")
                    .disabled(
                        !term.ready
                            || term.stopping
                            || !term.draft.text.is_empty()
                            || term.draft.is_composing(),
                    ),
                ),
        );
    }
    pane.child(body.child(command_bar(term)))
}
