//! One source of truth for the desktop picker and the two wire adapters.
//! The provider's flag permits specifying an effort. It does not switch off
//! a model's default reasoning. See docs/MODEL_REASONING.md for sources.

use crate::{OutputTokenField, ProviderDialect, ReasoningEffort as Effort, TemperaturePolicy};
use Effort::{High, Low, Max, Medium, Minimal, Off, XHigh};

// Effort is a wire value. Model aliases and snapshot suffixes must never
// narrow this menu or translate a selected value into a different one.
const OPENAI: &[Effort] = &[Off, Minimal, Low, Medium, High, XHigh, Max];
const GEMINI: &[Effort] = &[Off, Minimal, Low, Medium, High, XHigh];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Temperature {
    Always,
    Never,
    WhenOff,
    WhenOffOrDefault,
}

/// Values suggested by a task policy. Resolve them only after the final
/// endpoint, model and effective reasoning effort are known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplingDefaults {
    pub temperature: f64,
    pub top_k: u8,
    pub top_p: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SamplingParams {
    Temperature { value: f64, top_k: Option<u8> },
    TopP(f64),
}

/// Public per-dispatch settings, with the same fixed-point units as a
/// role's temperature_bps. Provider defaults are deliberately not guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SamplingSnapshot {
    Automatic {
        temperature_bps: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        top_k: Option<u8>,
    },
    TopP {
        top_p_bps: u16,
    },
    Manual {
        temperature_bps: u16,
    },
    ManualUnsupported,
    ProviderDefault,
}

impl SamplingSnapshot {
    pub fn from_params(params: Option<SamplingParams>, manual: bool) -> Self {
        let bps = |value: f64| (value * 10_000.0).round() as u16;
        match params {
            Some(SamplingParams::Temperature { value, .. }) if manual => Self::Manual {
                temperature_bps: bps(value),
            },
            Some(SamplingParams::Temperature { value, top_k }) => Self::Automatic {
                temperature_bps: bps(value),
                top_k,
            },
            Some(SamplingParams::TopP(p)) => Self::TopP { top_p_bps: bps(p) },
            None if manual => Self::ManualUnsupported,
            None => Self::ProviderDefault,
        }
    }
}

/// Parameters that the automatic task policy can vary for this request.
/// The settings UI and the wire adapter use the same capability decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SamplingControl {
    Temperature,
    TemperatureAndTopK { minimum_temperature: f64 },
    TopP,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoSampling {
    Disabled,
    Temperature,
    DeepSeekFlash,
    DashScope { thinking_floor: bool },
}

/// Strips trailing `/chat/completions` or `/responses` (case-insensitive) and trailing
/// slashes from a provider `base_url` while preserving query and fragment semantics.
/// Must run BEFORE `for_endpoint`, `is_opencode_go`, and `build_http_client`.
#[must_use]
pub fn normalize_provider_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = url::Url::parse(trimmed) else {
        let no_slash = trimmed.trim_end_matches('/');
        let lower = no_slash.to_ascii_lowercase();
        for suffix in ["/chat/completions", "/responses"] {
            if lower.ends_with(suffix) {
                return no_slash[..no_slash.len() - suffix.len()]
                    .trim_end_matches('/')
                    .to_string();
            }
        }
        return no_slash.to_string();
    };
    let path = parsed.path().trim_end_matches('/').to_string();
    let lower = path.to_ascii_lowercase();
    let mut new_path = path.as_str();
    for suffix in ["/chat/completions", "/responses"] {
        if lower.ends_with(suffix) {
            new_path = path[..path.len() - suffix.len()].trim_end_matches('/');
            break;
        }
    }
    if new_path != parsed.path() {
        parsed.set_path(new_path);
    }
    let mut out = parsed.to_string();
    if parsed.query().is_none() && parsed.fragment().is_none() {
        while out.ends_with('/') {
            out.pop();
        }
    }
    out
}

/// Joins an endpoint path suffix (e.g. `"/chat/completions"`) onto a normalized
/// `base_url`, keeping any `?query` and `#fragment` strictly after the path.
#[must_use]
pub fn join_endpoint_path(base_url: &str, suffix: &str) -> String {
    let normalized = normalize_provider_base_url(base_url);
    let suffix = suffix.trim_start_matches('/');
    let Ok(mut parsed) = url::Url::parse(&normalized) else {
        return format!("{}/{suffix}", normalized.trim_end_matches('/'));
    };
    let existing = parsed.path().trim_end_matches('/');
    let joined = if existing.is_empty() {
        format!("/{suffix}")
    } else {
        format!("{existing}/{suffix}")
    };
    parsed.set_path(&joined);
    parsed.into()
}

/// Returns `true` when `model` clearly belongs to a non-DeepSeek family even if
/// served behind a gateway whose provider `dialect` is set to `deep_seek`.
#[must_use]
pub fn is_obviously_non_deepseek_model(model: &str) -> bool {
    let requested = model.trim();
    let tail = requested.rsplit('/').next().unwrap_or_default();
    let lower = tail.to_ascii_lowercase();
    let id = without_snapshot(&lower);
    if id.is_empty() {
        return false;
    }
    if id.contains("deepseek") {
        return false;
    }
    matches!(id, "o1" | "o3" | "o4")
        || [
            "muse-",
            "gpt-",
            "claude-",
            "gemini-",
            "qwen",
            "o1-",
            "o3-",
            "o4-",
            "llama",
            "mistral",
            "command-",
            "grok",
            "nova-",
            "glm-",
            "kimi-",
            "moonshot",
        ]
        .iter()
        .any(|prefix| id.starts_with(prefix))
}

impl ProviderDialect {
    /// Model names and URL paths are not authority to send private reasoning.
    /// Non-official gateways require an explicit DeepSeek dialect.
    #[must_use]
    pub fn for_endpoint(self, base_url: &str) -> Self {
        let normalized = normalize_provider_base_url(base_url);
        if self == Self::OpenAiCompatible
            && normalized
                .as_bytes()
                .windows(b"deepseek".len())
                .any(|w| w.eq_ignore_ascii_case(b"deepseek"))
            && url::Url::parse(&normalized).is_ok_and(|url| {
                url.scheme() == "https" && url.host_str() == Some("api.deepseek.com")
            })
        {
            Self::DeepSeek
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelCapabilities {
    /// Protocol values in display order. The provider interprets each value.
    pub efforts: &'static [Effort],
    pub output_field: &'static str,
    temperature: Temperature,
    auto_sampling: AutoSampling,
}

impl ModelCapabilities {
    #[must_use]
    pub fn for_model(
        dialect: ProviderDialect,
        base_url: &str,
        model: &str,
        supports_reasoning: bool,
    ) -> Self {
        let normalized_url = normalize_provider_base_url(base_url);
        let dialect = dialect.for_endpoint(&normalized_url);
        let responses = dialect == ProviderDialect::OpenAiResponses;
        let endpoint = url::Url::parse(&normalized_url).ok();
        let host = endpoint.as_ref().and_then(url::Url::host_str);
        let efforts = match (supports_reasoning, dialect, host) {
            (false, _, _) => &[][..],
            (true, ProviderDialect::OpenAiCompatible, Some("api.anthropic.com")) => &[],
            (
                true,
                ProviderDialect::OpenAiCompatible,
                Some("generativelanguage.googleapis.com"),
            ) => GEMINI,
            _ => OPENAI,
        };
        let mut result = Self {
            efforts,
            output_field: if responses {
                "max_output_tokens"
            } else {
                "max_tokens"
            },
            temperature: Temperature::Always,
            auto_sampling: AutoSampling::Disabled,
        };
        let lower;
        let requested = model.trim();
        let model = requested.rsplit('/').next().unwrap_or_default();
        let id = if model.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = model.to_ascii_lowercase();
            &lower
        } else {
            model
        };
        if id.is_empty() {
            return result;
        }
        let id = without_snapshot(id);
        // Model-specific limits still apply to temperature and token fields.
        let deepseek = matches!(
            id,
            "deepseek-flash"
                | "deepseek-v4-pro"
                | "deepseek-v4-flash"
                | "deepseek-v4-flash-vision-exp"
                | "deepseek-v4.1-flash"
                | "deepseek-v4.1-pro"
        );
        if matches!(id, "deepseek-chat" | "deepseek-reasoner") {
            if id == "deepseek-reasoner" {
                result.temperature = Temperature::Never;
            }
            return result;
        }
        if deepseek || (dialect == ProviderDialect::DeepSeek && !is_obviously_non_deepseek_model(id)) {
            result.temperature = Temperature::WhenOff;
            if deepseek && !id.starts_with("deepseek-v4.1-") && requested == id {
                result.auto_sampling = if matches!(
                    id,
                    "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp"
                ) && endpoint.as_ref().is_some_and(|url| {
                    official_sampling_endpoint(url)
                        && url.host_str() == Some("api.deepseek.com")
                        && matches!(url.path().trim_end_matches('/'), "" | "/v1")
                }) {
                    AutoSampling::DeepSeekFlash
                } else {
                    AutoSampling::Temperature
                };
            }
        } else if dialect == ProviderDialect::OpenAiCompatible && host == Some("api.anthropic.com")
        {
            result.temperature = Temperature::Never;
        } else if id.starts_with("gemini-")
            && !responses
            && let Some(url) = endpoint.as_ref()
            && host == Some("generativelanguage.googleapis.com")
        {
            if requested == id
                && matches!(
                    id.strip_suffix("-preview").unwrap_or(id),
                    "gemini-2.5-flash" | "gemini-2.5-flash-lite" | "gemini-2.5-pro"
                )
                && official_sampling_endpoint(url)
                && url.path().trim_end_matches('/') == "/v1beta/openai"
            {
                result.auto_sampling = AutoSampling::Temperature;
            }
        } else if id.starts_with("qwen")
            && !responses
            && let Some(url) = endpoint.as_ref()
            && matches!(
                url.host_str(),
                Some(
                    "dashscope.aliyuncs.com"
                        | "dashscope-intl.aliyuncs.com"
                        | "dashscope-us.aliyuncs.com"
                )
            )
        {
            // top_k is a DashScope Chat extension. A model name alone is
            // insufficient evidence that the gateway accepts it.
            if requested == id
                && official_sampling_endpoint(url)
                && url.path().trim_end_matches('/') == "/compatible-mode/v1"
                && matches!(
                    id,
                    "qwen4-max"
                        | "qwen4-35b-a3b"
                        | "qwen3.8-max"
                        | "qwen3.8-flash"
                        | "qwen-max"
                        | "qwen-plus"
                        | "qwen-flash"
                        | "qwen3-coder-plus"
                        | "qwen3-coder-flash"
                )
            {
                result.auto_sampling = AutoSampling::DashScope {
                    thinking_floor: id.starts_with("qwen3.8-"),
                };
            }
        } else if id.starts_with("gpt-")
            || matches!(id, "o1" | "o3" | "o4")
            || id.starts_with("o1-")
            || id.starts_with("o3-")
            || id.starts_with("o4-")
        {
            result.openai(id, responses);
            if requested != id && !is_gpt_snapshot(requested, id) {
                result.auto_sampling = AutoSampling::Disabled;
            }
        }
        result
    }

    fn openai(&mut self, id: &str, responses: bool) {
        if !responses && !id.starts_with("gpt-3") && !id.starts_with("gpt-4") {
            self.output_field = "max_completion_tokens";
        }
        self.temperature = Temperature::Never;
        match id {
            "gpt-6.1-terra" | "gpt-6-sol" | "gpt-6-luna" | "gpt-5.6" | "gpt-5.6-sol"
            | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-5.5" => {
                self.temperature = Temperature::WhenOff;
                self.auto_sampling = AutoSampling::Temperature;
            }
            "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.4-nano" | "gpt-5.2" | "gpt-5.1" => {
                self.temperature = Temperature::WhenOffOrDefault;
                self.auto_sampling = AutoSampling::Temperature;
            }
            _ if id.starts_with("gpt-3") || id.starts_with("gpt-4") => {
                // Keep the legacy manual override for compatible gateways.
                // Prefixes alone do not establish automatic sampling support.
                self.temperature = Temperature::Always;
                if matches!(
                    id,
                    "gpt-3.5-turbo"
                        | "gpt-4"
                        | "gpt-4-turbo"
                        | "gpt-4o"
                        | "gpt-4o-mini"
                        | "gpt-4.1"
                        | "gpt-4.1-mini"
                        | "gpt-4.1-nano"
                ) {
                    self.auto_sampling = AutoSampling::Temperature;
                }
            }
            _ => {}
        }
    }

    /// Applies explicit per-model profile overrides for temperature policy and output token field.
    #[must_use]
    pub fn with_overrides(
        mut self,
        temperature_policy: TemperaturePolicy,
        output_token_field: OutputTokenField,
    ) -> Self {
        match temperature_policy {
            TemperaturePolicy::Auto => {}
            TemperaturePolicy::Always => self.temperature = Temperature::Always,
            TemperaturePolicy::Never => self.temperature = Temperature::Never,
            TemperaturePolicy::WhenOff => self.temperature = Temperature::WhenOff,
            TemperaturePolicy::WhenOffOrDefault => {
                self.temperature = Temperature::WhenOffOrDefault;
            }
        }
        match output_token_field {
            OutputTokenField::Auto => {}
            OutputTokenField::MaxTokens => self.output_field = "max_tokens",
            OutputTokenField::MaxCompletionTokens => self.output_field = "max_completion_tokens",
            OutputTokenField::MaxOutputTokens => self.output_field = "max_output_tokens",
        }
        self
    }

    /// Keep an exact wire value or omit it when this API cannot accept it.
    #[must_use]
    pub fn normalize(self, effort: Option<Effort>) -> Option<Effort> {
        effort.filter(|level| self.efforts.contains(level))
    }

    #[must_use]
    pub fn allows_temperature(self, effort: Option<Effort>) -> bool {
        match self.temperature {
            Temperature::Always => true,
            Temperature::Never => false,
            Temperature::WhenOff => self.normalize(effort) == Some(Off),
            Temperature::WhenOffOrDefault => matches!(self.normalize(effort), None | Some(Off)),
        }
    }

    /// Never toggle reasoning to make sampling available. Unrecognized
    /// models keep provider defaults even when they accept manual overrides.
    #[must_use]
    pub fn sampling_control(self, effort: Option<Effort>) -> Option<SamplingControl> {
        if !self.allows_temperature(effort) {
            // Flash applies top_p only while thinking. V4 Pro fixes its
            // own value in that mode, including when tools are present.
            return (self.auto_sampling == AutoSampling::DeepSeekFlash)
                .then_some(SamplingControl::TopP);
        }
        match self.auto_sampling {
            AutoSampling::Disabled => None,
            AutoSampling::Temperature | AutoSampling::DeepSeekFlash => {
                Some(SamplingControl::Temperature)
            }
            AutoSampling::DashScope { thinking_floor } => {
                let minimum_temperature = if thinking_floor && self.normalize(effort) != Some(Off) {
                    0.6
                } else {
                    0.0
                };
                Some(SamplingControl::TemperatureAndTopK {
                    minimum_temperature,
                })
            }
        }
    }

    /// A manual temperature, even zero, suppresses all automatic fields.
    /// Use this decision for both the outgoing payload and Work details.
    #[must_use]
    pub fn sampling_params(
        self,
        effort: Option<Effort>,
        temperature: Option<f32>,
        defaults: Option<SamplingDefaults>,
    ) -> Option<SamplingParams> {
        if let Some(value) = temperature {
            return self
                .allows_temperature(effort)
                .then_some(SamplingParams::Temperature {
                    value: f64::from(value),
                    top_k: None,
                });
        }
        self.adaptive_sampling(effort, defaults?)
    }

    #[must_use]
    pub fn adaptive_sampling(
        self,
        effort: Option<Effort>,
        defaults: SamplingDefaults,
    ) -> Option<SamplingParams> {
        let control = self.sampling_control(effort)?;
        if control == SamplingControl::TopP {
            return (0.95..=1.0)
                .contains(&defaults.top_p)
                .then_some(SamplingParams::TopP(defaults.top_p));
        }
        let mut value = defaults.temperature;
        if !(0.0..2.0).contains(&value) {
            return None;
        }
        let top_k = if let SamplingControl::TemperatureAndTopK {
            minimum_temperature,
        } = control
        {
            value = value.max(minimum_temperature);
            (1..=100)
                .contains(&defaults.top_k)
                .then_some(defaults.top_k)
        } else {
            None
        };
        Some(SamplingParams::Temperature { value, top_k })
    }
}

// Host and API path are checked separately for each vendor. Extension
// parameters must not be inferred from the hostname of a different origin.
fn official_sampling_endpoint(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

// Only an unqualified, exact GPT ID with a valid date may inherit automatic sampling.
fn is_gpt_snapshot(requested: &str, id: &str) -> bool {
    if !id.starts_with("gpt-") || without_snapshot(requested) != id || requested == id {
        return false;
    }
    // without_snapshot has already validated the ASCII "-YYYY-MM-DD" shape.
    let stamp = &requested[id.len()..];
    let year = stamp[1..5].parse::<u16>().unwrap_or_default();
    let month = stamp[6..8].parse::<u8>().unwrap_or_default();
    let day = stamp[9..11].parse::<u8>().unwrap_or_default();
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day)
}

fn without_snapshot(id: &str) -> &str {
    if let Some((name, stamp)) = id.split_at_checked(id.len().saturating_sub(11))
        && stamp.len() == 11
        && stamp.bytes().enumerate().all(|(i, c)| match i {
            0 | 5 | 8 => c == b'-',
            _ => c.is_ascii_digit(),
        })
    {
        return name;
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProviderDialect::{DeepSeek, OpenAiCompatible as Chat, OpenAiResponses as Responses};

    #[test]
    fn wire_efforts_are_independent_of_model_and_sampling_limits() {
        let caps = |d, id| ModelCapabilities::for_model(d, "", id, true);
        for dialect in [Chat, Responses, DeepSeek] {
            for id in [
                "openai/GPT-5.4-2026-03-05",
                "gpt-6-sol",
                "gpt-4o-mini",
                "deepseek-flash",
                "alias",
            ] {
                assert_eq!(caps(dialect, id).efforts, OPENAI);
                for &level in OPENAI {
                    assert_eq!(caps(dialect, id).normalize(Some(level)), Some(level));
                }
            }
        }
        assert!(caps(Chat, "gpt-5.4").allows_temperature(None));
        assert!(!caps(Chat, "gpt-5.4").allows_temperature(Some(Low)));
        assert!(!caps(Chat, "gpt-5.5").allows_temperature(None));
        assert!(caps(Chat, "gpt-5.5").allows_temperature(Some(Off)));
        for effort in [Off, Minimal, Low, Medium, High, XHigh, Max] {
            assert_eq!(Effort::parse(effort.as_str()), Some(effort));
            assert_eq!(serde_json::to_value(effort).unwrap(), effort.as_str());
        }
    }

    #[test]
    fn aliases_and_provider_preferences_do_not_override_protocol_limits() {
        let caps = |d, url, id, allow| ModelCapabilities::for_model(d, url, id, allow);
        let ds = caps(DeepSeek, "", "my-alias", true);
        assert_eq!(ds.efforts, OPENAI);
        assert_eq!(ds.normalize(Some(Medium)), Some(Medium));
        assert!(!ds.allows_temperature(None));
        assert!(ds.allows_temperature(Some(Off)));
        assert_eq!(
            caps(DeepSeek, "", "alias", false).normalize(Some(Off)),
            None
        );
        assert_eq!(caps(Chat, "", "alias", true).efforts, OPENAI);
        assert_eq!(caps(Chat, "https://API.DeepSeek.com/v1", "alias", true), ds);
        for url in [
            "http://api.deepseek.com",
            "https://gw.example/api.deepseek.com",
            "https://api.deepseek.com.example",
            "https://api.deepseek.com@gw.example",
        ] {
            assert_eq!(caps(Chat, url, "alias", true).efforts, OPENAI);
        }
        assert_eq!(
            Responses.for_endpoint("https://api.deepseek.com/v1"),
            Responses
        );
        assert!(
            caps(Chat, "https://api.anthropic.com/v1", "claude", true)
                .efforts
                .is_empty()
        );
        assert_eq!(
            caps(Chat, "https://gw.example/api.anthropic.com", "claude", true).efforts,
            OPENAI
        );
        assert_eq!(
            caps(
                Chat,
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "gemini-3-flash-preview",
                true
            )
            .efforts,
            GEMINI
        );
        assert_eq!(
            caps(
                Chat,
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "qwen4-max",
                true
            )
            .efforts,
            OPENAI
        );
    }

    #[test]
    fn normalize_url_and_non_deepseek_guard_preserve_query_and_prevent_bleed() {
        assert_eq!(
            normalize_provider_base_url("https://api.example.com/v1/chat/completions/"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            normalize_provider_base_url("https://api.example.com/v1/responses?api-version=2025"),
            "https://api.example.com/v1?api-version=2025"
        );
        assert_eq!(
            join_endpoint_path(
                "https://api.example.com/v1/chat/completions?api-version=2025",
                "/chat/completions"
            ),
            "https://api.example.com/v1/chat/completions?api-version=2025"
        );
        assert!(is_obviously_non_deepseek_model("muse-ember-1.1"));
        assert!(is_obviously_non_deepseek_model("openai/gpt-5.4"));
        assert!(is_obviously_non_deepseek_model("claude-4-sonnet"));
        assert!(is_obviously_non_deepseek_model("gemini-2.5-pro"));
        assert!(is_obviously_non_deepseek_model("qwen4-max"));
        assert!(!is_obviously_non_deepseek_model("deepseek-flash"));
        assert!(!is_obviously_non_deepseek_model("deepseek/deepseek-v4-pro"));

        // Non-DeepSeek models behind a gateway with dialect=deep_seek must not inherit WhenOff.
        let muse = ModelCapabilities::for_model(DeepSeek, "https://gw.example/v1", "muse-ember-1.1", true);
        assert!(muse.allows_temperature(None));
        let ds_flash = ModelCapabilities::for_model(DeepSeek, "https://gw.example/v1", "deepseek-flash", true);
        assert!(!ds_flash.allows_temperature(None));
        assert!(ds_flash.allows_temperature(Some(Off)));
        // deepseek-r1 must remain out of the DeepSeek thinking allowlist.
        assert_eq!(
            ModelCapabilities::for_model(Chat, "https://api.deepseek.com/v1", "deepseek-r1", true).efforts,
            OPENAI
        );
        assert_eq!(
            ModelCapabilities::for_model(Chat, "https://gw.example/v1", "deepseek-r1", true).efforts,
            OPENAI
        );
        // Official DeepSeek endpoint with trailing /chat/completions still resolves dialect
        // and preserves normalized path-sensitive auto sampling capabilities.
        assert_eq!(
            Chat.for_endpoint("https://api.deepseek.com/v1/chat/completions"),
            DeepSeek
        );
        let ds_trailing = ModelCapabilities::for_model(
            Chat,
            "https://api.deepseek.com/v1/chat/completions",
            "deepseek-flash",
            true,
        );
        assert_eq!(
            ds_trailing.sampling_control(Some(High)),
            Some(SamplingControl::TopP)
        );
    }
}
