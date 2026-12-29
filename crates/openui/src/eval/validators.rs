//! All 9 OpenUI form validation rules with strict security hardening:
//! - `url`: enforces `http:` or `https:` scheme (rejects `javascript:`, `file:`, `data:`).
//! - `numeric`: strict full-string finite float parse (rejects `"12abc"`).
//! - `pattern`: `RegexBuilder::size_limit(64 KiB)` + bounded 32-slot LRU cache.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::{REGEX_LRU_CAPACITY, REGEX_SIZE_LIMIT};

pub const FORM_VALIDATORS: &[&str] = &[
    "required",
    "email",
    "url",
    "numeric",
    "min",
    "max",
    "minLength",
    "maxLength",
    "pattern",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "camelCase")]
pub enum ValidationRule {
    Required,
    Email,
    Url,
    Numeric,
    Min { value: f64 },
    Max { value: f64 },
    MinLength { value: usize },
    MaxLength { value: usize },
    Pattern { value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub rule: String,
    pub message: String,
}

static REGEX_CACHE: OnceLock<Mutex<VecDeque<(String, Regex)>>> = OnceLock::new();

fn compile_cached_regex(pattern: &str) -> Result<Regex, String> {
    let cache = REGEX_CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(REGEX_LRU_CAPACITY)));
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = guard.iter().position(|(k, _)| k == pattern) {
            let entry = guard.remove(pos).unwrap();
            let re = entry.1.clone();
            guard.push_back(entry);
            return Ok(re);
        }
    }
    let compiled = RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid pattern: {e}"))?;
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= REGEX_LRU_CAPACITY {
            guard.pop_front();
        }
        guard.push_back((pattern.to_owned(), compiled.clone()));
    }
    Ok(compiled)
}

/// Validates an evaluated [`crate::Val`] against OpenUI form validation rules.
///
/// For arrays (e.g. multi-select fields), `required` checks non-emptiness while
/// string/numeric rules (`minLength`, `maxLength`, `email`, `url`, `numeric`,
/// `min`, `max`, `pattern`) apply only to non-array scalar values.
pub fn validate_value(value: &crate::Val, rules: &[ValidationRule]) -> Vec<ValidationIssue> {
    match value {
        crate::Val::Null => validate_field("", rules),
        crate::Val::Arr(items) => {
            let mut issues = Vec::new();
            if items.is_empty() && rules.iter().any(|r| matches!(r, ValidationRule::Required)) {
                issues.push(ValidationIssue {
                    rule: "required".into(),
                    message: "此项为必填".into(),
                });
            }
            issues
        }
        other => validate_field(&crate::to_string_js(other), rules),
    }
}

/// Validates a string value against all configured rules.
pub fn validate_field(value: &str, rules: &[ValidationRule]) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    let trimmed = value.trim();

    for rule in rules {
        match rule {
            ValidationRule::Required => {
                if trimmed.is_empty() {
                    issues.push(ValidationIssue {
                        rule: "required".into(),
                        message: "此项为必填".into(),
                    });
                }
            }
            ValidationRule::Email if !trimmed.is_empty() => {
                let valid = trimmed.split_once('@').is_some_and(|(local, domain)| {
                    !local.is_empty()
                        && !domain.is_empty()
                        && !domain.contains('@')
                        && domain.contains('.')
                        && !domain.starts_with('.')
                        && !domain.ends_with('.')
                        && !trimmed.chars().any(char::is_whitespace)
                });
                if !valid {
                    issues.push(ValidationIssue {
                        rule: "email".into(),
                        message: "请输入有效的电子邮箱地址".into(),
                    });
                }
            }
            ValidationRule::Url if !trimmed.is_empty() => {
                if !is_safe_http_url(trimmed) {
                    issues.push(ValidationIssue {
                        rule: "url".into(),
                        message: "仅支持 http:// 或 https:// 网址".into(),
                    });
                }
            }
            ValidationRule::Numeric if !trimmed.is_empty() => {
                let ok = trimmed.parse::<f64>().is_ok_and(f64::is_finite);
                if !ok {
                    issues.push(ValidationIssue {
                        rule: "numeric".into(),
                        message: "请输入有效数字".into(),
                    });
                }
            }
            ValidationRule::Min { value: min } if !trimmed.is_empty() => {
                match trimmed.parse::<f64>() {
                    Ok(n) if n.is_finite() && n >= *min => {}
                    _ => issues.push(ValidationIssue {
                        rule: "min".into(),
                        message: format!("不能小于 {min}"),
                    }),
                }
            }
            ValidationRule::Max { value: max } if !trimmed.is_empty() => {
                match trimmed.parse::<f64>() {
                    Ok(n) if n.is_finite() && n <= *max => {}
                    _ => issues.push(ValidationIssue {
                        rule: "max".into(),
                        message: format!("不能大于 {max}"),
                    }),
                }
            }
            ValidationRule::MinLength { value: min_len } => {
                if value.chars().count() < *min_len {
                    issues.push(ValidationIssue {
                        rule: "minLength".into(),
                        message: format!("长度不能少于 {min_len} 个字符"),
                    });
                }
            }
            ValidationRule::MaxLength { value: max_len } => {
                if value.chars().count() > *max_len {
                    issues.push(ValidationIssue {
                        rule: "maxLength".into(),
                        message: format!("长度不能超过 {max_len} 个字符"),
                    });
                }
            }
            ValidationRule::Pattern { value: pat } if !trimmed.is_empty() => {
                match compile_cached_regex(pat) {
                    Ok(re) => {
                        if !re.is_match(value) {
                            issues.push(ValidationIssue {
                                rule: "pattern".into(),
                                message: "格式不符合要求".into(),
                            });
                        }
                    }
                    Err(msg) => issues.push(ValidationIssue {
                        rule: "pattern".into(),
                        message: msg,
                    }),
                }
            }
            _ => {}
        }
    }
    issues
}

/// Parses an OpenUI `rules` JSON object (`{ required: true, min: 0, pattern: "..." }`).
pub fn parse_rules_json(obj: &serde_json::Map<String, JsonValue>) -> Vec<ValidationRule> {
    let mut rules = Vec::new();
    if obj.get("required").and_then(JsonValue::as_bool) == Some(true) {
        rules.push(ValidationRule::Required);
    }
    if obj.get("email").and_then(JsonValue::as_bool) == Some(true) {
        rules.push(ValidationRule::Email);
    }
    if obj.get("url").and_then(JsonValue::as_bool) == Some(true) {
        rules.push(ValidationRule::Url);
    }
    if obj.get("numeric").and_then(JsonValue::as_bool) == Some(true) {
        rules.push(ValidationRule::Numeric);
    }
    if let Some(v) = obj.get("min").and_then(JsonValue::as_f64) {
        rules.push(ValidationRule::Min { value: v });
    }
    if let Some(v) = obj.get("max").and_then(JsonValue::as_f64) {
        rules.push(ValidationRule::Max { value: v });
    }
    if let Some(v) = obj.get("minLength").and_then(JsonValue::as_u64) {
        rules.push(ValidationRule::MinLength { value: v as usize });
    }
    if let Some(v) = obj.get("maxLength").and_then(JsonValue::as_u64) {
        rules.push(ValidationRule::MaxLength { value: v as usize });
    }
    if let Some(p) = obj.get("pattern").and_then(JsonValue::as_str) {
        rules.push(ValidationRule::Pattern { value: p.to_owned() });
    }
    rules
}

/// Strictly validates `http://` or `https://` scheme with non-empty host.
pub fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        r
    } else {
        // Check case-insensitive scheme prefix cleanly without pulling `url` crate into `openo1-openui`.
        let lower = trimmed.to_ascii_lowercase();
        if let Some(r) = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"))
        {
            &trimmed[trimmed.len() - r.len()..]
        } else {
            return false;
        }
    };
    if rest.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('\\') {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    !host_port.is_empty()
}
