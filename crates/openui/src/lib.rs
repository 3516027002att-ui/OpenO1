//! Pure-Rust OpenUI Lang (`lang-core@1.4.2` / `spec/language.md` 1.1) kernel.
//!
//! Zero async runtime, zero database, zero UI dependencies, and zero `unsafe`.
//! Designed to be shared identically by the backend workspace (`openo1-storage`,
//! `openo1-runtime`, `openo1-daemon`) and the standalone desktop workspace
//! (`openo1-desktop`).

pub mod eval;
pub mod hash;
pub mod library;
pub mod runtime;
pub mod syntax;

use serde::{Deserialize, Serialize};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Hard resource budgets (mirrors dynamic_workflow DSL sandbox discipline)
// ---------------------------------------------------------------------------

pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub const MAX_EXPR_DEPTH: usize = 64;
pub const MAX_EVAL_DEPTH: usize = 200;
pub const MAX_AST_NODES: usize = 200_000;
pub const MAX_EVAL_STEPS: usize = 1_000_000;
pub const REGEX_SIZE_LIMIT: usize = 64 * 1024;
pub const REGEX_LRU_CAPACITY: usize = 32;
pub const MAX_QUERY_CACHE: usize = 256;

// ---------------------------------------------------------------------------
// Complete 16 standard OpenUI error codes + 4 host guard codes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    // ValidationErrorCode (9)
    MissingRequired,
    NullRequired,
    UnknownComponent,
    InlineReserved,
    ExcessArgs,
    TypeMismatch,
    UnknownFunction,
    QueryCycle,
    NoRoot,
    // Other OpenUIErrorCode (7)
    RuntimeError,
    RenderError,
    ParseException,
    ParseFailed,
    ToolNotFound,
    ToolError,
    McpError,
    // Host guard codes (4)
    NotAllowed,
    UnknownTool,
    TooDeep,
    TooLarge,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingRequired => "missing-required",
            Self::NullRequired => "null-required",
            Self::UnknownComponent => "unknown-component",
            Self::InlineReserved => "inline-reserved",
            Self::ExcessArgs => "excess-args",
            Self::TypeMismatch => "type-mismatch",
            Self::UnknownFunction => "unknown-function",
            Self::QueryCycle => "query-cycle",
            Self::NoRoot => "no-root",
            Self::RuntimeError => "runtime-error",
            Self::RenderError => "render-error",
            Self::ParseException => "parse-exception",
            Self::ParseFailed => "parse-failed",
            Self::ToolNotFound => "tool-not-found",
            Self::ToolError => "tool-error",
            Self::McpError => "mcp-error",
            Self::NotAllowed => "not-allowed",
            Self::UnknownTool => "unknown-tool",
            Self::TooDeep => "too-deep",
            Self::TooLarge => "too-large",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: ErrorCode,
    pub severity: Severity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<syntax::Span>,
}

impl Diagnostic {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            statement: None,
            component_id: None,
            span: None,
        }
    }

    pub fn warning(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Warning,
            message: message.into(),
            statement: None,
            component_id: None,
            span: None,
        }
    }

    pub fn with_stmt(mut self, name: impl Into<String>) -> Self {
        self.statement = Some(name.into());
        self
    }

    pub fn with_component(mut self, id: impl Into<String>) -> Self {
        self.component_id = Some(id.into());
        self
    }

    pub fn with_span(mut self, span: syntax::Span) -> Self {
        self.span = Some(span);
        self
    }
}

#[derive(Debug, Error)]
pub enum OpenUiError {
    #[error("{code}: {message}", code = .0.as_str(), message = .1)]
    Code(ErrorCode, String),

    #[error("library validation error: {0}")]
    Library(String),

    #[error("CAS slice hash mismatch on component '{component_id}'")]
    SliceHashMismatch {
        component_id: String,
        expected: String,
        actual: String,
    },

    #[error("blocked URL: {0}")]
    BlockedUrl(String),
}

impl OpenUiError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Code(code, _) => *code,
            Self::Library(_) => ErrorCode::TypeMismatch,
            Self::SliceHashMismatch { .. } => ErrorCode::ParseFailed,
            Self::BlockedUrl(_) => ErrorCode::NotAllowed,
        }
    }
}

// Re-exports for ergonomic consumption across workspace crates.
pub use eval::builtins::{CollationHook, DefaultCollator, EnvFrame, BUILTIN_ACTIONS, BUILTIN_FUNCTIONS};
pub use eval::dag::{DagEvaluator, PatchSet};
pub use eval::validators::{validate_field, validate_value, ValidationIssue, ValidationRule, FORM_VALIDATORS};
pub use eval::value::{
    canonical_query_key, js_round, loose_eq, strict_eq, to_boolean, to_number, to_string_js,
    ActionCall, ActionVal, ComponentNode, Val,
};
pub use hash::{sha256_hex, slice_hash};
pub use library::builtin::{builtin_library, math_extension_components, BUILTIN_LIBRARY_ID, BUILTIN_LIBRARY_VERSION};
pub use library::prompt::generate_prompt;
pub use library::{validate_lib, ComponentDef, LibrarySpec, PropDef, PropType};
pub use runtime::{
    validate_open_url, OpenUiRuntimeDoc, Profile, QueryEntry, QueryManager, QueryRequest,
    QueryStatus, RuntimeActionEffect, StateStore,
};
pub use syntax::ast::{DataSources, Span, Stmt, StmtKind};
pub use syntax::markers::{extract_readable_text, strip_protocol_markers, OpenUiSplit};
pub use syntax::merge::{merge_patch, MergeResult};
pub use syntax::stream::{ParseMode, StreamParser};
