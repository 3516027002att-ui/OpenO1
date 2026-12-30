use std::sync::Arc;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use openo1_protocol::ContentItem;
use openo1_protocol::ImageDetail;
use openo1_protocol::PermissionTier;
use serde::Deserialize;
use serde_json::json;

use crate::browser::BrowserManager;
use crate::browser::BrowserTypeRequest;
use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;
use crate::web::SsrfGuard;

fn parse_fn_args<T: for<'de> Deserialize<'de>>(
    tool: &str,
    payload: &ToolPayload,
) -> Result<T, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(format!(
            "{tool} expects JSON function arguments"
        )));
    };
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse {tool} arguments: {err}"))
    })
}

fn check_browser_read_approval(inv: &ToolInvocation) -> ApprovalRequirement {
    if !inv.context.capability_policy.allow_browser_read {
        return ApprovalRequirement::Forbidden {
            reason: "browser read operations are disabled under current CapabilityPolicy"
                .to_string(),
        };
    }
    ApprovalRequirement::Skip
}

fn check_browser_interact_approval(
    inv: &ToolInvocation,
    key: String,
    summary: String,
) -> ApprovalRequirement {
    let policy = &inv.context.capability_policy;
    if policy.permission_tier == PermissionTier::ReadOnly {
        return ApprovalRequirement::Forbidden {
            reason: "interactive browser actions (click/type) are forbidden in ReadOnly tier"
                .to_string(),
        };
    }
    if policy.allow_browser_interact || policy.permission_tier == PermissionTier::FullAccess {
        return ApprovalRequirement::Skip;
    }
    ApprovalRequirement::NeedsApproval {
        key,
        reason: "Interactive browser action requires approval under Restricted tier".to_string(),
        summary,
    }
}

fn tab_concurrency_domain(inv: &ToolInvocation, tab_id: &str) -> ConcurrencyDomain {
    ConcurrencyDomain::BrowserTab {
        session_id: inv.context.scope_id.clone(),
        tab_id: tab_id.to_string(),
    }
}

// 1. browser_open_tab
pub struct BrowserOpenTabHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserOpenTabHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct OpenTabArgs {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headful: Option<bool>,
}

#[async_trait]
impl ToolHandler for BrowserOpenTabHandler {
    fn name(&self) -> &'static str {
        "browser_open_tab"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_open_tab".to_string(),
            description: "Opens a new isolated browser tab via pure-Rust CDP (headless by default) and optionally navigates to a public URL.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Optional public HTTP/HTTPS URL to open." },
                    "headful": { "type": "boolean", "description": "Launch visible window instead of headless (default false)." }
                },
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _inv: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        tab_concurrency_domain(inv, &format!("open-{}", inv.call_id))
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: OpenTabArgs = parse_fn_args(self.name(), &inv.payload)?;
        if args.headful == Some(true)
            && inv.context.capability_policy.permission_tier == PermissionTier::ReadOnly
        {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "headful browser mode is forbidden under ReadOnly tier".to_string(),
            });
        }
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: OpenTabArgs = parse_fn_args(self.name(), &inv.payload)?;
        let guard = SsrfGuard::from_policy(
            &inv.context.capability_policy,
            inv.context.daemon_loopback_port,
        );
        let info = self
            .manager
            .open_tab(
                &inv.context.scope_id,
                args.url.as_deref(),
                args.headful.unwrap_or(false),
                &guard,
                &inv.context.cancel_token,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!(
                "Opened tab `{}` (session `{}`) at {} — Title: {}",
                info.tab_id, info.session_id, info.url, info.title
            ),
            json!({
                "tab_id": info.tab_id,
                "session_id": info.session_id,
                "url": info.url,
                "title": info.title,
                "headful": info.headful,
            }),
        ))
    }
}

// 2. browser_navigate
pub struct BrowserNavigateHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserNavigateHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct NavigateArgs {
    tab_id: String,
    url: String,
}

#[async_trait]
impl ToolHandler for BrowserNavigateHandler {
    fn name(&self) -> &'static str {
        "browser_navigate"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_navigate".to_string(),
            description:
                "Navigates an open browser tab to a public HTTP/HTTPS URL with SSRF protection."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string", "description": "Browser tab identifier from browser_open_tab." },
                    "url": { "type": "string", "description": "Target public HTTP/HTTPS URL." }
                },
                "required": ["tab_id", "url"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<NavigateArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: NavigateArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: NavigateArgs = parse_fn_args(self.name(), &inv.payload)?;
        let guard = SsrfGuard::from_policy(
            &inv.context.capability_policy,
            inv.context.daemon_loopback_port,
        );
        let (final_url, title) = self
            .manager
            .navigate(&args.tab_id, &args.url, &guard, &inv.context.cancel_token)
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Navigated `{}` to {final_url}\nTitle: {title}", args.tab_id),
            json!({
                "tab_id": args.tab_id,
                "final_url": final_url,
                "title": title,
                "citation_kind": "web_citation",
            }),
        ))
    }
}

// 3. browser_dom_snapshot
pub struct BrowserDomSnapshotHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserDomSnapshotHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct DomSnapshotArgs {
    tab_id: String,
    #[serde(default)]
    max_elements: Option<usize>,
    #[serde(default)]
    max_text_chars: Option<usize>,
}

#[async_trait]
impl ToolHandler for BrowserDomSnapshotHandler {
    fn name(&self) -> &'static str {
        "browser_dom_snapshot"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_dom_snapshot".to_string(),
            description: "Captures a compact numbered accessibility/DOM snapshot with clickable `ref_id` handles (e.g. `e1`, `e2`) and readable page text.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "max_elements": { "type": "integer", "minimum": 10, "maximum": 300 },
                    "max_text_chars": { "type": "integer", "minimum": 500, "maximum": 30000 }
                },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _inv: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<DomSnapshotArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: DomSnapshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DomSnapshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        let snap = self
            .manager
            .dom_snapshot(
                &args.tab_id,
                args.max_elements.unwrap_or(120),
                args.max_text_chars.unwrap_or(6000),
                &inv.context.cancel_token,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        let mut out = format!(
            "URL: {}\nTitle: {}\n\nInteractive Elements:\n",
            snap.url, snap.title
        );
        for el in &snap.elements {
            let mut line = format!(
                "[{}] <{} role={}> \"{}\" (x={},y={})",
                el.ref_id, el.tag, el.role, el.name, el.x, el.y
            );
            if !el.value.is_empty() {
                line.push_str(&format!(" value=\"{}\"", el.value));
            }
            if !el.href.is_empty() {
                line.push_str(&format!(" href={}", el.href));
            }
            if el.disabled {
                line.push_str(" [disabled]");
            }
            out.push_str(&line);
            out.push('\n');
        }
        if !snap.text_preview.is_empty() {
            out.push_str("\nPage Text:\n");
            out.push_str(&snap.text_preview);
        }

        Ok(ToolResult::ok_with_metadata(
            out,
            json!({
                "tab_id": args.tab_id,
                "url": snap.url,
                "title": snap.title,
                "element_count": snap.elements.len(),
                "citation_kind": "web_citation",
            }),
        ))
    }
}

// 4. browser_screenshot
pub struct BrowserScreenshotHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserScreenshotHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct ScreenshotArgs {
    tab_id: String,
    #[serde(default)]
    full_page: Option<bool>,
}

#[async_trait]
impl ToolHandler for BrowserScreenshotHandler {
    fn name(&self) -> &'static str {
        "browser_screenshot"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_screenshot".to_string(),
            description: "Captures a PNG screenshot of a browser tab, stores it as an ImageArtifact, and attaches it for visual inspection.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "full_page": { "type": "boolean", "description": "Capture full scrollable page (default false)." }
                },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _inv: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<ScreenshotArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: ScreenshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ScreenshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        let shot = self
            .manager
            .screenshot(
                &args.tab_id,
                args.full_page.unwrap_or(false),
                &inv.context.cancel_token,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        let artifact = inv
            .context
            .persist_binary_artifact(
                &shot.png_bytes,
                "image/png",
                Some("browser_screenshot.png"),
                shot.width,
                shot.height,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        let image_item = ContentItem::image_artifact(
            artifact.artifact_id.clone(),
            artifact.mime_type.clone(),
            artifact.width,
            artifact.height,
            Some(ImageDetail::Auto),
        );

        Ok(ToolResult::ok_with_attachments(
            format!(
                "Captured browser screenshot `{}` ({} bytes) for {} — {}",
                artifact.artifact_id, artifact.byte_len, shot.url, shot.title
            ),
            json!({
                "tab_id": args.tab_id,
                "url": shot.url,
                "title": shot.title,
                "artifact_id": artifact.artifact_id,
                "mime_type": artifact.mime_type,
                "sha256": artifact.sha256,
                "width": artifact.width,
                "height": artifact.height,
                "evidence_kind": "visual_observation",
            }),
            vec![image_item],
        ))
    }
}

// 5. browser_click
pub struct BrowserClickHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserClickHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct ClickArgs {
    tab_id: String,
    #[serde(default)]
    ref_id: Option<String>,
    #[serde(default)]
    selector: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
}

#[async_trait]
impl ToolHandler for BrowserClickHandler {
    fn name(&self) -> &'static str {
        "browser_click"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_click".to_string(),
            description: "Clicks an element in a browser tab by `ref_id` (from browser_dom_snapshot), CSS `selector`, or `(x, y)` coordinates.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "ref_id": { "type": "string" },
                    "selector": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" }
                },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<ClickArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: ClickArgs = parse_fn_args(self.name(), &inv.payload)?;
        let target = args
            .ref_id
            .as_deref()
            .or(args.selector.as_deref())
            .unwrap_or("coords");
        Ok(check_browser_interact_approval(
            inv,
            format!("browser_click:{}:{target}", args.tab_id),
            format!("browser_click tab={} target={target}", args.tab_id),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ClickArgs = parse_fn_args(self.name(), &inv.payload)?;
        let coords = match (args.x, args.y) {
            (Some(x), Some(y)) => Some((x, y)),
            _ => None,
        };
        let guard = SsrfGuard::from_policy(
            &inv.context.capability_policy,
            inv.context.daemon_loopback_port,
        );
        let (cx, cy, final_url) = self
            .manager
            .click(
                &args.tab_id,
                args.ref_id.as_deref(),
                args.selector.as_deref(),
                coords,
                &guard,
                &inv.context.cancel_token,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!(
                "Clicked ({cx:.0}, {cy:.0}) on tab `{}` (url: {final_url})",
                args.tab_id
            ),
            json!({
                "tab_id": args.tab_id,
                "x": cx,
                "y": cy,
                "url": final_url,
            }),
        ))
    }
}

// 6. browser_type
pub struct BrowserTypeHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserTypeHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct TypeArgs {
    tab_id: String,
    text: String,
    #[serde(default)]
    ref_id: Option<String>,
    #[serde(default)]
    selector: Option<String>,
    #[serde(default)]
    clear: Option<bool>,
    #[serde(default)]
    press_enter: Option<bool>,
}

#[async_trait]
impl ToolHandler for BrowserTypeHandler {
    fn name(&self) -> &'static str {
        "browser_type"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_type".to_string(),
            description: "Focuses an element by `ref_id` or CSS `selector` (or active focus) and types text into it.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "text": { "type": "string" },
                    "ref_id": { "type": "string" },
                    "selector": { "type": "string" },
                    "clear": { "type": "boolean" },
                    "press_enter": { "type": "boolean" }
                },
                "required": ["tab_id", "text"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<TypeArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: TypeArgs = parse_fn_args(self.name(), &inv.payload)?;
        let target = args
            .ref_id
            .as_deref()
            .or(args.selector.as_deref())
            .unwrap_or("activeElement");
        Ok(check_browser_interact_approval(
            inv,
            format!("browser_type:{}:{target}", args.tab_id),
            format!(
                "browser_type tab={} target={target} ({} chars)",
                args.tab_id,
                args.text.chars().count()
            ),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: TypeArgs = parse_fn_args(self.name(), &inv.payload)?;
        let guard = SsrfGuard::from_policy(
            &inv.context.capability_policy,
            inv.context.daemon_loopback_port,
        );
        self.manager
            .type_text(
                &args.tab_id,
                BrowserTypeRequest {
                    ref_id: args.ref_id.as_deref(),
                    selector: args.selector.as_deref(),
                    text: &args.text,
                    clear: args.clear.unwrap_or(false),
                    press_enter: args.press_enter.unwrap_or(false),
                },
                &guard,
                &inv.context.cancel_token,
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!(
                "Typed {} chars into tab `{}`",
                args.text.chars().count(),
                args.tab_id
            ),
            json!({
                "tab_id": args.tab_id,
                "chars": args.text.chars().count(),
                "press_enter": args.press_enter.unwrap_or(false),
            }),
        ))
    }
}

// 7. browser_scroll
pub struct BrowserScrollHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserScrollHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct ScrollArgs {
    tab_id: String,
    #[serde(default)]
    delta_x: Option<f64>,
    #[serde(default)]
    delta_y: Option<f64>,
    #[serde(default)]
    direction: Option<String>,
}

#[async_trait]
impl ToolHandler for BrowserScrollHandler {
    fn name(&self) -> &'static str {
        "browser_scroll"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_scroll".to_string(),
            description: "Scrolls an open browser tab by pixel deltas or direction (`up`, `down`, `left`, `right`).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "delta_x": { "type": "number" },
                    "delta_y": { "type": "number" },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] }
                },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<ScrollArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: ScrollArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ScrollArgs = parse_fn_args(self.name(), &inv.payload)?;
        let (dx, dy) = match args.direction.as_deref() {
            Some("up") => (0.0, -600.0),
            Some("down") => (0.0, 600.0),
            Some("left") => (-600.0, 0.0),
            Some("right") => (600.0, 0.0),
            _ => (args.delta_x.unwrap_or(0.0), args.delta_y.unwrap_or(600.0)),
        };
        let (sx, sy) = self
            .manager
            .scroll(&args.tab_id, dx, dy, &inv.context.cancel_token)
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Scrolled tab `{}` to ({sx:.0}, {sy:.0})", args.tab_id),
            json!({ "tab_id": args.tab_id, "scroll_x": sx, "scroll_y": sy }),
        ))
    }
}

// 8. browser_close_tab
pub struct BrowserCloseTabHandler {
    manager: Arc<BrowserManager>,
}

impl BrowserCloseTabHandler {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize)]
struct CloseTabArgs {
    tab_id: String,
}

#[async_trait]
impl ToolHandler for BrowserCloseTabHandler {
    fn name(&self) -> &'static str {
        "browser_close_tab"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Browser)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "browser_close_tab".to_string(),
            description:
                "Closes an open browser tab and disposes its browser process when no tabs remain."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" }
                },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn concurrency_domain(&self, inv: &ToolInvocation) -> ConcurrencyDomain {
        let tid = parse_fn_args::<CloseTabArgs>(self.name(), &inv.payload)
            .map(|a| a.tab_id)
            .unwrap_or_else(|_| "unknown".to_string());
        tab_concurrency_domain(inv, &tid)
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: CloseTabArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_browser_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: CloseTabArgs = parse_fn_args(self.name(), &inv.payload)?;
        let closed = self
            .manager
            .close_tab(&args.tab_id, &inv.context.cancel_token)
            .await
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            if closed {
                format!("Closed browser tab `{}`", args.tab_id)
            } else {
                format!("Browser tab `{}` was already closed", args.tab_id)
            },
            json!({ "tab_id": args.tab_id, "closed": closed }),
        ))
    }
}
