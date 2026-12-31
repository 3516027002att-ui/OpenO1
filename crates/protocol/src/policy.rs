use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::items::TokenUsage;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    Never,
    #[default]
    OnRequest,
    OnFailure,
    UnlessTrusted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum SandboxPolicy {
    ReadOnly,
    WorkspaceWrite {
        #[serde(default)]
        writable_roots: Vec<PathBuf>,
        #[serde(default)]
        network_access: bool,
    },
    DangerFullAccess,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ApprovedForSession,
    Denied,
    Abort,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestrationProfileKind {
    #[default]
    Standard,
    Boost,
    /// Dedicated dynamic workflow mode: deterministic JS orchestration scripts
    /// fanning out concurrent subagents capped by `work_max_concurrent_agents`.
    #[serde(alias = "dynamic_workflow", alias = "dynamic-workflow")]
    Workflow,
    Swarm,
    /// Legacy deep multi-agent orchestration. This is the canonical
    /// replacement for the historical `deep_research` profile.
    #[serde(alias = "deep_research", alias = "deep-research")]
    Pro,
}

/// A Work-local override. Only stable identifiers cross the API and checkpoint
/// boundaries. Credentials and endpoint details remain in provider settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkModelSelection {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// An explicit request to disable reasoning, distinct from an omitted field.
    #[serde(rename = "none")]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkerControlAction {
    Pause,
    Resume,
    Cancel,
    Steer { guidance: String },
}

/// Wire protocol dialect for LLM provider requests and responses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDialect {
    #[default]
    OpenAiCompatible,
    DeepSeek,
    OpenAiResponses,
}

/// Authentication mechanism for outbound LLM / HTTP provider requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Bearer,
    XApiKey,
    ApiKeyHeader,
    QueryParam,
    None,
}

impl AuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::XApiKey => "x_api_key",
            Self::ApiKeyHeader => "api_key_header",
            Self::QueryParam => "query_param",
            Self::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bearer" => Some(Self::Bearer),
            "x_api_key" | "x-api-key" => Some(Self::XApiKey),
            "api_key_header" | "api-key" => Some(Self::ApiKeyHeader),
            "query_param" | "query" => Some(Self::QueryParam),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Per-model override controlling whether private `reasoning_content` is echoed back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplayMode {
    #[default]
    Auto,
    Omit,
    Active,
    ToolHistory,
}

impl ReasoningReplayMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Omit => "omit",
            Self::Active => "active",
            Self::ToolHistory => "tool_history",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "omit" => Some(Self::Omit),
            "active" => Some(Self::Active),
            "tool_history" => Some(Self::ToolHistory),
            _ => None,
        }
    }
}

/// Per-model override controlling whether `temperature` may be sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemperaturePolicy {
    #[default]
    Auto,
    Always,
    Never,
    WhenOff,
    WhenOffOrDefault,
}

impl TemperaturePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
            Self::WhenOff => "when_off",
            Self::WhenOffOrDefault => "when_off_or_default",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            "when_off" => Some(Self::WhenOff),
            "when_off_or_default" => Some(Self::WhenOffOrDefault),
            _ => None,
        }
    }
}

/// Per-model override controlling the output token limit JSON field name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputTokenField {
    #[default]
    Auto,
    MaxTokens,
    MaxCompletionTokens,
    MaxOutputTokens,
}

impl OutputTokenField {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
            Self::MaxOutputTokens => "max_output_tokens",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "max_tokens" => Some(Self::MaxTokens),
            "max_completion_tokens" => Some(Self::MaxCompletionTokens),
            "max_output_tokens" => Some(Self::MaxOutputTokens),
            _ => None,
        }
    }
}

/// Structured attribution for tool rejections, denials, and execution blockers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockerSource {
    UserInstruction,
    PermissionPolicy,
    SkillRule,
    AutoReview,
    TechnicalFailure,
}

impl BlockerSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserInstruction => "user_instruction",
            Self::PermissionPolicy => "permission_policy",
            Self::SkillRule => "skill_rule",
            Self::AutoReview => "auto_review",
            Self::TechnicalFailure => "technical_failure",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user_instruction" => Some(Self::UserInstruction),
            "permission_policy" => Some(Self::PermissionPolicy),
            "skill_rule" => Some(Self::SkillRule),
            "auto_review" => Some(Self::AutoReview),
            "technical_failure" => Some(Self::TechnicalFailure),
            _ => None,
        }
    }
}

/// Unified 3-tier permission model across all capability domains (PRD §6.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    ReadOnly,
    #[default]
    Restricted,
    FullAccess,
}

impl PermissionTier {
    /// The common grant, independent of the enum discriminant or wire order.
    pub const fn intersect(self, other: Self) -> Self {
        use PermissionTier::*;
        match (self, other) {
            (ReadOnly, _) | (_, ReadOnly) => ReadOnly,
            (Restricted, _) | (_, Restricted) => Restricted,
            _ => FullAccess,
        }
    }
}

/// First-class capability domains mounted via DSH `CapabilityPackage`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    Workspace,
    Shell,
    Web,
    Browser,
    ComputerUse,
    Math,
}

impl CapabilityKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Shell => "shell",
            Self::Web => "web",
            Self::Browser => "browser",
            Self::ComputerUse => "computer_use",
            Self::Math => "math",
        }
    }
}

/// Fine-grained capability permission policy aligned with the 3-tier model (PRD §6.4).
/// Under `Restricted` (default), read-only web search/fetch is allowed by default with
/// post-DNS IP SSRF protection enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityPolicy {
    #[serde(default)]
    pub permission_tier: PermissionTier,
    #[serde(default = "default_true")]
    pub allow_workspace_read: bool,
    #[serde(default = "default_true")]
    pub allow_workspace_write: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    /// Read-only web search and fetch (subject to post-DNS IP SSRF guard).
    #[serde(default = "default_true")]
    pub allow_web_read: bool,
    /// Outbound mutating HTTP requests / uploads.
    #[serde(default)]
    pub allow_web_write: bool,
    /// Read-only headless browser inspection and screenshots.
    #[serde(default = "default_true")]
    pub allow_browser_read: bool,
    /// Interactive browser mutations (form submission, clicks, downloads, logins).
    #[serde(default)]
    pub allow_browser_interact: bool,
    /// Read-only desktop screenshot and window/UI-tree inspection.
    #[serde(default)]
    pub allow_desktop_screen_read: bool,
    /// Explicit opt-in for Windows Computer-Use input injection (required even under `FullAccess`).
    #[serde(default)]
    pub allow_computer_use: bool,
    #[serde(default = "default_true")]
    pub allow_math: bool,
    /// Block private, loopback, and link-local IP ranges after DNS resolution.
    #[serde(default = "default_true")]
    pub enforce_ssrf_guard: bool,
    /// Always block outbound web/browser requests targeting `openo1d`'s own loopback port.
    #[serde(default = "default_true")]
    pub block_daemon_loopback: bool,
    /// Optional domain allowlist (if non-empty, only listed hosts or subdomains are permitted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    /// Optional domain denylist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_domains: Vec<String>,
}

impl Default for CapabilityPolicy {
    fn default() -> Self {
        Self::for_restricted()
    }
}

impl CapabilityPolicy {
    /// Preserve explicit per-capability denials and both network boundaries.
    /// Used by project admission, checkpoint resume and live Work permissions.
    pub fn intersect(&mut self, saved: Self) {
        if *self == saved {
            return;
        }
        self.permission_tier = self.permission_tier.intersect(saved.permission_tier);
        self.allow_workspace_read &= saved.allow_workspace_read;
        self.allow_workspace_write &= saved.allow_workspace_write;
        self.allow_shell &= saved.allow_shell;
        self.allow_web_read &= saved.allow_web_read;
        self.allow_web_write &= saved.allow_web_write;
        self.allow_browser_read &= saved.allow_browser_read;
        self.allow_browser_interact &= saved.allow_browser_interact;
        self.allow_desktop_screen_read &= saved.allow_desktop_screen_read;
        self.allow_computer_use &= saved.allow_computer_use;
        self.allow_math &= saved.allow_math;
        self.enforce_ssrf_guard |= saved.enforce_ssrf_guard;
        self.block_daemon_loopback |= saved.block_daemon_loopback;

        // Each domain includes subdomains. The narrower of two overlapping
        // rules is the one admitted by both policies. An empty allowlist means
        // all hosts, so a disjoint intersection must explicitly deny its hosts.
        if self.allowed_domains.is_empty() {
            self.allowed_domains = saved.allowed_domains;
        } else if !saved.allowed_domains.is_empty() {
            let mut common: Vec<_> = self
                .allowed_domains
                .iter()
                .filter(|domain| saved.is_domain_allowed(domain))
                .chain(
                    saved
                        .allowed_domains
                        .iter()
                        .filter(|domain| self.is_domain_allowed(domain)),
                )
                .cloned()
                .collect();
            if common.is_empty() {
                self
                    .denied_domains
                    .extend(self.allowed_domains.iter().cloned());
            } else {
                common.sort_unstable();
                common.dedup();
                self.allowed_domains = common;
            }
        }
        self.denied_domains.extend(saved.denied_domains);
        self.denied_domains.sort_unstable();
        self.denied_domains.dedup();
    }

    pub fn from_tier(tier: PermissionTier) -> Self {
        match tier {
            PermissionTier::ReadOnly => Self::for_read_only(),
            PermissionTier::Restricted => Self::for_restricted(),
            PermissionTier::FullAccess => Self::for_full_access(),
        }
    }

    pub fn for_read_only() -> Self {
        Self {
            permission_tier: PermissionTier::ReadOnly,
            allow_workspace_read: true,
            allow_workspace_write: false,
            allow_shell: true,
            allow_web_read: true,
            allow_web_write: false,
            allow_browser_read: true,
            allow_browser_interact: false,
            allow_desktop_screen_read: false,
            allow_computer_use: false,
            allow_math: true,
            enforce_ssrf_guard: true,
            block_daemon_loopback: true,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
        }
    }

    pub fn for_restricted() -> Self {
        Self {
            permission_tier: PermissionTier::Restricted,
            allow_workspace_read: true,
            allow_workspace_write: true,
            allow_shell: true,
            allow_web_read: true,
            allow_web_write: false,
            allow_browser_read: true,
            allow_browser_interact: false,
            allow_desktop_screen_read: false,
            allow_computer_use: false,
            allow_math: true,
            enforce_ssrf_guard: true,
            block_daemon_loopback: true,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
        }
    }

    pub fn for_full_access() -> Self {
        Self {
            permission_tier: PermissionTier::FullAccess,
            allow_workspace_read: true,
            allow_workspace_write: true,
            allow_shell: true,
            allow_web_read: true,
            allow_web_write: true,
            allow_browser_read: true,
            allow_browser_interact: true,
            allow_desktop_screen_read: true,
            allow_computer_use: false,
            allow_math: true,
            enforce_ssrf_guard: true,
            block_daemon_loopback: true,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
        }
    }

    pub fn with_computer_use(mut self, enabled: bool) -> Self {
        self.allow_computer_use = enabled;
        if enabled {
            self.allow_desktop_screen_read = true;
        }
        self
    }

    pub fn to_sandbox_policy(&self) -> SandboxPolicy {
        match self.permission_tier {
            PermissionTier::ReadOnly => SandboxPolicy::ReadOnly,
            PermissionTier::Restricted => SandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access: self.allow_web_read,
            },
            PermissionTier::FullAccess => SandboxPolicy::DangerFullAccess,
        }
    }

    pub fn to_approval_policy(&self) -> ApprovalPolicy {
        match self.permission_tier {
            PermissionTier::FullAccess => ApprovalPolicy::Never,
            PermissionTier::ReadOnly | PermissionTier::Restricted => ApprovalPolicy::OnRequest,
        }
    }

    pub const fn is_capability_enabled(&self, kind: CapabilityKind) -> bool {
        match kind {
            CapabilityKind::Workspace => self.allow_workspace_read || self.allow_workspace_write,
            CapabilityKind::Shell => self.allow_shell,
            CapabilityKind::Web => self.allow_web_read || self.allow_web_write,
            CapabilityKind::Browser => self.allow_browser_read || self.allow_browser_interact,
            CapabilityKind::ComputerUse => {
                self.allow_desktop_screen_read || self.allow_computer_use
            }
            CapabilityKind::Math => self.allow_math,
        }
    }

    pub fn is_domain_allowed(&self, host: &str) -> bool {
        let host_lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host_lower.is_empty() {
            return false;
        }
        let matches_rule = |rule: &str| {
            let r = rule.trim().trim_end_matches('.').to_ascii_lowercase();
            !r.is_empty()
                && (host_lower == r
                    || (host_lower.len() > r.len()
                        && host_lower.ends_with(&r)
                        && host_lower.as_bytes()[host_lower.len() - r.len() - 1] == b'.'))
        };
        if self.denied_domains.iter().any(|r| matches_rule(r)) {
            return false;
        }
        if self.allowed_domains.is_empty() {
            return true;
        }
        self.allowed_domains.iter().any(|r| matches_rule(r))
    }
}

/// Three-mode token budget contract for Work & Boost runs (PRD §5.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", content = "limit", rename_all = "snake_case")]
pub enum BudgetMode {
    OutputTokens(u64),
    TotalTokens(u64),
    #[default]
    Unlimited,
}

impl BudgetMode {
    pub const fn is_exceeded(self, usage: TokenUsage) -> bool {
        match self {
            Self::OutputTokens(limit) => usage.output_tokens >= limit,
            Self::TotalTokens(limit) => {
                let total = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                };
                total >= limit
            }
            Self::Unlimited => false,
        }
    }

    pub const fn remaining(self, usage: TokenUsage) -> Option<u64> {
        match self {
            Self::OutputTokens(limit) => Some(limit.saturating_sub(usage.output_tokens)),
            Self::TotalTokens(limit) => {
                let total = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                };
                Some(limit.saturating_sub(total))
            }
            Self::Unlimited => None,
        }
    }

    /// Returns consumed fraction in basis points (`0..=10000`), or `None` for `Unlimited`.
    pub const fn consumed_bps(self, usage: TokenUsage) -> Option<u16> {
        let (used, limit) = match self {
            Self::OutputTokens(limit) => (usage.output_tokens, limit),
            Self::TotalTokens(limit) => {
                let total = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                };
                (total, limit)
            }
            Self::Unlimited => return None,
        };
        if limit == 0 {
            return Some(10_000);
        }
        let bps = ((used as u128).saturating_mul(10_000)) / (limit as u128);
        if bps > 10_000 {
            Some(10_000)
        } else {
            Some(bps as u16)
        }
    }
}

/// Machine-wide desktop Computer-Use input lease state (PRD §5.1, §6.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DesktopLeaseState {
    #[default]
    Free,
    Held {
        lease_id: String,
        holder_work_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_worker_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_id: Option<String>,
        acquired_at_ms: u64,
        expires_at_ms: u64,
    },
    EmergencyStopped {
        /// Opaque identifier of this particular stop. Legacy snapshots may
        /// omit it, but cannot authorize a reset.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stop_id: String,
        stopped_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_holder_work_id: Option<String>,
        reason: String,
    },
}
