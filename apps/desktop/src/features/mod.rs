//! Endpoint call layer.
//!
//! One function per daemon endpoint, returning DTOs. No Rune, no UI, no state:
//! `app::apply` folds results into state and `ui::adapter` schedules the calls.

pub mod approvals;
pub mod artifacts;
pub mod chat;
pub mod memory;
pub mod models;
pub mod openui;
pub mod projects;
pub mod questions;
pub mod system;
pub mod works;

use serde::Serialize;

/// Wire string for an enum that is serialized as a bare string.
pub(crate) fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}
