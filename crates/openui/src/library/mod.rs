pub mod builtin;
pub mod prompt;

use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::OpenUiError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PropType {
    String,
    Number,
    Boolean,
    Array { item: Box<PropType> },
    Object,
    Any,
    Component { allowed: Vec<String> },
    Action,
    Query,
    Enum { values: Vec<String> },
    Union { options: Vec<PropType> },
}

impl PropType {
    pub fn signature(&self) -> String {
        match self {
            Self::String => "string".into(),
            Self::Number => "number".into(),
            Self::Boolean => "boolean".into(),
            Self::Array { item } => format!("{}[]", item.signature()),
            Self::Object => "object".into(),
            Self::Any => "any".into(),
            Self::Component { allowed } if allowed.is_empty() => "Component".into(),
            Self::Component { allowed } => allowed.join(" | "),
            Self::Action => "Action".into(),
            Self::Query => "Query".into(),
            Self::Enum { values } => values
                .iter()
                .map(|v| format!("\"{v}\""))
                .collect::<Vec<_>>()
                .join(" | "),
            Self::Union { options } => options
                .iter()
                .map(Self::signature)
                .collect::<Vec<_>>()
                .join(" | "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropDef {
    pub name: String,
    pub ty: PropType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

impl PropDef {
    pub fn req(name: &str, ty: PropType) -> Self {
        Self {
            name: name.into(),
            ty,
            required: true,
            nullable: false,
            default: None,
            description: String::new(),
        }
    }

    pub fn opt(name: &str, ty: PropType) -> Self {
        Self {
            name: name.into(),
            ty,
            required: false,
            nullable: true,
            default: None,
            description: String::new(),
        }
    }

    pub fn with_default(mut self, val: JsonValue) -> Self {
        self.default = Some(val);
        self
    }

    pub fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    pub fn desc(mut self, d: &str) -> Self {
        self.description = d.into();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentDef {
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub props: Vec<PropDef>,
    /// True if this component can only be used inside a top-level statement (never inline-reserved).
    #[serde(default)]
    pub inline_reserved: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibrarySpec {
    pub id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub components: Vec<ComponentDef>,
    #[serde(skip)]
    by_name: HashMap<String, usize>,
}

impl LibrarySpec {
    pub fn new(id: impl Into<String>, version: impl Into<String>, components: Vec<ComponentDef>) -> Self {
        let mut by_name = HashMap::with_capacity(components.len());
        for (idx, comp) in components.iter().enumerate() {
            by_name.insert(comp.name.clone(), idx);
        }
        Self {
            id: id.into(),
            version: version.into(),
            root: None,
            components,
            by_name,
        }
    }

    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        self.root = Some(root.into());
        self
    }

    pub fn rebuild_index(&mut self) {
        self.by_name.clear();
        for (idx, comp) in self.components.iter().enumerate() {
            self.by_name.insert(comp.name.clone(), idx);
        }
    }

    pub fn get(&self, name: &str) -> Option<&ComponentDef> {
        if self.by_name.is_empty() && !self.components.is_empty() {
            return self.components.iter().find(|c| c.name == name);
        }
        self.by_name.get(name).map(|&idx| &self.components[idx])
    }

    /// Returns a new `LibrarySpec` extending `self` with `extra` components.
    /// Existing components are preserved in exact order; `validate_lib` enforces
    /// backwards compatibility when overriding a component definition.
    pub fn extend(
        &self,
        new_id: impl Into<String>,
        new_version: impl Into<String>,
        extra: Vec<ComponentDef>,
    ) -> Result<Self, OpenUiError> {
        let mut components = self.components.clone();
        let mut by_name = self.by_name.clone();
        if by_name.is_empty() && !components.is_empty() {
            for (i, c) in components.iter().enumerate() {
                by_name.insert(c.name.clone(), i);
            }
        }
        for comp in extra {
            if let Some(&idx) = by_name.get(&comp.name) {
                validate_component_evolution(&components[idx], &comp)?;
                components[idx] = comp;
            } else {
                let idx = components.len();
                by_name.insert(comp.name.clone(), idx);
                components.push(comp);
            }
        }
        let next = Self {
            id: new_id.into(),
            version: new_version.into(),
            root: self.root.clone(),
            components,
            by_name,
        };
        validate_lib(self, &next)?;
        Ok(next)
    }
}

/// Validates backwards-compatible library evolution:
/// - Existing components cannot be removed.
/// - Existing props cannot be removed or reordered.
/// - Newly appended props can only be `required` if they declare a `default`.
pub fn validate_lib(base: &LibrarySpec, next: &LibrarySpec) -> Result<(), OpenUiError> {
    for old_comp in &base.components {
        let new_comp = next.get(&old_comp.name).ok_or_else(|| {
            OpenUiError::Library(format!("component '{}' cannot be removed", old_comp.name))
        })?;
        validate_component_evolution(old_comp, new_comp)?;
    }
    Ok(())
}

fn validate_component_evolution(old_c: &ComponentDef, new_c: &ComponentDef) -> Result<(), OpenUiError> {
    if new_c.props.len() < old_c.props.len() {
        return Err(OpenUiError::Library(format!(
            "component '{}' removed props ({} -> {})",
            old_c.name,
            old_c.props.len(),
            new_c.props.len()
        )));
    }
    for (idx, old_p) in old_c.props.iter().enumerate() {
        let new_p = &new_c.props[idx];
        if new_p.name != old_p.name {
            return Err(OpenUiError::Library(format!(
                "component '{}' prop at position {idx} reordered/renamed ('{}' -> '{}')",
                old_c.name, old_p.name, new_p.name
            )));
        }
    }
    for added in &new_c.props[old_c.props.len()..] {
        if added.required && added.default.is_none() {
            return Err(OpenUiError::Library(format!(
                "component '{}' newly appended required prop '{}' must specify a default",
                new_c.name, added.name
            )));
        }
    }
    Ok(())
}
