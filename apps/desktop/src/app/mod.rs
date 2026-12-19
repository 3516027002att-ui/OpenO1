//! Application state: everything the product knows, in OpenO1's own types.
//!
//! Nothing in this module (or in `api/` and `features/`) may import Rune or
//! hold a framework handle. Rune types live in `ui/state.rs`, which is the
//! only place allowed to hold them.

pub mod apply;
pub mod approvals;
pub mod branches;
pub mod command;
pub mod events;
pub mod panels;
pub mod recovery;
pub mod replay;
pub mod state;
pub mod thinking;
pub mod window;
pub mod work;

pub use command::Command;
pub use state::{
    AppState, AttachmentDraft, ConnPhase, InboxNote, Nav, Prefs, RightTab, Screen, ToastKind,
    UiHint,
};
