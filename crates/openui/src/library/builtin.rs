use serde_json::json;

use crate::library::{ComponentDef, LibrarySpec, PropDef, PropType};

pub const BUILTIN_LIBRARY_ID: &str = "openo1-core";
pub const BUILTIN_LIBRARY_VERSION: &str = "1.0.0";

fn comp(name: &str, category: &str, description: &str, props: Vec<PropDef>) -> ComponentDef {
    ComponentDef {
        name: name.into(),
        category: category.into(),
        description: description.into(),
        props,
        inline_reserved: false,
    }
}

fn opt_str(name: &str) -> PropDef {
    PropDef::opt(name, PropType::String)
}

fn req_str(name: &str) -> PropDef {
    PropDef::req(name, PropType::String)
}

fn children() -> PropDef {
    PropDef::opt("children", PropType::Array { item: Box::new(PropType::Component { allowed: vec![] }) })
}

/// Built-in OpenO1 component library mapping to `rune-kit` + lightweight custom
/// Rune native components, including the `openo1-math` extension pack.
pub fn builtin_library() -> LibrarySpec {
    let mut components = vec![
        // Layout & Containers
        comp("Stack", "layout", "Vertical or horizontal flex container.", vec![
            PropDef::opt("direction", PropType::Enum { values: vec!["vertical".into(), "horizontal".into()] }).with_default(json!("vertical")),
            PropDef::opt("gap", PropType::Number).with_default(json!(12)),
            PropDef::opt("align", PropType::Enum { values: vec!["start".into(), "center".into(), "end".into(), "stretch".into()] }),
            children(),
        ]),
        comp("Card", "layout", "Bordered container surface with optional title and subtitle.", vec![
            opt_str("title"),
            opt_str("subtitle"),
            children(),
        ]),
        comp("Accordion", "layout", "Expandable section list.", vec![
            PropDef::req("items", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("Collapsible", "layout", "Single collapsible disclosure.", vec![
            req_str("title"),
            PropDef::opt("open", PropType::Boolean).with_default(json!(false)),
            children(),
        ]),
        comp("Callout", "layout", "Highlighted info/warning/error/success note.", vec![
            req_str("message"),
            PropDef::opt("tone", PropType::Enum { values: vec!["info".into(), "success".into(), "warning".into(), "error".into()] }).with_default(json!("info")),
            opt_str("title"),
        ]),
        comp("Divider", "layout", "Horizontal separator.", vec![]),
        comp("TabStrip", "layout", "Tabbed view switcher bound to state.", vec![
            PropDef::req("tabs", PropType::Array { item: Box::new(PropType::Object) }),
            PropDef::opt("value", PropType::String),
            PropDef::opt("onChange", PropType::Action),
        ]),
        // Display & Data
        comp("Heading", "display", "Section heading.", vec![
            req_str("text"),
            PropDef::opt("level", PropType::Number).with_default(json!(2)),
        ]),
        comp("Text", "display", "Plain or muted paragraph text.", vec![
            req_str("text"),
            PropDef::opt("tone", PropType::Enum { values: vec!["default".into(), "muted".into(), "accent".into(), "error".into()] }),
        ]),
        comp("Badge", "display", "Compact status pill.", vec![
            req_str("label"),
            PropDef::opt("tone", PropType::Enum { values: vec!["neutral".into(), "accent".into(), "success".into(), "warning".into(), "error".into()] }),
        ]),
        comp("Markdown", "display", "Rendered Markdown block.", vec![req_str("content")]),
        comp("CodeView", "display", "Read-only syntax block.", vec![
            req_str("code"),
            opt_str("language"),
        ]),
        comp("DescriptionList", "display", "Key-value definition list.", vec![
            PropDef::req("items", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("List", "display", "Vertical list container.", vec![
            PropDef::req("items", PropType::Array { item: Box::new(PropType::Any) }),
        ]),
        comp("ListRow", "display", "Single list row.", vec![
            req_str("title"),
            opt_str("subtitle"),
            opt_str("meta"),
        ]),
        comp("Table", "display", "Sortable data table. Columns use {key, label}. Each row maps column keys to values. Use numbers for numeric columns.", vec![
            PropDef::req("columns", PropType::Array { item: Box::new(PropType::Object) }),
            PropDef::req("rows", PropType::Array { item: Box::new(PropType::Object) }),
            opt_str("title"),
        ]),
        comp("Steps", "display", "Vertical progression timeline.", vec![
            PropDef::req("items", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("Metric", "display", "Key KPI readout with optional rolling number.", vec![
            req_str("label"),
            PropDef::req("value", PropType::Union { options: vec![PropType::Number, PropType::String] }),
            opt_str("delta"),
        ]),
        comp("AssetImage", "display", "Read-only artifact image referenced by artifact_id.", vec![
            req_str("artifact_id"),
            opt_str("alt"),
            opt_str("caption"),
            PropDef::opt("fit", PropType::Enum { values: vec!["contain".into(), "cover".into()] }),
        ]),
        comp("ImageGallery", "display", "Grid/carousel of AssetImage artifacts.", vec![
            PropDef::req("images", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        // Feedback
        comp("Progress", "feedback", "Determinate progress bar (0..100).", vec![
            PropDef::req("value", PropType::Number),
            opt_str("label"),
        ]),
        comp("ProgressCircle", "feedback", "Compact circular progress indicator.", vec![
            PropDef::req("value", PropType::Number),
            opt_str("label"),
        ]),
        comp("Skeleton", "feedback", "Loading placeholder block.", vec![
            PropDef::opt("height", PropType::Number).with_default(json!(20)),
        ]),
        comp("Spinner", "feedback", "Indeterminate loading indicator.", vec![
            opt_str("label"),
        ]),
        // Controls & Forms
        comp("Button", "control", "Action button.", vec![
            req_str("label"),
            PropDef::opt("onClick", PropType::Action),
            PropDef::opt("tone", PropType::Enum { values: vec!["primary".into(), "secondary".into(), "danger".into(), "ghost".into()] }),
            PropDef::opt("disabled", PropType::Boolean).with_default(json!(false)),
        ]),
        comp("Link", "control", "Safe http/https external link.", vec![
            req_str("label"),
            req_str("url"),
        ]),
        comp("CopyButton", "control", "Copies text to clipboard.", vec![
            req_str("text"),
            opt_str("label"),
        ]),
        comp("Form", "form", "Validated form container.", vec![
            opt_str("title"),
            children(),
            PropDef::opt("onSubmit", PropType::Action),
            opt_str("submitLabel"),
        ]),
        comp("FormControl", "form", "Labeled field wrapper with 9 OpenUI validation rules.", vec![
            req_str("label"),
            opt_str("name"),
            PropDef::opt("rules", PropType::Object),
            PropDef::opt("value", PropType::Any),
            PropDef::opt("error", PropType::String),
            children(),
        ]),
        comp("TextInput", "form", "Single-line text input.", vec![
            opt_str("name"),
            opt_str("label"),
            PropDef::opt("value", PropType::String),
            opt_str("placeholder"),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("TextArea", "form", "Multi-line text input.", vec![
            opt_str("name"),
            opt_str("label"),
            PropDef::opt("value", PropType::String),
            opt_str("placeholder"),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("NumberField", "form", "Numeric input field.", vec![
            opt_str("name"),
            opt_str("label"),
            PropDef::opt("value", PropType::Number),
            PropDef::opt("min", PropType::Number),
            PropDef::opt("max", PropType::Number),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("Checkbox", "form", "Boolean checkbox.", vec![
            req_str("label"),
            PropDef::opt("checked", PropType::Boolean).with_default(json!(false)),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("Switch", "form", "Toggle switch.", vec![
            req_str("label"),
            PropDef::opt("checked", PropType::Boolean).with_default(json!(false)),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("RadioGroup", "form", "Single-choice radio options.", vec![
            PropDef::req("options", PropType::Array { item: Box::new(PropType::Any) }),
            opt_str("label"),
            PropDef::opt("value", PropType::String),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("Slider", "form", "Numeric range slider.", vec![
            opt_str("label"),
            PropDef::opt("value", PropType::Number).with_default(json!(0)),
            PropDef::opt("min", PropType::Number).with_default(json!(0)),
            PropDef::opt("max", PropType::Number).with_default(json!(100)),
            PropDef::opt("step", PropType::Number).with_default(json!(1)),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("SegmentedControl", "form", "Inline capsule choice switcher.", vec![
            PropDef::req("options", PropType::Array { item: Box::new(PropType::Any) }),
            PropDef::opt("value", PropType::String),
            PropDef::opt("onChange", PropType::Action),
        ]),
        comp("Select", "form", "Dropdown selector.", vec![
            PropDef::req("options", PropType::Array { item: Box::new(PropType::Any) }),
            opt_str("label"),
            PropDef::opt("value", PropType::String),
            PropDef::opt("onChange", PropType::Action),
        ]),
        // Charts (native Rune rendering)
        comp("BarChart", "chart", "Bar chart. Rows use {label, value}, or {label, ...numericFields} with series listing the field names in display order. Signed values supported.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
            PropDef::opt("mode", PropType::Enum { values: vec!["vertical".into(), "horizontal".into(), "grouped".into(), "stacked".into()] }),
            PropDef::opt("series", PropType::Array { item: Box::new(PropType::String) }),
        ]),
        comp("LineChart", "chart", "Line chart. Rows use {label, value} or series field names. Use null for gaps.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
            PropDef::opt("series", PropType::Array { item: Box::new(PropType::String) }),
        ]),
        comp("AreaChart", "chart", "Area chart. Rows use {label, value} or series field names. Use null for gaps.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
            PropDef::opt("series", PropType::Array { item: Box::new(PropType::String) }),
        ]),
        comp("PieChart", "chart", "Proportional pie/donut chart.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("ScatterChart", "chart", "2D scatter plot.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("RadarChart", "chart", "Multi-axis radar chart.", vec![
            opt_str("title"),
            PropDef::req("data", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
    ];
    components.extend(math_extension_components());
    LibrarySpec::new(BUILTIN_LIBRARY_ID, BUILTIN_LIBRARY_VERSION, components).with_root("Stack")
}

/// `openo1-math` extension components for proof summaries, verification badges,
/// candidate lists, evidence cards, and goal controls.
pub fn math_extension_components() -> Vec<ComponentDef> {
    vec![
        comp("ProofSummary", "openo1-math", "Structured summary of a mathematical proof or derivation.", vec![
            req_str("title"),
            req_str("statement"),
            PropDef::opt("status", PropType::Enum { values: vec!["draft".into(), "checking".into(), "verified".into(), "failed".into()] }),
            PropDef::opt("steps", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("VerificationBadge", "openo1-math", "Verifier result badge with score basis points.", vec![
            req_str("label"),
            PropDef::req("passed", PropType::Boolean),
            PropDef::opt("score_bps", PropType::Number),
            opt_str("detail"),
        ]),
        comp("CandidateList", "openo1-math", "Ranked proof/solution candidates.", vec![
            opt_str("title"),
            PropDef::req("candidates", PropType::Array { item: Box::new(PropType::Object) }),
        ]),
        comp("EvidenceCard", "openo1-math", "Citation/lemma/computation evidence card.", vec![
            req_str("title"),
            req_str("body"),
            opt_str("source"),
            PropDef::opt("confidence", PropType::Number),
        ]),
        comp("GoalControl", "openo1-math", "Active goal status and read-only steering trigger.", vec![
            req_str("goal"),
            opt_str("status"),
            PropDef::opt("onAction", PropType::Action),
        ]),
    ]
}
