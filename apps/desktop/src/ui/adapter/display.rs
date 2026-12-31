//! A single background writer per desktop process. While a save is in flight,
//! the UI keeps just the newest selection, never one job per click.

use std::ops::ControlFlow;
use std::sync::Arc;

use rune::{QuitCleanup, Tx, task};

use crate::app::ToastKind;
use crate::app::state::DisplayPreferences;
use crate::platform::display;
use crate::ui::Root;

type EffortMemory = std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>;

/// Applies persisted display preferences on startup.
/// Fresh launches always start with the right panel closed, so a stale
/// `panel_swapped: true` on disk must never ambush the user even if they open
/// Workspace before the async load finishes.
pub(in crate::ui) fn apply_loaded_display_prefs(
    root: &mut Root,
    mut prefs: DisplayPreferences,
) {
    prefs.panel_swapped = false;
    root.app.prefs.display = prefs;
    crate::ui::settings_view::sync_max_agents_input(
        root,
        prefs.work_max_concurrent_agents,
    );
    if prefs.work_max_concurrent_agents_pending_sync {
        crate::ui::settings_view::sync_pending_max_agents(root);
    }
    crate::ui::settings_view::refresh_storage_policy(root);
    let editor = &root.ui.project_editor;
    if editor.id.is_none() && !editor.permission_edited {
        root.ui.new_project_permission = editor.initial_permission(prefs.work_permission());
    }
}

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
        let effort_result = display::load_effort_memory();
        handle.update(move |root, tx| {
            if root.app.is_preview() {
                return;
            }
            root.app.prefs.display_loading = false;
            match effort_result {
                Ok(effort_memory) => {
                    root.app.prefs.chat_reasoning_effort_by_model = effort_memory;
                }
                Err(_) => root
                    .app
                    .toast(ToastKind::Warning, "无法读取思考强度记忆，已使用默认值"),
            }
            match result {
                Ok(prefs) => {
                    apply_loaded_display_prefs(root, prefs);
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
    SaveEffort(EffortMemory),
    Finish(Option<DisplayPreferences>, Option<EffortMemory>, Arc<QuitCleanup>),
}

fn writer(handle: rune::AppHandle<Root>) -> task::Queue<Write> {
    // Owned exclusively by the serial FIFO worker so a transient SaveEffort
    // failure is retried at shutdown even if flush() runs before the error
    // toast callback executes on the UI thread.
    let mut last_failed_effort: Option<EffortMemory> = None;
    task::queue("openo1-display-save", move |job| {
        match job {
            Write::Save(prefs) => {
                let failed = display::save(prefs).is_err();
                handle.update(move |root, tx| {
                    root.app.prefs.display_saving = None;
                    if root.app.prefs.display != prefs {
                        save(root);
                    } else {
                        root.app.prefs.display_unsaved = failed;
                        crate::ui::settings_view::on_display_saved(root, !failed);
                        if failed {
                            crate::ui::settings_view::reveal_policy_error(root, tx);
                        }
                    }
                });
            }
            Write::SaveEffort(map) => match display::save_effort_memory(&map) {
                Ok(()) => {
                    last_failed_effort = None;
                }
                Err(err) => {
                    last_failed_effort = Some(map);
                    handle.update(move |root, _| {
                        root.app.toast(
                            ToastKind::Warning,
                            format!("保存思考强度记忆失败：{err}"),
                        );
                    });
                }
            },
            Write::Finish(latest, retry_effort, cleanup) => {
                if let Some(prefs) = latest {
                    let _ = display::save(prefs);
                }
                let prev_failed = last_failed_effort.take();
                if let Some(map) = retry_effort.or(prev_failed) {
                    let _ = display::save_effort_memory(&map);
                }
                drop(cleanup);
            }
        }
        ControlFlow::Continue(())
    })
}

pub fn save_effort_memory(root: &mut Root) {
    if root.app.is_preview() || root.app.prefs.display_loading {
        return;
    }
    let Some(handle) = &root.ui.handle else {
        return;
    };
    let map = root.app.prefs.chat_reasoning_effort_by_model.clone();
    let queue = root
        .ui
        .display_writer
        .get_or_insert_with(|| writer(handle.clone()));
    let failed = queue.send(Write::SaveEffort(map)).is_err();
    root.app.prefs.effort_memory_unsaved = failed;
    if failed {
        root.app.toast(ToastKind::Warning, "无法排队保存思考强度记忆");
    }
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
    if prefs.display_unsaved {
        root.ui.display_writer = None;
        crate::ui::settings_view::on_display_saved(root, false);
    } else {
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
    let latest = prefs
        .display_saving
        .filter(|p| *p != prefs.display)
        .map(|_| prefs.display);
    let retry_effort = prefs
        .effort_memory_unsaved
        .then(|| prefs.chat_reasoning_effort_by_model.clone());
    // Barrier on the writer queue whenever it exists so in-flight SaveEffort
    // jobs finish before quit even when display_saving is None (or the map was
    // cleared to empty). Also retry an unqueued effort snapshot if send failed.
    if let Some(queue) = &root.ui.display_writer {
        let _ = queue.send(Write::Finish(latest, retry_effort, cleanup));
    } else if (latest.is_some() || retry_effort.is_some())
        && let Some(handle) = &root.ui.handle
    {
        let queue = root
            .ui
            .display_writer
            .get_or_insert_with(|| writer(handle.clone()));
        let _ = queue.send(Write::Finish(latest, retry_effort, cleanup));
    }
}
