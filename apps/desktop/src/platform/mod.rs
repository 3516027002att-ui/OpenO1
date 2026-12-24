//! OS integration that stays independent of Rune.
//!
//! Everything here returns plain Rust data; no Rune type crosses this boundary.

pub mod display;
pub mod screenshot;
pub mod time;

pub use screenshot::{
    CaptureError, ScreenCapture, capture_primary_screen, capture_region, capture_virtual_desktop,
};
