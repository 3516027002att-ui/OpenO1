//! Pearl-white design tokens.
//!
//! Concrete values are the implementation's free choice (FRONTEND_SPEC §6);
//! the mood — warm pearl ground, deep charcoal ink, hairline dividers,
//! low-saturation iridescence — is fixed.

use std::cell::Cell;
use std::sync::OnceLock;

use rune::{Color, TextStyle};

use crate::app::state::{Appearance, DisplayPreferences};

/// Window-specific snapshot, also captured by builders which Rune can run
/// after the root view returns (e.g. virtual rows).
#[derive(Clone, Copy, Default)]
pub struct Display {
    pub local: DisplayPreferences,
    pub system_reduced_motion: bool,
    pub system_reduced_transparency: bool,
}

impl Display {
    pub fn reduced_motion(self) -> bool {
        self.local.reduce_motion || self.system_reduced_motion
    }

    pub fn reduced_transparency(self) -> bool {
        self.local.reduce_transparency || self.system_reduced_transparency
    }
}

thread_local! {
    static DISPLAY: Cell<Display> = Cell::default();
}

pub fn display_preferences() -> Display {
    DISPLAY.get()
}

pub fn with_display_preferences<T>(display: Display, build: impl FnOnce() -> T) -> T {
    struct Restore(Display);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISPLAY.set(self.0);
        }
    }
    let _restore = Restore(DISPLAY.replace(display));
    build()
}

pub struct Tokens {
    pub bg: Color,
    pub sidebar_bg: Color,
    pub card: Color,
    pub text: Color,
    pub text_secondary: Color,
    pub text_tertiary: Color,
    pub separator: Color,
    /// A transient overlay, never an opaque replacement for a button fill.
    pub press_overlay: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub accent_soft: Color,
    pub diff_add_fg: Color,
    pub diff_add_bg: Color,
    pub diff_del_fg: Color,
    pub diff_del_bg: Color,
    pub warn: Color,
    pub error: Color,
    pub success: Color,
    /// Iridescence stops, used only for focus-level accents.
    pub iris_a: Color,
    pub iris_b: Color,
    pub iris_c: Color,
}

pub fn tokens() -> &'static Tokens {
    static TOKENS: [[OnceLock<Tokens>; 2]; 3] = [const { [const { OnceLock::new() }; 2] }; 3];
    let display = display_preferences();
    let opaque = display.reduced_transparency();
    let style = display.local.appearance;
    TOKENS[style as usize][opaque as usize].get_or_init(|| {
        let ink = Color::srgb(0x242925);
        let accent = Color::srgb(0x37685B);
        let (bg, sidebar_bg) = match style {
            Appearance::Soft => (Color::srgb(0xFBFAF7), Color::srgb(0xF2F1EB)),
            Appearance::Vivid => (Color::srgb(0xFCFBFA), Color::srgb(0xF2F1F4)),
            Appearance::White => (Color::WHITE, Color::srgb(0xF7F7F7)),
        };
        let tint = |color: Color, alpha: f32| {
            if opaque {
                bg.mix(color, alpha)
            } else {
                color.alpha(alpha)
            }
        };
        Tokens {
            bg,
            sidebar_bg,
            card: Color::srgb(0xFFFFFF),
            text: ink,
            text_secondary: Color::srgb(0x4F5652),
            text_tertiary: Color::srgb(0x696E69),
            separator: tint(ink, 0.10),
            press_overlay: ink.alpha(0.10),
            accent,
            accent_text: Color::srgb(0x27574B),
            accent_soft: tint(accent, 0.12),
            diff_add_fg: Color::srgb(0x1F7A4D),
            diff_add_bg: Color::srgb(0xEAF6EF),
            diff_del_fg: Color::srgb(0xB3261E),
            diff_del_bg: Color::srgb(0xFCEDEC),
            warn: Color::srgb(0x815500),
            error: Color::srgb(0xB3261E),
            success: Color::srgb(0x14663D),
            iris_a: Color::srgb(0xA9A6D8),
            iris_b: Color::srgb(0x9FC4D6),
            iris_c: Color::srgb(0xD8A9C8),
        }
    })
}

// ---- spacing (4 pt base) -----------------------------------------------------------

pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const S6: f32 = 24.0;
pub const S8: f32 = 32.0;

// ---- radii ------------------------------------------------------------------------

pub const RADIUS_SM: f32 = 8.0;
pub const RADIUS_MD: f32 = 10.0;
pub const RADIUS_LG: f32 = 12.0;
pub const RADIUS_COMPOSER: f32 = 16.0;
pub const RADIUS_PILL: f32 = 999.0;

// ---- type -------------------------------------------------------------------------

pub fn body() -> TextStyle {
    TextStyle::new(14.0, 400.0).lh(20.0)
}

pub fn caption() -> TextStyle {
    TextStyle::new(12.0, 400.0).lh(17.0)
}

pub fn section() -> TextStyle {
    TextStyle::new(15.0, 550.0).lh(21.0)
}

pub fn title() -> TextStyle {
    TextStyle::new(17.0, 600.0).lh(24.0)
}

/// Monospace for code, tokens and counters.
pub fn mono() -> TextStyle {
    TextStyle::new(13.0, 400.0).mono().lh(19.0)
}

/// Tabular digits: every number that changes must use this.
pub fn tabular(style: TextStyle) -> TextStyle {
    style.features("'tnum' 1")
}

// ---- layout -----------------------------------------------------------------------

pub const WINDOW_SIZE: (f32, f32) = (1280.0, 820.0);
pub const WINDOW_MIN: (f32, f32) = (900.0, 640.0);
pub const CHROME_H: f32 = 52.0;
pub const PANEL_HEADER_H: f32 = 48.0;
pub const SIDEBAR_W: f32 = 248.0;
pub const SIDEBAR_RAIL_W: f32 = 56.0;
pub const SIDEBAR_MAX_W: f32 = 520.0;
pub const PANEL_FOCUS_BELOW: f32 = 1000.0;
pub const RIGHT_MIN_W: f32 = 300.0;
pub const DOCK_STAGE_W: f32 = 460.0;
pub const WRITING_W: f32 = 704.0;
pub const COLUMN_W: f32 = 768.0;
pub const COMPRESS_W: f32 = 44.0;
pub const COMPRESS_ICON_W: f32 = 28.0;
pub const STAGE_MIN_W: f32 = 342.0;
/// Below this width the compression strip collapses to icons.
pub const COMPRESS_COLLAPSE_BELOW: f32 = 1180.0;

pub fn column_width(width: f32) -> f32 {
    (width - 2.0 * S4).clamp(1.0, COLUMN_W)
}

pub fn writing_width(width: f32) -> f32 {
    let inset = 20.0 + (width - 600.0).clamp(0.0, 80.0) * 0.2;
    (width - 2.0 * inset).clamp(1.0, WRITING_W)
}

pub fn writing_gutter(width: f32) -> f32 {
    S2 + (width - 420.0).clamp(0.0, 80.0) * 0.1
}

/// Global shortcut for local screen capture. Deliberately different from the
/// daemon's `Ctrl+Alt+Esc` emergency-stop hotkey.
pub const SCREENSHOT_ACCELERATOR: &str = "Ctrl+Alt+S";

/// Human-readable binary byte size (B / KiB / MiB).
pub fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes} B")
    } else if b < KIB * KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{:.1} MiB", b / (KIB * KIB))
    }
}
