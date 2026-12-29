use openo1_protocol::ContentItem;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolSpec {
    Function(FunctionToolSpec),
    Freeform(FreeformToolSpec),
}

impl ToolSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Function(spec) => &spec.name,
            Self::Freeform(spec) => &spec.name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeformToolSpec {
    pub name: String,
    pub description: String,
    pub format: FreeformToolFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeformToolFormat {
    pub r#type: String,
    pub syntax: String,
    pub definition: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApplyPatchMode {
    #[default]
    Freeform,
    Function,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolPayload {
    Function { arguments: String },
    Custom { input: String },
}

impl ToolPayload {
    pub fn preview(&self) -> String {
        match self {
            Self::Function { arguments } => arguments.clone(),
            Self::Custom { input } => input.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub payload: ToolPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: String,
    pub success: bool,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ContentItem>,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            success: true,
            metadata: serde_json::Value::Null,
            attachments: Vec::new(),
        }
    }

    pub fn ok_with_metadata(content: impl Into<String>, metadata: serde_json::Value) -> Self {
        Self {
            content: content.into(),
            success: true,
            metadata,
            attachments: Vec::new(),
        }
    }

    pub fn ok_with_attachments(
        content: impl Into<String>,
        metadata: serde_json::Value,
        attachments: Vec<ContentItem>,
    ) -> Self {
        Self {
            content: content.into(),
            success: true,
            metadata,
            attachments,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            success: false,
            metadata: serde_json::Value::Null,
            attachments: Vec::new(),
        }
    }

    pub fn err_with_metadata(content: impl Into<String>, metadata: serde_json::Value) -> Self {
        Self {
            content: content.into(),
            success: false,
            metadata,
            attachments: Vec::new(),
        }
    }

    pub fn err_with_blocker(
        content: impl Into<String>,
        source: openo1_protocol::BlockerSource,
    ) -> Self {
        let msg = content.into();
        let tag = format!("[blocker_source={}]", source.as_str());
        let formatted = if msg.starts_with(&tag) {
            msg
        } else {
            format!("{tag} {msg}")
        };
        Self {
            content: formatted,
            success: false,
            metadata: serde_json::json!({ "blocker_source": source.as_str() }),
            attachments: Vec::new(),
        }
    }

    pub fn with_attachment(mut self, item: ContentItem) -> Self {
        self.attachments.push(item);
        self
    }
}
