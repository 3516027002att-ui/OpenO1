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
            Self::ImageArtifact { .. } => None,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(rhs.cached_input_tokens);
        self.total_tokens = self.total_tokens.saturating_add(rhs.total_tokens);
    }
}
