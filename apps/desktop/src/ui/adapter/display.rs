//! A single background writer per desktop process. While a save is in flight,
//! the UI keeps just the newest selection, never one job per click.

use std::ops::ControlFlow;
use std::sync::Arc;

use rune::{QuitCleanup, Tx, task};

use crate::app::ToastKind;
use crate::app::state::DisplayPreferences;
use crate::platform::display;
use crate::ui::Root;

pub fn load(root: &mut Root) {
    if root.app.is_preview() {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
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
                Ok(prefs) => {
                    root.app.prefs.display = prefs;
                    let editor = &root.ui.project_editor;
                    if editor.id.is_none() && !editor.permission_edited {
                        root.ui.new_project_permission = editor.initial_permission(prefs.work_permission());
                    }
                }
                Err(_) => root
                    .app
                    .toast(ToastKind::Warning, "无法读取本机偏好，已使用默认值"),
            }
            tx.instant();
        });
    })
    .is_err()
    {
        root.app.prefs.display_loading = false;
        root.app.toast(ToastKind::Warning, "未能加载本机偏好");
    }
}

pub(in crate::ui) enum Write {
    Save(DisplayPreferences),
    Finish(Option<DisplayPreferences>, Arc<QuitCleanup>),
}

fn writer(handle: rune::AppHandle<Root>) -> task::Queue<Write> {
    task::queue("openo1-display-save", move |job| {
        match job {
            Write::Save(prefs) => {
                let failed = display::save(prefs).is_err();
                handle.update(move |root, _| {
                    root.app.prefs.display_saving = None;
                    if root.app.prefs.display != prefs {
                        save(root);
                    } else {
                        root.app.prefs.display_unsaved = failed;
                    }
                });
            }
            Write::Finish(latest, cleanup) => {
                if let Some(prefs) = latest {
                    let _ = display::save(prefs);
                }
                drop(cleanup);
            }
        }
        ControlFlow::Continue(())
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
    let Some(handle) = &root.ui.handle else {
        return;
    };
    let queue = root
        .ui
        .display_writer
        .get_or_insert_with(|| writer(handle.clone()));
    prefs.display_unsaved = queue.send(Write::Save(prefs.display)).is_err();
    if !prefs.display_unsaved {
        prefs.display_saving = Some(prefs.display);
    }
}

/// The last queue to release the shared token completes Rune's shutdown
/// barrier. A slow HTTP cleanup cannot hold up local preferences.
pub fn flush(root: &mut Root, cleanup: QuitCleanup, _tx: &mut Tx) {
    let cleanup = Arc::new(cleanup);
    super::first_turn::flush(root, &cleanup);
    crate::ui::editor::flush_preview(root, &cleanup);
    crate::ui::editor::flush_drafts(root, &cleanup);
    let prefs = &root.app.prefs;
    if prefs.display_saving.is_some()
        && let Some(handle) = &root.ui.handle
    {
        let latest = prefs
            .display_saving
            .filter(|p| *p != prefs.display)
            .map(|_| prefs.display);
        let queue = root
            .ui
            .display_writer
            .get_or_insert_with(|| writer(handle.clone()));
        let _ = queue.send(Write::Finish(latest, cleanup));
    }
}
