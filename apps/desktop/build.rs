//! Link-time stack size for the desktop binaries.
//!
//! Rune's frame pipeline recurses deeply in debug builds and overflows the
//! 1 MiB stack Windows gives the main thread. A minimal Rune app with no
//! OpenO1 code reproduces it, so this is not specific to this crate.
//!
//! winit also requires the event loop to stay on the main thread, so moving
//! the app to a large-stack thread is not an option for the windowed path.
//! Reserving a larger stack for our own binaries fixes both paths, and
//! `rustc-link-arg-bins` keeps it scoped to this package — the backend
//! workspace is untouched.

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "msvc" {
        // 256 MiB reserve; the default commit size stays unchanged.
        println!("cargo::rustc-link-arg-bins=/STACK:268435456");
    }
    println!("cargo::rerun-if-changed=build.rs");
}
