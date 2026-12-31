//! OpenO1 desktop client entry point.
//!
//! Rune owns the window, layout, retained motion and headless tooling; this
//! file assembles app state and the adapter that runs blocking daemon calls
//! off the UI thread. Native and headless launches use the same data source.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod app;
#[cfg(all(debug_assertions, feature = "dev-reload"))]
mod dev_reload;
mod features;
#[cfg(all(debug_assertions, feature = "perf"))]
mod perf;
mod platform;
#[cfg(windows)]
mod service_control;
#[cfg(windows)]
mod tray;
mod ui;

use rune::{App, AppSpec, Cx, El, Key, Tx};
use std::path::PathBuf;

use crate::app::Command;
use crate::ui::Root;

fn view(root: &Root, cx: &mut Cx<Root>) -> El {
    ui::shell::view(root, cx)
}

/// Global screenshot trigger; also registered as a global shortcut so it works
/// when the window is not focused.
fn on_screenshot(root: &mut Root, _tx: &mut Tx) {
    ui::adapter::dispatch(root, Command::CaptureScreen);
}

fn on_key(root: &mut Root, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    match &event.key {
        Key::Text(text) if text == "?" && event.mods == rune::Mods::NONE => {
            ui::shell::go_settings(root, app::state::SettingsTab::Shortcuts, tx);
            true
        }
        _ => false,
    }
}

/// File associations and dropping onto the executable pass bare paths. Rune
/// forwards the caller's cwd only on a second launch. Never interpret the
/// value of a tooling option as a document, or resolve a missing cwd against
/// the already running window's unrelated working directory.
fn launch_paths(launch: rune::LaunchArgs) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut literal = false;
    for arg in launch.args {
        if !literal && arg == "--" {
            literal = true;
            continue;
        }
        if !literal && arg.as_encoded_bytes().starts_with(b"-") {
            break;
        }
        if arg.is_empty() {
            continue;
        }
        let path = PathBuf::from(arg);
        if path.is_absolute() {
            paths.push(path);
        } else if let Some(cwd) = launch.cwd.as_ref().filter(|p| p.is_absolute())
            && !path.to_string_lossy().contains("://")
        {
            let resolved = cwd.join(path);
            if resolved.is_absolute() {
                paths.push(resolved);
            }
        }
    }
    paths
}

fn run(mut initial_files: Vec<PathBuf>, _interactive: bool) {
    let spec = AppSpec::<Root> {
        min_size: Some(ui::tokens::WINDOW_MIN),
        setup: Some(|root: &mut Root, waker| {
            // Rune calls setup again after a patch. Keep in-flight decodes and preferences.
            if root.ui.images.is_none() {
                root.ui.images = Some(std::sync::Arc::new(rune::ImageCache::new(waker)));
                ui::adapter::display::load(root);
                ui::editor::restore_drafts(root);
            }
        }),
        poll: Some(|root: &mut Root, _seconds: f64, tx: &mut Tx| {
            let changed = ui::adapter::poll(root, tx);
            #[cfg(windows)]
            tray::sync(root);
            changed
        }),
        on_key: Some(on_key),
        ..AppSpec::new("OpenO1", ui::tokens::WINDOW_SIZE, Root::new, view)
    };

    let app = App::new(spec).titlebar(rune::Titlebar::new(ui::tokens::CHROME_H));
    let handle = app.handle();
    let initial_handle = handle.clone();
    let app = app.init(move || {
        let mut root = Root::new();
        root.ui.handle = Some(initial_handle);
        root
    });
    #[cfg(all(debug_assertions, feature = "dev-reload"))]
    let app = app.dev_state(dev_reload::save, dev_reload::restore);
    #[cfg(all(debug_assertions, feature = "perf"))]
    let app = perf::install(app);

    app.global_shortcut(ui::tokens::SCREENSHOT_ACCELERATOR, on_screenshot)
        .on_close_request(|root, tx| {
            #[cfg(windows)]
            if tray::hide(root) {
                return rune::CloseResponse::Defer;
            }
            if ui::editor::guard_exit(root, tx, ui::editor::Exit::Desktop) {
                rune::CloseResponse::Defer
            } else {
                rune::CloseResponse::Close
            }
        })
        .on_quit_request(|root, tx| {
            if ui::editor::guard_exit(root, tx, ui::editor::Exit::Desktop) {
                rune::QuitResponse::Defer
            } else {
                rune::QuitResponse::Quit
            }
        })
        .on_quit_cleanup(
            std::time::Duration::from_secs(5),
            ui::adapter::display::flush,
        )
        .on_file_drag(|root: &mut Root, inside: bool, _tx: &mut Tx| {
            root.ui.file_drag = inside;
        })
        .on_open_args(|root: &mut Root, args: rune::LaunchArgs, tx: &mut Tx| {
            if let Some(handle) = &root.ui.handle {
                handle.open();
            }
            ui::editor::drop_paths(root, &launch_paths(args), tx);
        })
        .on_ready(move |_| {
            let files = std::mem::take(&mut initial_files);
            handle.update(move |root, tx| {
                tx.instant();
                ui::adapter::dispatch(root, Command::Connect);
                ui::editor::drop_paths(root, &files, tx);
                #[cfg(windows)]
                if _interactive && rune::tooling::headless_run().is_none() {
                    tray::install(root);
                }
            });
        })
        .run();
}

/// A launch must never forward files to a window connected to a different
/// data directory. Keep local paths out of the pipe/socket identifier.
fn instance_id() -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let prefix = if cfg!(all(debug_assertions, feature = "dev-reload")) {
        "com.openo1.desktop.dev"
    } else {
        "com.openo1.desktop"
    };
    let Ok(home) = api::discovery::home_dir() else {
        return prefix.to_owned();
    };
    let path = home
        .canonicalize()
        .or_else(|_| std::path::absolute(&home))
        .unwrap_or(home);
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    format!("{prefix}.d{:016x}", hash.finish())
}

fn main() {
    // Reject obsolete fixture options before single-instance forwarding:
    // a scene name must never be treated as an attachment in an open window.
    let mut dev_mode = false;
    for arg in std::env::args_os().skip(1).take_while(|arg| arg != "--") {
        match arg.to_string_lossy().split('=').next() {
            Some("--scene" | "--openo1-perf" | "--openo1-paint" | "--openo1-frames") => {
                eprintln!("OpenO1 已移除模拟场景，请使用真实数据进行调试。");
                std::process::exit(2);
            }
            Some(
                "--perf" | "--headless" | "--tree" | "--snap" | "--snap-on-patch" | "--script"
                | "--list-scenes" | "--realtime" | "--desktop",
            ) => {
                dev_mode = true;
            }
            _ => {}
        }
    }
    if !dev_mode && !rune::single_instance(&instance_id()) {
        return;
    }
    // The event loop must stay on the main thread (winit requirement); the
    // larger main-thread stack this app needs comes from `build.rs`.
    let initial_files = if dev_mode {
        Vec::new()
    } else {
        launch_paths(rune::LaunchArgs::new(
            std::env::args_os().skip(1).collect(),
            std::env::current_dir().ok(),
        ))
    };
    run(
        initial_files,
        !dev_mode && !cfg!(any(test, all(debug_assertions, feature = "dev-reload"))),
    );
}
