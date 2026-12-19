//! Transport and wire layer for the OpenO1 daemon (`/v1` REST + SSE).
//!
//! This module never imports Rune and never touches UI state: it owns daemon
//! discovery, HTTP, DTOs and SSE decoding. `app/` and `features/` build on it,
//! and `ui/` consumes plain data only.

pub mod client;
pub mod discovery;
pub mod dto;
pub mod error;
pub(crate) mod event_io;
pub mod sse;

pub use client::{Client, EventStream};
pub use discovery::{Endpoint, discover};
pub use error::ApiError;
