//! Error type for every daemon interaction.
//!
//! Messages are user-presentable and never contain the bearer token.

use std::fmt;

use serde_json::Value;

/// Closed set of connection failures. A banner must never display a raw
/// daemon response, discovery file, local path or startup log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionIssue {
    Missing,
    DataDirectory,
    Unreadable,
    InvalidDiscovery,
    Incompatible,
    Unauthorized,
    Interrupted,
    Service,
    Startup,
    Storage,
    Migration,
}

impl ConnectionIssue {
    pub fn message(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Missing => "未找到本机服务。请运行 OpenO1.cmd 启动服务，窗口会自动重连。",
            #[cfg(not(windows))]
            Self::Missing => "未找到本机服务。请启动 openo1d，窗口会自动重连。",
            Self::DataDirectory => "找不到 OpenO1 数据目录。请检查 OPENO1_HOME 设置。",
            Self::Unreadable => "无法读取本机服务的连接信息。请检查数据目录的读取权限。",
            Self::InvalidDiscovery => "本机服务的连接信息无效。请重启服务后重新连接。",
            Self::Incompatible => "本机服务版本不兼容。请将服务与桌面端更新到同一版本。",
            Self::Unauthorized => "本机服务授权失效。重新连接可获取最新授权。",
            Self::Interrupted => "与本机服务的连接暂时中断，正在自动重连。",
            Self::Service => "本机服务响应异常，正在自动重试。若持续失败，请检查服务日志。",
            Self::Startup => "本机服务启动失败。请检查数据目录中的 logs/openo1d.err.log 后再启动。",
            Self::Storage => "本机服务无法打开数据库。请检查数据目录权限和可用空间后再启动。",
            Self::Migration => "数据库升级校验失败。请保留原数据库，更新 OpenO1 后再启动。",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ApiError {
    /// `daemon.json` missing, unreadable or malformed.
    Discovery(ConnectionIssue),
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
    pub fn connection_issue(&self) -> ConnectionIssue {
        match self {
            Self::Discovery(issue) => *issue,
            Self::Transport(_) => ConnectionIssue::Interrupted,
            err if err.is_unauthorized() => ConnectionIssue::Unauthorized,
            _ => ConnectionIssue::Service,
        }
    }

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

    pub fn is_missing_provider(&self) -> bool {
        self.status() == Some(503) && self.code() == Some("provider_not_configured")
    }

    pub fn workspace_refusal(&self) -> Option<&'static str> {
        let Self::Api { status: 409, code, details, .. } = self else {
            return None;
        };
        match code.as_str() {
            "work_workspace_binding_changed" if details.get("legacy").and_then(Value::as_bool) == Some(true) =>
                Some("旧任务缺少目录来源。请核对原项目目录，或在确认过的目录中新建任务。"),
            "work_workspace_binding_changed" =>
                Some("无法确认原工作区。请核对项目目录和权限，历史记录与文件差异仍可查看。"),
            "work_workspace_read_disabled" =>
                Some("当前项目不允许读取文件。请检查工作目录和项目权限。"),
            "work_workspace_write_disabled" =>
                Some("当前项目不允许写入，无法回滚文件。请检查项目权限。"),
            _ => None,
        }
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
        if let Some(reason) = self.workspace_refusal() {
            return reason.into();
        }
        match self {
            Self::Api { status: 423, code, .. } if code == "work_tier_locked" =>
                "Pro 已锁定。历史任务仍可查看。".into(),
            e if e.is_missing_provider() => "尚未启用语言模型，请在「模型」中添加或启用供应商。".into(),
            Self::Discovery(issue) => issue.message().into(),
            e if e.is_unauthorized() => ConnectionIssue::Unauthorized.message().into(),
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
