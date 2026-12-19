//! A single background writer per desktop process. While a save is in flight,
//! the UI keeps just the newest selection, never one job per click.

use std::ops::ControlFlow;
use std::sync::OnceLock;

use rune::{QuitCleanup, Tx, task};

use crate::app::ToastKind;
use crate::app::state::DisplayPreferences;
use crate::platform::display;
use crate::ui::Root;

pub fn load(root: &mut Root) {
    if root.app.is_preview() {
        return;
    }
    let Some(handle) = super::handle() else {
        return;
    };
    root.app.prefs.display_loading = true;
    if task::spawn("openo1-display-load", move || {
        let result = display::load();
        handle.update(move |root, tx| {
            if root.app.is_preview() {
                return;
            }
            root.app.prefs.display_loading = false;
            match result {
                Ok(prefs) => root.app.prefs.display = prefs,
                Err(_) => root
                    .app
                    .toast(ToastKind::Warning, "无法读取本机显示偏好，已使用默认值"),
            }
            tx.instant();
        });
    })
    .is_err()
    {
        root.app.prefs.display_loading = false;
        root.app.toast(ToastKind::Warning, "未能加载本机显示偏好");
    }
}

enum Write {
    Save(DisplayPreferences),
    Finish(Option<DisplayPreferences>, QuitCleanup),
}

fn writer() -> &'static task::Queue<Write> {
    static QUEUE: OnceLock<task::Queue<Write>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        task::queue("openo1-display-save", |job| {
            match job {
                Write::Save(prefs) => {
                    let failed = display::save(prefs).is_err();
                    if let Some(handle) = super::handle() {
                        handle.update(move |root, _| {
                            root.app.prefs.display_saving = None;
                            if root.app.prefs.display != prefs {
                                save(root);
                            } else {
                                root.app.prefs.display_unsaved = failed;
                            }
                        });
                    }
                }
                Write::Finish(latest, cleanup) => {
                    if let Some(prefs) = latest {
                        let _ = display::save(prefs);
                    }
                    cleanup.finish();
                }
            }
            ControlFlow::Continue(())
        })
    })
}

pub fn save(root: &mut Root) {
    if root.app.is_preview() || root.app.prefs.display_loading {
        return;
    }
    let prefs = &mut root.app.prefs;
    if prefs.display_saving.is_some() {
        return;
    }
    prefs.display_unsaved = writer().send(Write::Save(prefs.display)).is_err();
    if !prefs.display_unsaved {
        prefs.display_saving = Some(prefs.display);
    }
}

/// Queue the latest choice behind any in-flight write, without requiring a
/// final UI callback. Dropping the token also releases Rune's shutdown barrier.
pub fn flush(root: &mut Root, cleanup: QuitCleanup, _tx: &mut Tx) {
    let prefs = &root.app.prefs;
    if let Some(pending) = prefs.display_saving {
        let latest = (prefs.display != pending).then_some(prefs.display);
        let _ = writer().send(Write::Finish(latest, cleanup));
    }
}
