use std::ops::AddAssign;

use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    #[default]
    Auto,
    Low,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentItem {
    Text {
        text: String,
    },
    ImageArtifact {
        artifact_id: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ImageDetail>,
    },
    /// Non-image content-addressed file stored in `ArtifactStore` (PDF, DOCX, MD, code, video, etc.).
    FileArtifact {
        artifact_id: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_len: Option<u64>,
    },
    /// Placeholder for externally referenced media whose bytes are missing or real-time A/V.
    ExternalMediaPlaceholder {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_len: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcription: Option<String>,
    },
}

impl ContentItem {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image_artifact(
        artifact_id: impl Into<String>,
        mime_type: impl Into<String>,
        width: Option<u32>,
        height: Option<u32>,
        detail: Option<ImageDetail>,
    ) -> Self {
        Self::ImageArtifact {
            artifact_id: artifact_id.into(),
            mime_type: mime_type.into(),
            width,
            height,
            detail,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text.as_str()),
            Self::ImageArtifact { .. }
            | Self::FileArtifact { .. }
            | Self::ExternalMediaPlaceholder { .. } => None,
        }
    }

    pub fn file_artifact(
        artifact_id: impl Into<String>,
        mime_type: impl Into<String>,
        name: Option<String>,
        byte_len: Option<u64>,
    ) -> Self {
        Self::FileArtifact {
            artifact_id: artifact_id.into(),
            mime_type: mime_type.into(),
            name,
            byte_len,
        }
    }

    pub fn artifact_id(&self) -> Option<&str> {
        match self {
            Self::ImageArtifact { artifact_id, .. } | Self::FileArtifact { artifact_id, .. } => {
                Some(artifact_id.as_str())
            }
            Self::Text { .. } | Self::ExternalMediaPlaceholder { .. } => None,
        }
    }

    /// Compact text representation for non-image items sent to LLM wire protocols.
    pub fn describe_attachment_text(&self) -> Option<String> {
        match self {
            Self::Text { .. } | Self::ImageArtifact { .. } => None,
            Self::FileArtifact {
                artifact_id,
                mime_type,
                name,
                byte_len,
            } => {
                let name = name.as_deref().unwrap_or("unnamed");
                match byte_len {
                    Some(n) => Some(format!(
                        "[Attached File: id={artifact_id} mime={mime_type} name={name} bytes={n}]"
                    )),
                    None => Some(format!(
                        "[Attached File: id={artifact_id} mime={mime_type} name={name}]"
                    )),
                }
            }
            Self::ExternalMediaPlaceholder {
                kind,
                external_id,
                mime_type,
                name,
                transcription,
                ..
            } => {
                let mut parts = vec![format!("kind={kind}")];
                if let Some(id) = external_id.as_deref()
                    && !id.is_empty()
                {
                    parts.push(format!("id={id}"));
                }
                if let Some(m) = mime_type.as_deref()
                    && !m.is_empty()
                {
                    parts.push(format!("mime={m}"));
                }
                if let Some(n) = name.as_deref()
                    && !n.is_empty()
                {
                    parts.push(format!("name={n}"));
                }
                let header = format!("[External Media: {}]", parts.join(" "));
                match transcription.as_deref().filter(|t| !t.trim().is_empty()) {
                    Some(t) => Some(format!("{header} {t}")),
                    None => Some(header),
                }
            }
        }
    }

    pub const fn is_image(&self) -> bool {
        matches!(self, Self::ImageArtifact { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutputPayload {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ContentItem>,
}

impl ToolOutputPayload {
    pub fn from_text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            success: None,
            attachments: Vec::new(),
        }
    }

    pub fn with_success(content: impl Into<String>, success: bool) -> Self {
        Self {
            content: content.into(),
            success: Some(success),
            attachments: Vec::new(),
        }
    }

    pub fn with_attachments(
        content: impl Into<String>,
        success: Option<bool>,
        attachments: Vec<ContentItem>,
    ) -> Self {
        Self {
            content: content.into(),
            success,
            attachments,
        }
    }

    pub fn push_attachment(&mut self, item: ContentItem) {
        self.attachments.push(item);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseItem {
    Message {
        role: Role,
        content: Vec<ContentItem>,
    },
    Reasoning {
        content: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: ToolOutputPayload,
    },
    CustomToolCall {
        call_id: String,
        name: String,
        input: String,
    },
    CustomToolCallOutput {
        call_id: String,
        output: ToolOutputPayload,
    },
}

impl ResponseItem {
    pub fn message(role: Role, text: impl Into<String>) -> Self {
        Self::Message {
            role,
            content: vec![ContentItem::text(text)],
        }
    }

    pub fn message_with_content(role: Role, content: Vec<ContentItem>) -> Self {
        Self::Message { role, content }
    }

    pub fn reasoning(content: impl Into<String>) -> Self {
        Self::Reasoning {
            content: content.into(),
        }
    }

    pub fn reasoning_text(&self) -> Option<&str> {
        match self {
            Self::Reasoning { content } => Some(content.as_str()),
            _ => None,
        }
    }

    pub fn message_text(&self) -> Option<String> {
        match self {
            Self::Message { content, .. } => {
                let mut out = String::new();
                for item in content {
                    if let ContentItem::Text { text } = item {
                        if !out.is_empty() && !text.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                }
                Some(out)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// `None` = unreported (or legacy row without raw provenance),
    /// `Some(0)` = provider explicitly reported zero cache hits,
    /// `Some(n)` = provider reported `n` cached input tokens.
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    /// Cumulative `input_tokens` across turns where `cached_input_tokens` was
    /// explicitly reported (`Some(_)`). Serves as the independent denominator for
    /// cache hit rate (`hits / reported_input`) and coverage (`reported_input / input_tokens`).
    #[serde(default)]
    pub cache_reported_input_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl TokenUsage {
    pub const fn with_cache_metrics(
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: Option<u64>,
        total_tokens: u64,
    ) -> Self {
        let cache_reported_input_tokens = if cached_input_tokens.is_some() {
            input_tokens
        } else {
            0
        };
        Self {
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_reported_input_tokens,
            total_tokens,
        }
    }

    /// Compatible endpoints can omit the total. Cache hits are already
    /// included in input tokens. Keep the wire values intact.
    pub const fn display_total(&self) -> u64 {
        if self.total_tokens == 0 {
            self.input_tokens.saturating_add(self.output_tokens)
        } else {
            self.total_tokens
        }
    }

    /// Cache hit rate over turns that explicitly reported cache metrics:
    /// `hits / cache_reported_input_tokens`.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        if self.cache_reported_input_tokens == 0 {
            return None;
        }
        let hits = self.cached_input_tokens?;
        Some((hits.min(self.cache_reported_input_tokens) as f64)
            / (self.cache_reported_input_tokens as f64))
    }

    /// Fraction of total `input_tokens` covered by explicit cache reporting:
    /// `cache_reported_input_tokens / input_tokens`.
    pub fn cache_coverage(&self) -> Option<f64> {
        if self.input_tokens == 0 {
            return None;
        }
        Some((self.cache_reported_input_tokens.min(self.input_tokens) as f64)
            / (self.input_tokens as f64))
    }
}

impl<'de> Deserialize<'de> for TokenUsage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawTokenUsage {
            #[serde(default)]
            input_tokens: u64,
            #[serde(default)]
            output_tokens: u64,
            #[serde(default)]
            cached_input_tokens: Option<u64>,
            #[serde(default)]
            cache_reported_input_tokens: Option<u64>,
            #[serde(default)]
            total_tokens: u64,
        }
        let raw = RawTokenUsage::deserialize(deserializer)?;
        let (cached_input_tokens, cache_reported_input_tokens) =
            match raw.cache_reported_input_tokens {
                Some(reported) => (raw.cached_input_tokens, reported),
                None => match raw.cached_input_tokens {
                    // Legacy rows saved `0` even when the provider omitted cache metrics.
                    // Without the reported-input denominator, treat `0` as unknown.
                    Some(hits) if hits > 0 => (Some(hits), raw.input_tokens),
                    _ => (None, 0),
                },
            };
        Ok(Self {
            input_tokens: raw.input_tokens,
            output_tokens: raw.output_tokens,
            cached_input_tokens,
            cache_reported_input_tokens,
            total_tokens: raw.total_tokens,
        })
    }
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_reported_input_tokens = self
            .cache_reported_input_tokens
            .saturating_add(rhs.cache_reported_input_tokens);
        self.cached_input_tokens = match (self.cached_input_tokens, rhs.cached_input_tokens) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.total_tokens = self.total_tokens.saturating_add(rhs.total_tokens);
    }
}
