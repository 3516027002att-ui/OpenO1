//! Explicit Windows service actions. A normal launch or reconnect never starts
//! a process. The existing launcher owns binary selection and log redirection.
use std::fs::{File, TryLockError};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant};

use crate::api::dto::HealthResponse;
use crate::api::{self, Client};
use crate::app::{Command, ToastKind};
use crate::features::system;
use crate::ui::{Root, adapter};

const CHANGED: &str = "本机服务已变化，请重新连接后再试。";
const LOCK_ERROR: &str = "无法确认本机服务状态，请检查数据目录权限。";
const BUSY: &str = "还有对话、任务、记忆整理或审批正在处理，完成后才能退出或重启服务。";
const START_ERROR: &str = "本机服务启动失败，请检查服务日志或运行 OpenO1.cmd。";

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Status,
    Restart,
    Quit,
}

pub(crate) fn status(root: &mut Root, tx: &mut rune::Tx) {
    run(root, tx, Action::Status);
}

pub(crate) fn restart(root: &mut Root, tx: &mut rune::Tx) {
    run(root, tx, Action::Restart);
}

pub(crate) fn quit(root: &mut Root, tx: &mut rune::Tx) {
    run(root, tx, Action::Quit);
}

fn run(root: &mut Root, tx: &mut rune::Tx, action: Action) {
    if root.ui.service_busy {
        root.app.toast(ToastKind::Info, "正在处理本机服务请求。");
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let previous = root.app.client().cloned();
    root.ui.service_busy = true;
    tx.request_poll();
    if rune::task::spawn("openo1-service", move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            perform(action, previous.as_ref())
        }))
        .unwrap_or(Err("本机服务操作中断，请重新查看服务状态。"));
        handle.update(move |root, tx| {
            root.ui.service_busy = false;
            match result {
                Ok(_) if action == Action::Quit => {
                    if let Some(handle) = &root.ui.handle {
                        handle.request_quit();
                    }
                }
                Ok(message) => {
                    if action == Action::Restart {
                        adapter::dispatch(root, Command::Connect);
                    }
                    root.app.toast(ToastKind::Info, message);
                }
                Err(message) => {
                    if let Some(handle) = &root.ui.handle {
                        handle.open();
                    }
                    root.app.toast(ToastKind::Warning, message);
                    if message == CHANGED {
                        adapter::dispatch(root, Command::Connect);
                    }
                }
            }
            tx.request_poll();
        });
    })
    .is_err()
    {
        root.ui.service_busy = false;
        if let Some(handle) = &root.ui.handle {
            handle.open();
        }
        root.app
            .toast(ToastKind::Warning, "无法启动本机服务管理请求。");
    }
}

fn read_health() -> Result<(api::Endpoint, Client, HealthResponse), &'static str> {
    let endpoint = api::discover().map_err(|e| e.connection_issue().message())?;
    let client = Client::new(endpoint.base_url.clone(), endpoint.token.clone());
    let health = system::health(&client).map_err(|e| e.connection_issue().message())?;
    if health.pid != endpoint.pid || health.api_version != "v1" {
        return Err(CHANGED);
    }
    Ok((endpoint, client, health))
}

// The OS lock also covers the interval between discovery removal and process
// teardown. Never treat an HTTP error or a missing discovery file as a stop.
fn lock_free(home: &Path) -> Result<bool, &'static str> {
    let file = match File::options()
        .read(true)
        .write(true)
        .open(home.join("daemon.lock"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(LOCK_ERROR),
    };
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(_) => Err(LOCK_ERROR),
    }
}

fn stop(home: &Path, previous: Option<&Client>) -> Result<(), &'static str> {
    if lock_free(home)? {
        return Ok(());
    }
    let (endpoint, client, h) = read_health()?;
    if previous.is_some_and(|old| !old.same_daemon(&client)) {
        return Err(CHANGED);
    }
    if !h.idle_shutdown {
        return Err("旧版本机服务不支持安全关停，请先在原启动窗口退出服务。");
    }
    if h.active_chats != 0 || h.active_works != 0 || h.pending_approvals != 0 || h.dream_running {
        return Err(BUSY);
    }
    let reply: serde_json::Value = client
        .post_json(
            "/v1/system/shutdown",
            &[],
            &serde_json::json!({
                "expected_pid": endpoint.pid,
                "expected_started_at_ms": endpoint.started_at_ms,
            }),
            None,
        )
        .map_err(|e| match e.code() {
            Some("busy") => BUSY,
            Some("daemon_changed" | "runtime_shutting_down") => CHANGED,
            _ => "未收到关停确认，请重新查看本机服务状态。",
        })?;
    if reply["stopping"] != true || reply["pid"] != endpoint.pid {
        return Err(CHANGED);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while !lock_free(home)? {
        if Instant::now() >= deadline {
            return Err("本机服务仍在关闭，请稍后查看服务状态。");
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Ok(())
}

/// Resolve only the executable's own distribution or its Cargo build tree.
/// A user-selected workspace must never supply the script being executed.
fn launcher() -> Result<PathBuf, &'static str> {
    let exe = std::env::current_exe().map_err(|_| START_ERROR)?;
    let dir = exe.parent().ok_or(START_ERROR)?;
    dir.ancestors()
        .filter(|base| dir == *base || dir.starts_with(base.join("apps/desktop/target")))
        .map(|base| base.join("OpenO1.ps1"))
        .find(|path| path.is_file())
        .ok_or("找不到 OpenO1.ps1，已保留当前服务。")
}

fn perform(action: Action, previous: Option<&Client>) -> Result<String, &'static str> {
    let home = api::discovery::home_dir().map_err(|_| LOCK_ERROR)?;
    let home = std::path::absolute(home).map_err(|_| LOCK_ERROR)?;
    if action == Action::Status {
        if lock_free(&home)? {
            return Ok("本机服务未运行，可选择「重启本机服务」。".into());
        }
        let (_, _, h) = read_health()?;
        return Ok(format!(
            "本机服务{} · PID {} · 对话 {} · 任务 {} · 待审批 {} · 记忆整理{}",
            if h.status == "ok" { "正常" } else { "异常" },
            h.pid,
            h.active_chats,
            h.active_works,
            h.pending_approvals,
            if h.dream_running { "中" } else { "空闲" },
        ));
    }
    if action == Action::Quit {
        stop(&home, previous)?;
        return Ok(String::new());
    }
    let script = launcher()?;
    let repo = script.parent().ok_or(START_ERROR)?;
    let powershell = PathBuf::from(std::env::var_os("SystemRoot").ok_or(START_ERROR)?)
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let release = repo.join("target/release/openo1d.exe").is_file();
    if !powershell.is_file() || (!release && !repo.join("target/debug/openo1d.exe").is_file()) {
        return Err("未找到本机服务启动程序，已保留当前服务。");
    }
    stop(&home, previous)?;
    let mut command = Process::new(powershell);
    command
        .current_dir(repo)
        .env("OPENO1_HOME", &home)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg("-DaemonOnly")
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if release && !cfg!(debug_assertions) {
        command.arg("-Release");
    }
    if !command.status().is_ok_and(|s| s.success()) {
        return Err(START_ERROR);
    }
    let (_, client, h) = read_health()?;
    if previous.is_some_and(|old| old.same_daemon(&client)) || h.status != "ok" {
        return Err(START_ERROR);
    }
    Ok(format!("本机服务已启动 · PID {}", h.pid))
}
