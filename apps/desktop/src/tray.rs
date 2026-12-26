//! Windows owns the notification area. Keep the window reachable if Explorer
//! is late or unavailable, and keep shell registration off Rune's UI thread.
use crate::app::{ConnPhase, ToastKind};
use crate::service_control;
use crate::ui::{self, Root};
use rune::{AppHandle, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, Tx};

pub(crate) struct DesktopTray {
    native: Tray,
    displayed: Status,
    normal_icon: TrayIcon,
    pending_icon: TrayIcon,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Status {
    phase: ConnPhase,
    pid: Option<u32>,
    busy: bool,
    pending: usize,
}

impl Status {
    fn read(root: &Root) -> Self {
        let phase = root.app.conn.phase;
        Self {
            phase,
            pid: root
                .app
                .health
                .as_ref()
                .filter(|_| phase == ConnPhase::Ready)
                .map(|h| h.pid),
            busy: root.ui.service_busy,
            // A hidden window still polls on SSE wakes. Use the broker list,
            // never the count from an earlier health check or another daemon.
            pending: if phase == ConnPhase::Ready && root.app.conn.resync_pending.is_none() {
                root.app.visible_approvals().len()
            } else {
                0
            },
        }
    }

    fn tooltip(self) -> String {
        let state = match self.phase {
            ConnPhase::Idle => "等待连接",
            ConnPhase::Connecting => "连接中",
            ConnPhase::Ready => "已连接",
            ConnPhase::Offline => "未连接",
            ConnPhase::Unauthorized => "认证失败",
        };
        let pid = self
            .pid
            .map(|pid| format!(" · PID {pid}"))
            .unwrap_or_default();
        if self.pending > 0 {
            format!(
                "OpenO1 · {} 项待审批\n右键查看审批 · 本机服务{state}{pid}",
                self.pending
            )
        } else {
            format!("OpenO1 · 本机服务{state}{pid}\n单击显示主窗口，右键管理服务")
        }
    }

    fn menu(self) -> Vec<TrayItem> {
        let mut items = Vec::with_capacity(7);
        items.push(TrayItem::action("open", "显示主窗口"));
        if self.pending > 0 {
            items.push(TrayItem::action(
                "approvals",
                format!("查看审批（{}）", self.pending),
            ));
        }
        items.extend([
            TrayItem::Separator,
            TrayItem::action("status", "服务状态"),
            TrayItem::action("restart", "重启本机服务").enabled(!self.busy),
            TrayItem::Separator,
            TrayItem::action("quit", "完全退出").enabled(!self.busy),
        ]);
        items
    }
}

fn icon(pending: bool) -> Result<TrayIcon, String> {
    let mark = ui::icons::OPENO1_MARK.replace("currentColor", "#27574B");
    let badge = if pending {
        r##"<circle cx="25" cy="7" r="5.5" fill="#D97706" stroke="#FCFAF5" stroke-width="2"/>"##
    } else {
        ""
    };
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="9" fill="#FCFAF5"/>{mark}{badge}</svg>"##
    );
    let raster = |px| rune::image::svg_rgba(svg.as_bytes(), px).map_err(|err| err.to_string());
    let (w, h, pixels) = raster(16)?;
    let mut icon = TrayIcon::rgba(w, h, pixels);
    for px in [20, 24, 32, 40, 48, 64] {
        let (w, h, pixels) = raster(px)?;
        icon = icon.with_rgba(w, h, pixels);
    }
    Ok(icon)
}

fn register(handle: AppHandle<Root>, displayed: Status) -> Result<DesktopTray, String> {
    // Rasterize both DPI sets once, on the tray registration worker.
    let normal_icon = icon(false)?;
    let pending_icon = icon(true)?;
    let initial = if displayed.pending > 0 {
        &pending_icon
    } else {
        &normal_icon
    };
    let spec = TraySpec::new("com.openo1.desktop", "OpenO1", initial.clone())
        .tooltip(displayed.tooltip())
        .menu(displayed.menu());
    let native = Tray::new(spec, move |event| match event {
        TrayEvent::Activate { .. } => handle.open(),
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => handle.open(),
            "approvals" => {
                handle.open();
                handle.update(ui::shell::open_approvals);
            }
            "status" => handle.update(status),
            "restart" => handle.update(restart),
            "quit" => handle.update(quit),
            _ => {}
        },
        TrayEvent::HostChanged(shown) => handle.update(move |root, _| {
            // A failed re-registration can race a queued hide. Show without
            // taking focus, unless the icon has already been restored.
            if !shown
                && !available(root)
                && let Some(handle) = &root.ui.handle
            {
                handle.show();
            }
        }),
        _ => {}
    })
    .map_err(|err| err.to_string())?;
    Ok(DesktopTray {
        native,
        displayed,
        normal_icon,
        pending_icon,
    })
}

fn unavailable(root: &mut Root, error: impl std::fmt::Display) {
    eprintln!("OpenO1 系统托盘不可用：{error}");
    root.app.toast(
        ToastKind::Warning,
        "系统托盘不可用，关闭窗口将退出桌面应用。",
    );
}

pub(crate) fn install(root: &mut Root) {
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let displayed = Status::read(root);
    if let Err(error) = rune::task::spawn("openo1-tray", move || {
        let result = register(handle.clone(), displayed);
        handle.update(move |root, _| match result {
            Ok(tray) => {
                root.ui.tray = Some(tray);
                sync(root);
            }
            Err(error) => unavailable(root, error),
        });
    }) {
        unavailable(root, error);
    }
}

/// Reuse the app's existing event-driven poll. Idle frames do not allocate
/// or touch Explorer, and service transitions do not fetch extra health data.
pub(crate) fn sync(root: &mut Root) {
    let current = Status::read(root);
    let Some(tray) = root.ui.tray.as_mut() else {
        return;
    };
    if current == tray.displayed {
        return;
    }
    let count_changed = current.pending != tray.displayed.pending;
    if current.busy != tray.displayed.busy || count_changed {
        tray.native.set_menu(current.menu());
    }
    if current.phase != tray.displayed.phase || current.pid != tray.displayed.pid || count_changed {
        tray.native.set_tooltip(current.tooltip());
    }
    if (current.pending > 0) != (tray.displayed.pending > 0) {
        let icon = if current.pending > 0 {
            &tray.pending_icon
        } else {
            &tray.normal_icon
        };
        if let Err(error) = tray.native.set_icon(icon.clone()) {
            eprintln!("OpenO1 托盘图标更新失败：{error}");
        }
    }
    tray.displayed = current;
}

pub(crate) fn available(root: &Root) -> bool {
    root.ui
        .tray
        .as_ref()
        .is_some_and(|tray| tray.native.host_shown() == Some(true))
}

pub(crate) fn hide(root: &Root) -> bool {
    if available(root)
        && let Some(handle) = &root.ui.handle
    {
        handle.hide();
        return true;
    }
    false
}

pub(crate) fn status(root: &mut Root, tx: &mut Tx) {
    if let Some(handle) = &root.ui.handle {
        handle.open();
    }
    service_control::status(root, tx);
}

pub(crate) fn restart(root: &mut Root, tx: &mut Tx) {
    if root.ui.service_busy {
        return;
    }
    if let Some(handle) = &root.ui.handle {
        handle.open();
    }
    service_control::restart(root, tx);
}

pub(crate) fn quit(root: &mut Root, tx: &mut Tx) {
    if root.ui.service_busy {
        return;
    }
    // Check before stopping the daemon. The final quit request checks again
    // in case a document was edited while the daemon was shutting down.
    if ui::editor::guard_exit(root, tx, ui::editor::Exit::WithService) {
        return;
    }
    service_control::quit(root, tx);
}
