//! Rune view layer.
//!
//! `app/`, `api/`, `features/` and `platform/` never import Rune; everything
//! that does lives under `ui/`, and `adapter` is the single place where Rune
//! scheduling meets blocking HTTP.

pub mod adapter;
mod annotations;
pub mod chat_window;
pub mod composer;
pub mod compress;
pub mod editor;
pub mod icons;
mod inline_files;
pub mod kit;
pub mod library_view;
pub mod memory_view;
pub mod message;
pub mod models_view;
pub mod motion;
pub mod openui;
mod picker;
mod questions;
pub mod right_panel;
#[cfg(test)]
pub mod scenes;
pub mod settings_view;
pub mod shell;
pub mod sidebar;
mod slash;
pub mod stage;
pub mod state;
pub mod tokens;
pub mod transcript;
pub mod widgets;
pub mod workdesk;

use crate::app::AppState;
use state::UiState;

/// Root state handed to Rune: Rune-free domain state plus UI plumbing.
pub struct Root {
    pub app: AppState,
    pub ui: UiState,
}

impl Root {
    pub fn new() -> Self {
        Self {
            app: AppState::new(),
            ui: UiState::new(),
        }
    }
}

impl Default for Root {
    fn default() -> Self {
        Self::new()
    }
}
