//! Local terminal only. No agent input, model client or daemon command can
//! reach the PTY. One owner waits for the shell, independent of blocked I/O.
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, TryLockError,
    mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
};
use std::thread;
use std::time::Duration;

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Bounded, in-memory presentation cache. A busy command can continue to
/// run indefinitely while the terminal is hidden. Nothing is spooled to disk.
pub(super) const HISTORY_ROWS: usize = 4096;

pub(super) struct Session {
    input: SyncSender<Vec<u8>>,
    control: Sender<Control>,
    shared: Arc<Shared>,
}

enum Control {
    Stop,
    Resize(PtySize),
    Io(String),
}

#[derive(Default)]
pub(super) struct Frame {
    pub lines: VecDeque<String>,
    pub screen: String,
    pub styles: Vec<Run>,
    pub hidden_lines: bool,
    pub alternate: bool,
    pub application_cursor: bool,
    pub ready: bool,
    pub error: Option<String>,
    pub end: Option<Result<u32, String>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Ink {
    pub foreground: vt100::Color,
    pub background: vt100::Color,
    pub bold: bool,
    pub underline: bool,
    pub inverse: bool,
    pub cursor: bool,
}

pub(super) struct Run {
    pub start: usize,
    pub end: usize,
    pub ink: Ink,
}

/// Convert visible cells to UTF-8 byte spans once per changed screen, never
/// on idle redraws or across scrollback. A wide glyph occupies two cells.
fn visible_screen(screen: &vt100::Screen) -> (String, Vec<Run>) {
    let (rows, cols) = screen.size();
    let cursor = (!screen.hide_cursor()).then(|| screen.cursor_position());
    let mut body = String::with_capacity(usize::from(rows.get()) * usize::from(cols.get()));
    let mut styles = Vec::<Run>::new();
    let mut used = 0;
    for row in 0..rows.get() {
        let start = body.len();
        let mut end = start;
        for col in 0..cols.get() {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let caret = cursor == Some((row, col));
            let pos = body.len();
            if cell.has_contents() {
                body.push_str(cell.contents());
            } else {
                body.push(' ');
                if !caret && !cell.inverse() && cell.bgcolor() == vt100::Color::Default {
                    continue;
                }
            }
            end = body.len();
            let ink = Ink {
                foreground: cell.fgcolor(),
                background: cell.bgcolor(),
                bold: cell.bold(),
                underline: cell.underline(),
                inverse: cell.inverse(),
                cursor: caret,
            };
            if ink != Ink::default() {
                if let Some(previous) = styles.last_mut()
                    && previous.ink == ink
                    && previous.end == pos
                {
                    previous.end = end;
                } else {
                    styles.push(Run {
                        start: pos,
                        end,
                        ink,
                    });
                }
            }
        }
        body.truncate(end);
        if end > start {
            used = end;
        }
        if !screen.row_wrapped(row) {
            body.push('\n');
        }
    }
    body.truncate(used);
    (body, styles)
}

struct Shared {
    wake: Wake,
    output: Mutex<Output>,
}

struct Output {
    parser: vt100::Parser<Events>,
    dirty: bool,
    ready: bool,
    error: Option<String>,
    end: Option<Result<u32, String>>,
}

struct Events {
    input: SyncSender<Vec<u8>>,
    lines: VecDeque<String>,
    hidden_lines: bool,
    // Track visual line continuations across VT screen scrolls.
    state: vt100::capture::BasicFormattedCaptureState,
    scratch: String,
}

impl vt100::Callbacks for Events {
    fn on_scroll(&mut self, row: vt100::capture::RowContents<'_>, alternate: bool) {
        if alternate {
            return;
        }
        self.scratch.clear();
        let _ = row.write_formatted_basic(&mut self.scratch, &mut self.state);
        let mut line: String = vt100::capture::basic_formatted_to_plain(&self.scratch).collect();
        // Keep history split by physical rows so unbroken output cannot
        // create an unbounded single string in the virtual list.
        if line.starts_with('\n') {
            line.remove(0);
        }
        if self.lines.len() == HISTORY_ROWS {
            self.lines.pop_front();
            self.hidden_lines = true;
        }
        self.lines.push_back(line);
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        command: char,
    ) {
        // ConPTY requests the starting cursor via DSR. Only reply with
        // numeric status, never terminal-supplied text or clipboard data.
        if first.is_none() && second.is_none() && command == 'n' && params == [&[6u16][..]] {
            let (row, col) = screen.cursor_position();
            let _ = self
                .input
                .try_send(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
        }
    }
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut Output)) {
        let wake = {
            let mut out = self
                .output
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            change(&mut out);
            !std::mem::replace(&mut out.dirty, true) || out.end.is_some()
        };
        if wake {
            (self.wake)();
        }
    }
}

fn dimensions(size: PtySize) -> (NonZeroU16, NonZeroU16) {
    (
        size.rows.try_into().unwrap_or(NonZeroU16::MIN),
        size.cols.try_into().unwrap_or(NonZeroU16::MIN),
    )
}

impl Session {
    pub fn start(
        cwd: PathBuf,
        size: PtySize,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (control, requests) = mpsc::channel();
        let (input, bytes) = mpsc::sync_channel(32);
        let (rows, cols) = dimensions(size);
        let events = Events {
            input: input.clone(),
            lines: VecDeque::new(),
            hidden_lines: false,
            state: Default::default(),
            scratch: String::new(),
        };
        let shared = Arc::new(Shared {
            wake: Arc::new(wake),
            output: Mutex::new(Output {
                parser: vt100::Parser::new_with_callbacks(rows, cols, 0, events),
                dirty: false,
                ready: false,
                end: None,
                error: None,
            }),
        });
        let task = shared.clone();
        let errors = control.clone();
        thread::Builder::new()
            .name("openo1-terminal".into())
            .spawn(move || {
                let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(&task, cwd, size, requests, errors, bytes)
                }))
                .unwrap_or_else(|_| Err("无法继续运行系统终端。".into()));
                task.update(|out| out.end = Some(end));
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            input,
            control,
            shared,
        })
    }

    /// Never queue UI work behind a parser processing a large output burst.
    pub fn take(&self, visible: bool) -> Result<Option<Frame>, ()> {
        let mut out = match self.shared.output.try_lock() {
            Ok(out) => out,
            Err(TryLockError::WouldBlock) => return Err(()),
            Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
        };
        if (!visible && out.end.is_none()) || !std::mem::take(&mut out.dirty) {
            return Ok(None);
        }
        let (screen, events) = out.parser.screen_and_callbacks_mut();
        let (body, styles) = visible_screen(screen);
        Ok(Some(Frame {
            screen: body,
            styles,
            alternate: screen.alternate_screen(),
            application_cursor: screen.application_cursor(),
            lines: std::mem::take(&mut events.lines),
            hidden_lines: std::mem::take(&mut events.hidden_lines),
            ready: out.ready,
            error: out.error.take(),
            end: out.end.take(),
        }))
    }

    pub fn send(&self, bytes: Vec<u8>) -> Result<(), &'static str> {
        self.input.try_send(bytes).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => "终端正忙，输入未发送。",
            mpsc::TrySendError::Disconnected(_) => "终端输入已关闭。",
        })
    }

    pub fn resize(&self, size: PtySize) {
        let _ = self.control.send(Control::Resize(size));
    }

    pub fn stop(&self) {
        let _ = self.control.send(Control::Stop);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn shell() -> CommandBuilder {
    let installed = std::env::var_os("ProgramFiles")
        .map(|path| PathBuf::from(path).join(r"PowerShell\7\pwsh.exe"))
        .filter(|path| path.is_file());
    let default = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut command = CommandBuilder::new(installed.unwrap_or(default));
    command.args(["-NoLogo", "-NoProfile", "-NoExit", "-Command",
        "[Console]::OutputEncoding = [Console]::InputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new($false); if (Get-Command Set-PSReadLineOption -ErrorAction Ignore) { Set-PSReadLineOption -HistorySaveStyle SaveNothing }"]);
    command
}

#[cfg(not(windows))]
fn shell() -> CommandBuilder {
    let mut command = CommandBuilder::new("/bin/sh");
    command.arg("-i");
    command.env("HISTFILE", "/dev/null");
    command
}

fn run(
    shared: &Arc<Shared>,
    cwd: PathBuf,
    size: PtySize,
    control: Receiver<Control>,
    errors: Sender<Control>,
    input: Receiver<Vec<u8>>,
) -> Result<u32, String> {
    // portable-pty falls back to HOME for missing paths. Never silently
    // start in a different directory when a chosen folder disappeared.
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("启动目录不可用，请重新选择目录。".into());
    }
    let pair = native_pty_system()
        .openpty(size)
        .map_err(|e| format!("无法创建伪终端。{e}"))?;
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let read_task = shared.clone();
    let read_errors = errors.clone();
    let read = thread::Builder::new()
        .name("openo1-terminal-output".into())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => read_task.update(|out| out.parser.process(&buf[..n])),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = read_errors.send(Control::Io(format!("终端输出已中断。{e}")));
                        break;
                    }
                }
            }
        })
        .map_err(|e| e.to_string())?;
    thread::Builder::new()
        .name("openo1-terminal-input".into())
        .spawn(move || {
            while let Ok(bytes) = input.recv() {
                if let Err(e) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
                    let _ = errors.send(Control::Io(format!("无法写入终端。{e}")));
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;

    let mut command = shell();
    command.cwd(cwd);
    command.env("TERM", "xterm-256color");
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("无法启动命令行。{e}"))?;
    drop(pair.slave);
    #[cfg(windows)]
    let job = match process_job(child.as_ref()) {
        Ok(job) => job,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("无法为终端建立进程组。{e}"));
        }
    };
    shared.update(|out| out.ready = true);
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.exit_code()),
            Err(e) => break Err(e.to_string()),
            Ok(None) => {}
        }
        match control.recv_timeout(Duration::from_millis(75)) {
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => break Err(String::new()),
            Ok(Control::Resize(next)) => match pair.master.resize(next) {
                Ok(()) => shared.update(|out| {
                    let (rows, cols) = dimensions(next);
                    out.parser.set_size(rows, cols);
                }),
                Err(e) => shared.update(|out| out.error = Some(format!("无法调整终端大小。{e}"))),
            },
            Ok(Control::Io(e)) => {
                // EOF and shell exit may race. Keep a genuine exit code.
                if let Ok(Some(status)) = child.try_wait() {
                    break Ok(status.exit_code());
                }
                break Err(e);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    };
    #[cfg(windows)]
    drop(job);
    if result.is_err() {
        #[cfg(unix)]
        stop_group(child.as_ref(), pair.master.as_ref());
        let _ = child.kill();
        let _ = child.wait();
    }
    // ConPTY can hold its output handle open until ClosePseudoConsole.
    // Keep reading on a separate thread while it drains the final bytes.
    drop(pair.master);
    #[cfg(windows)]
    let _ = read.join();
    #[cfg(not(windows))]
    drop(read);
    result
}

#[cfg(windows)]
fn process_job(child: &dyn Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let process = child
        .as_raw_handle()
        .ok_or_else(|| std::io::Error::other("缺少进程句柄"))?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the child owns the borrowed process handle. The non-inheritable
    // job handle is owned exactly once and closed on every exit path. The
    // structure and length match JobObjectExtendedLimitInformation.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

#[cfg(unix)]
fn stop_group(child: &dyn Child, master: &dyn portable_pty::MasterPty) {
    let Some(pid) = child
        .process_id()
        .and_then(|p| i32::try_from(p).ok())
        .filter(|p| *p > 1)
    else {
        return;
    };
    let foreground = master.process_group_leader();
    // SAFETY: the shell hasn't been reaped. Signal only a process group
    // verified to belong to the shell's own controlling terminal session.
    unsafe {
        for group in [foreground, Some(pid)].into_iter().flatten() {
            if group > 1 && libc::getsid(group) == pid && group != libc::getpgrp() {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
}
