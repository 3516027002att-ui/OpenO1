//! OpenO1 desktop client entry point.
//!
//! Rune owns the window, layout, retained motion and headless tooling; this
//! file only assembles the pieces: app state, the adapter that runs blocking
//! daemon calls off the UI thread, and the dev scenes.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod app;
mod features;
#[cfg(all(debug_assertions, feature = "perf"))]
mod perf;
mod platform;
mod ui;

use rune::{App, AppSpec, Cx, El, Key, Tx};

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

fn on_key(root: &mut Root, event: &rune::KeyEvent, _tx: &mut Tx) -> bool {
    match &event.key {
        Key::Text(text) if text == "?" => {
            root.ui.shortcuts_open = !root.ui.shortcuts_open;
            true
        }
        _ => false,
    }
}

fn scenes() -> &'static [(&'static str, fn(&mut Root))] {
    #[cfg(debug_assertions)]
    {
        &[
            ("shell", ui::scenes::shell),
            ("chat-long", ui::scenes::chat_long),
        ]
    }
    #[cfg(not(debug_assertions))]
    {
        &[]
    }
}

fn run() {
    let spec = AppSpec::<Root> {
        min_size: Some(ui::tokens::WINDOW_MIN),
        scenes: scenes(),
        setup: Some(|root: &mut Root, waker| {
            root.ui.images = Some(std::sync::Arc::new(rune::ImageCache::new(waker)));
            ui::adapter::display::load(root);
        }),
        poll: Some(|root: &mut Root, _seconds: f64, tx: &mut Tx| ui::adapter::poll(root, tx)),
        on_key: Some(on_key),
        ..AppSpec::new("OpenO1", ui::tokens::WINDOW_SIZE, Root::new, view)
    };

    let app = App::new(spec);
    let handle = app.handle();
    ui::adapter::install(handle.clone());
    #[cfg(all(debug_assertions, feature = "perf"))]
    let Some(app) = perf::install(app).unwrap_or_else(|err| {
        eprintln!("OpenO1 perf: {err}");
        std::process::exit(2);
    }) else {
        return;
    };

    app.global_shortcut(ui::tokens::SCREENSHOT_ACCELERATOR, on_screenshot)
        .on_quit_cleanup(std::time::Duration::from_secs(1), ui::adapter::display::flush)
        .on_file_drag(|root: &mut Root, inside: bool, _tx: &mut Tx| {
            root.ui.file_drag = inside;
        })
        .on_open_args(|root: &mut Root, args: rune::LaunchArgs, _tx: &mut Tx| {
            // On Windows, files handed to the app arrive as launch arguments.
            let paths: Vec<std::path::PathBuf> = args
                .args()
                .iter()
                .filter(|arg| !arg.to_string_lossy().starts_with('-'))
                .map(std::path::PathBuf::from)
                .collect();
            if !paths.is_empty() {
                ui::adapter::attach_files(root, &paths);
            }
        })
        .on_ready(move |_| {
            handle.update(|root, tx| {
                tx.instant();
                ui::adapter::dispatch(root, Command::Connect);
            });
        })
        .run();
}

fn main() {
    // Enable single-instance forwarding (so `App::on_open_args` receives files
    // from later launches) except when running dev headless scenes/benchmarks.
    let dev_mode = std::env::args().any(|arg| matches!(arg.as_str(), "--scene" | "--perf" | "--headless" | "--tree"));
    if !dev_mode && !rune::single_instance("com.openo1.desktop") {
        return;
    }
    // The event loop must stay on the main thread (winit requirement); the
    // larger main-thread stack this app needs comes from `build.rs`.
    run();
}
