//! Error type for every daemon interaction.
//!
//! Messages are user-presentable and never contain the bearer token.

use std::fmt;

use serde_json::Value;

#[derive(Debug, Clone)]
pub enum ApiError {
    /// `daemon.json` missing, unreadable or malformed.
    Discovery(String),
    /// Client-side rejection before any request is sent (bad base URL, bad state).
    Invalid(String),
    /// Connect/read/write/timeout failure.
    Transport(String),
    /// The GET response cannot fit in this view. Retrying the same read
    /// without changing the data cannot repair it.
    ResponseTooLarge { limit: u64 },
    /// Non-2xx carrying a parsed `{"error": {...}}` envelope.
    Api {
        status: u16,
        code: String,
        message: String,
        details: Value,
    },
    /// Non-2xx without a parseable envelope.
    Http { status: u16, body: String },
    /// Response body did not decode into the expected DTO.
    Decode(String),
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } | Self::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => Some(code.as_str()),
            _ => None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(401)
    }

    pub fn is_conflict(&self) -> bool {
        self.status() == Some(409)
    }

    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    /// A transient failure hint, never permission to repeat a write.
    /// A rollback can have changed files even without a receipt.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Api { code, .. }
                if matches!(
                    code.as_str(),
                    "work_rollback_bookkeeping_failed"
                        | "work_rollback_partial"
                        | "work_rollback_outcome_unknown"
                ) =>
            {
                false
            }
            Self::Api { status, .. } | Self::Http { status, .. } => {
                *status >= 500 || *status == 429
            }
            _ => false,
        }
    }

    /// Short line for the UI.
    pub fn user_message(&self) -> String {
        match self {
            Self::Discovery(m) => format!("未找到守护进程：{m}"),
            Self::Invalid(m) => format!("请求被本地拒绝：{m}"),
            Self::Transport(m) => format!("连接失败：{m}"),
            Self::ResponseTooLarge { limit } => {
                format!("响应超过桌面端的 {} MiB 读取上限", limit / (1024 * 1024))
            }
            Self::Api {
                status,
                code,
                message,
                ..
            } => format!("{status} {code}：{message}"),
            Self::Http { status, body } => {
                let snippet: String = body.chars().take(160).collect();
                format!("{status}：{snippet}")
            }
            Self::Decode(m) => format!("响应解析失败：{m}"),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for ApiError {}
