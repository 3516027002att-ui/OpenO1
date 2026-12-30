use std::sync::Arc;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use openo1_protocol::ContentItem;
use openo1_protocol::ImageDetail;
use openo1_protocol::PermissionTier;
use serde::Deserialize;
use serde_json::json;

use crate::computer_use::DEFAULT_DESKTOP_LEASE_TTL_MS;
use crate::computer_use::DesktopBackend;
use crate::computer_use::DesktopLeaseManager;
use crate::computer_use::DesktopMouseButton;
use crate::computer_use::ScreenRect;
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

fn parse_fn_args<T: for<'de> Deserialize<'de>>(
    tool: &str,
    payload: &ToolPayload,
) -> Result<T, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(format!(
            "{tool} expects JSON function arguments"
        )));
    };
    if arguments.trim().is_empty() {
        return serde_json::from_str("{}").map_err(|err| {
            ToolError::RespondToModel(format!("failed to parse {tool} arguments: {err}"))
        });
    }
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse {tool} arguments: {err}"))
    })
}

fn lease_holder_id(inv: &ToolInvocation) -> String {
    inv.context
        .work_id
        .clone()
        .unwrap_or_else(|| inv.context.scope_id.clone())
}

fn check_desktop_read_approval(inv: &ToolInvocation) -> ApprovalRequirement {
    let policy = &inv.context.capability_policy;
    if !policy.allow_desktop_screen_read && !policy.allow_computer_use {
        return ApprovalRequirement::Forbidden {
            reason: "desktop screen read is disabled under current CapabilityPolicy".to_string(),
        };
    }
    ApprovalRequirement::Skip
}

fn check_desktop_input_approval(
    inv: &ToolInvocation,
    lease_manager: &DesktopLeaseManager,
    action_summary: String,
) -> ApprovalRequirement {
    let policy = &inv.context.capability_policy;
    if !policy.allow_computer_use {
        return ApprovalRequirement::Forbidden {
            reason:
                "desktop Computer-Use input requires explicit `allow_computer_use: true` opt-in"
                    .to_string(),
        };
    }
    if policy.permission_tier == PermissionTier::ReadOnly {
        return ApprovalRequirement::Forbidden {
            reason: "desktop input injection is forbidden in ReadOnly tier".to_string(),
        };
    }
    if lease_manager.is_emergency_stopped() {
        return ApprovalRequirement::Forbidden {
            reason: "desktop Computer-Use is halted by Emergency Stop".to_string(),
        };
    }

    let holder = lease_holder_id(inv);
    if lease_manager.verify_held_by(&holder).is_ok() {
        return ApprovalRequirement::Skip;
    }

    if policy.permission_tier == PermissionTier::FullAccess {
        return ApprovalRequirement::Skip;
    }

    // Under Restricted tier, acquiring the DesktopLease requires explicit user approval.
    lease_manager.mark_call_approved_for_lease_mint(&inv.call_id);
    ApprovalRequirement::NeedsApproval {
        key: format!("desktop_lease:{holder}"),
        reason: "Desktop Computer-Use input requires an approved DesktopLease".to_string(),
        summary: format!("Grant DesktopLease for {holder} ({action_summary})"),
    }
}

fn ensure_active_lease(
    inv: &ToolInvocation,
    lease_manager: &DesktopLeaseManager,
) -> Result<(), ToolError> {
    let holder = lease_holder_id(inv);
    let was_approved_to_mint = lease_manager.consume_call_approved_for_lease_mint(&inv.call_id);
    if lease_manager.verify_held_by(&holder).is_ok() {
        return Ok(());
    }
    let can_mint = inv.context.capability_policy.permission_tier == PermissionTier::FullAccess
        || was_approved_to_mint;
    if !can_mint {
        return Err(ToolError::RespondToModel(
            "DesktopLease expired before execution under Restricted tier; retry to re-approve lease acquisition".to_string(),
        ));
    }
    lease_manager
        .acquire_lease(
            &holder,
            Some(inv.context.scope_id.clone()),
            None,
            DEFAULT_DESKTOP_LEASE_TTL_MS,
            inv.context.cancel_token.clone(),
        )
        .map(|_| ())
        .map_err(ToolError::RespondToModel)
}

// 1. desktop_screenshot
pub struct DesktopScreenshotHandler {
    backend: Arc<dyn DesktopBackend>,
}

impl DesktopScreenshotHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self { backend }
    }
}

#[derive(Deserialize, Default)]
struct DesktopScreenshotArgs {
    #[serde(default)]
    region: Option<ScreenRect>,
    #[serde(default)]
    max_width: Option<u32>,
}

#[async_trait]
impl ToolHandler for DesktopScreenshotHandler {
    fn name(&self) -> &'static str {
        "desktop_screenshot"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_screenshot".to_string(),
            description: "Captures a Windows native BitBlt desktop PNG screenshot, saves it as an ImageArtifact, and attaches it for visual inspection.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "region": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer", "minimum": 1 },
                            "height": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "max_width": {
                        "type": "integer",
                        "minimum": 320,
                        "maximum": 3840,
                        "description": "Optional max image width in pixels (default 1280 for full screen)."
                    }
                },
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

    fn mutation_domain(&self, _inv: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopScreenRead
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: DesktopScreenshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopScreenshotArgs = parse_fn_args(self.name(), &inv.payload)?;
        let backend = Arc::clone(&self.backend);
        let region = args.region;
        let max_width = args.max_width.or_else(|| region.is_none().then_some(1280));

        let capture =
            tokio::task::spawn_blocking(move || backend.capture_screenshot(region, max_width))
                .await
                .map_err(|e| ToolError::Fatal(format!("desktop_screenshot task panicked: {e}")))?
                .map_err(ToolError::RespondToModel)?;

        let artifact = inv
            .context
            .persist_binary_artifact(
                &capture.png_bytes,
                "image/png",
                Some("desktop_screenshot.png"),
                Some(capture.image_width),
                Some(capture.image_height),
            )
            .await
            .map_err(ToolError::RespondToModel)?;

        let attachment = ContentItem::image_artifact(
            artifact.artifact_id.clone(),
            artifact.mime_type.clone(),
            artifact.width,
            artifact.height,
            Some(ImageDetail::Auto),
        );

        Ok(ToolResult::ok_with_attachments(
            format!(
                "Captured desktop screenshot `{}` ({}x{} px, virtual bounds ({}, {}) {}x{}, {} bytes)",
                artifact.artifact_id,
                capture.image_width,
                capture.image_height,
                capture.virtual_x,
                capture.virtual_y,
                capture.virtual_width,
                capture.virtual_height,
                artifact.byte_len
            ),
            json!({
                "artifact_id": artifact.artifact_id,
                "mime_type": artifact.mime_type,
                "sha256": artifact.sha256,
                "image_width": capture.image_width,
                "image_height": capture.image_height,
                "virtual_x": capture.virtual_x,
                "virtual_y": capture.virtual_y,
                "virtual_width": capture.virtual_width,
                "virtual_height": capture.virtual_height,
                "evidence_kind": "visual_observation",
            }),
            vec![attachment],
        ))
    }
}

// 2. desktop_list_windows
pub struct DesktopListWindowsHandler {
    backend: Arc<dyn DesktopBackend>,
}

impl DesktopListWindowsHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for DesktopListWindowsHandler {
    fn name(&self) -> &'static str {
        "desktop_list_windows"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_list_windows".to_string(),
            description: "Lists visible top-level desktop windows with HWND, PID, title, class, bounds, and Anti-Self-Approval protection status.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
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

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopScreenRead
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(check_desktop_read_approval(inv))
    }

    async fn handle(&self, _inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let backend = Arc::clone(&self.backend);
        let windows = tokio::task::spawn_blocking(move || backend.list_windows())
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_list_windows panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        let mut out = format!("Visible Windows ({}):\n", windows.len());
        for w in &windows {
            let fg = if w.is_foreground { " [FOREGROUND]" } else { "" };
            let prot = if w.is_protected { " [PROTECTED]" } else { "" };
            out.push_str(&format!(
                "- hwnd=0x{:x} pid={} \"{}\" ({}) rect=({},{},{}x{}){fg}{prot}\n",
                w.hwnd, w.pid, w.title, w.class_name, w.x, w.y, w.width, w.height
            ));
        }

        Ok(ToolResult::ok_with_metadata(
            out.trim_end().to_string(),
            json!({ "windows": windows }),
        ))
    }
}

// 3. desktop_ui_tree
pub struct DesktopUiTreeHandler {
    backend: Arc<dyn DesktopBackend>,
}

impl DesktopUiTreeHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>) -> Self {
        Self { backend }
    }
}

#[derive(Deserialize, Default)]
struct UiTreeArgs {
    #[serde(default)]
    hwnd: Option<u64>,
    #[serde(default)]
    max_depth: Option<usize>,
    #[serde(default)]
    max_nodes: Option<usize>,
}

#[async_trait]
impl ToolHandler for DesktopUiTreeHandler {
    fn name(&self) -> &'static str {
        "desktop_ui_tree"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_ui_tree".to_string(),
            description: "Inspects the Windows UI Automation control tree (with Win32 child fallback) for the foreground or specified HWND window.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "hwnd": { "type": "integer", "description": "Optional window HWND (defaults to foreground window)." },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 8 },
                    "max_nodes": { "type": "integer", "minimum": 10, "maximum": 250 }
                },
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

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopScreenRead
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _: UiTreeArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_read_approval(inv))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: UiTreeArgs = parse_fn_args(self.name(), &inv.payload)?;
        let backend = Arc::clone(&self.backend);
        let hwnd = args.hwnd;
        let max_depth = args.max_depth.unwrap_or(4);
        let max_nodes = args.max_nodes.unwrap_or(100);

        let snap = tokio::task::spawn_blocking(move || {
            backend.inspect_ui_tree(hwnd, max_depth, max_nodes)
        })
        .await
        .map_err(|e| ToolError::Fatal(format!("desktop_ui_tree panicked: {e}")))?
        .map_err(ToolError::RespondToModel)?;

        let mut out = format!(
            "UI Tree ({}, hwnd=0x{:x}, title=\"{}\", {} nodes):\n",
            snap.source,
            snap.hwnd,
            snap.window_title,
            snap.nodes.len()
        );
        for n in &snap.nodes {
            let indent = "  ".repeat(n.depth.min(6));
            let cx = n.x + n.width / 2;
            let cy = n.y + n.height / 2;
            out.push_str(&format!(
                "{indent}[{}] {} \"{}\" center=({cx},{cy}) size=({}x{}){}\n",
                n.id,
                n.control_type,
                n.name,
                n.width,
                n.height,
                if n.enabled { "" } else { " [disabled]" }
            ));
        }

        Ok(ToolResult::ok_with_metadata(
            out.trim_end().to_string(),
            json!(snap),
        ))
    }
}

// 4. desktop_click
pub struct DesktopClickHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopClickHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopClickArgs {
    x: i32,
    y: i32,
    #[serde(default)]
    button: Option<DesktopMouseButton>,
    #[serde(default)]
    clicks: Option<u8>,
}

#[async_trait]
impl ToolHandler for DesktopClickHandler {
    fn name(&self) -> &'static str {
        "desktop_click"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_click".to_string(),
            description: "Clicks at virtual screen coordinates `(x, y)` using Win32 SendInput (protected by DesktopLease and Anti-Self-Approval guard).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "clicks": { "type": "integer", "minimum": 1, "maximum": 3 }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopClickArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!("desktop_click ({}, {})", args.x, args.y),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopClickArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let button = args.button.unwrap_or(DesktopMouseButton::Left);
        let clicks = args.clicks.unwrap_or(1).clamp(1, 3);
        let (x, y) = (args.x, args.y);

        tokio::task::spawn_blocking(move || backend.click(x, y, button, clicks))
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_click panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Clicked ({x}, {y}) button={button:?} clicks={clicks}"),
            json!({ "x": x, "y": y, "button": button, "clicks": clicks }),
        ))
    }
}

// 5. desktop_drag
pub struct DesktopDragHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopDragHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopDragArgs {
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    #[serde(default)]
    button: Option<DesktopMouseButton>,
    #[serde(default)]
    steps: Option<u8>,
}

#[async_trait]
impl ToolHandler for DesktopDragHandler {
    fn name(&self) -> &'static str {
        "desktop_drag"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_drag".to_string(),
            description: "Drags the mouse cursor smoothly from `(from_x, from_y)` to `(to_x, to_y)` (protected by DesktopLease and Anti-Self-Approval guard).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "from_x": { "type": "integer" },
                    "from_y": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "steps": { "type": "integer", "minimum": 2, "maximum": 30 }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopDragArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!(
                "desktop_drag ({},{})->({},{})",
                args.from_x, args.from_y, args.to_x, args.to_y
            ),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopDragArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let button = args.button.unwrap_or(DesktopMouseButton::Left);
        let steps = args.steps.unwrap_or(10);

        tokio::task::spawn_blocking(move || {
            backend.drag(
                args.from_x,
                args.from_y,
                args.to_x,
                args.to_y,
                button,
                steps,
            )
        })
        .await
        .map_err(|e| ToolError::Fatal(format!("desktop_drag panicked: {e}")))?
        .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!(
                "Dragged from ({}, {}) to ({}, {})",
                args.from_x, args.from_y, args.to_x, args.to_y
            ),
            json!({
                "from_x": args.from_x,
                "from_y": args.from_y,
                "to_x": args.to_x,
                "to_y": args.to_y,
            }),
        ))
    }
}

// 6. desktop_type
pub struct DesktopTypeHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopTypeHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopTypeArgs {
    text: String,
}

#[async_trait]
impl ToolHandler for DesktopTypeHandler {
    fn name(&self) -> &'static str {
        "desktop_type"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_type".to_string(),
            description: "Types Unicode text into the active foreground window (protected by DesktopLease and Anti-Self-Approval guard).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopTypeArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!("desktop_type ({} chars)", args.text.chars().count()),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopTypeArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let text = args.text;
        let char_count = text.chars().count();

        tokio::task::spawn_blocking(move || backend.type_text(&text))
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_type panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Typed {char_count} characters into foreground window"),
            json!({ "chars": char_count }),
        ))
    }
}

// 7. desktop_hotkey
pub struct DesktopHotkeyHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopHotkeyHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopHotkeyArgs {
    keys: Vec<String>,
}

#[async_trait]
impl ToolHandler for DesktopHotkeyHandler {
    fn name(&self) -> &'static str {
        "desktop_hotkey"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_hotkey".to_string(),
            description: "Sends a keyboard shortcut chord (e.g. `[\"ctrl\", \"s\"]`) to the active foreground window.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1
                    }
                },
                "required": ["keys"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopHotkeyArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!("desktop_hotkey [{}]", args.keys.join("+")),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopHotkeyArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let keys = args.keys;
        let label = keys.join("+");

        tokio::task::spawn_blocking(move || backend.hotkey(&keys))
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_hotkey panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Sent hotkey [{label}]"),
            json!({ "hotkey": label }),
        ))
    }
}

// 8. desktop_scroll
pub struct DesktopScrollHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopScrollHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopScrollArgs {
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    delta_x: Option<i32>,
    #[serde(default)]
    delta_y: Option<i32>,
}

#[async_trait]
impl ToolHandler for DesktopScrollHandler {
    fn name(&self) -> &'static str {
        "desktop_scroll"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_scroll".to_string(),
            description: "Scrolls mouse wheel vertically/horizontally (positive `delta_y` scrolls up, negative scrolls down).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "delta_x": { "type": "integer" },
                    "delta_y": { "type": "integer" }
                },
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopScrollArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!(
                "desktop_scroll dx={} dy={}",
                args.delta_x.unwrap_or(0),
                args.delta_y.unwrap_or(0)
            ),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopScrollArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let dx = args.delta_x.unwrap_or(0);
        let dy = args.delta_y.unwrap_or(-3);

        tokio::task::spawn_blocking(move || backend.scroll(args.x, args.y, dx, dy))
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_scroll panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Scrolled desktop (dx={dx}, dy={dy})"),
            json!({ "delta_x": dx, "delta_y": dy }),
        ))
    }
}

// 9. desktop_focus_window
pub struct DesktopFocusWindowHandler {
    backend: Arc<dyn DesktopBackend>,
    lease_manager: Arc<DesktopLeaseManager>,
}

impl DesktopFocusWindowHandler {
    pub fn new(backend: Arc<dyn DesktopBackend>, lease_manager: Arc<DesktopLeaseManager>) -> Self {
        Self {
            backend,
            lease_manager,
        }
    }
}

#[derive(Deserialize)]
struct DesktopFocusWindowArgs {
    hwnd: u64,
}

#[async_trait]
impl ToolHandler for DesktopFocusWindowHandler {
    fn name(&self) -> &'static str {
        "desktop_focus_window"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::ComputerUse)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "desktop_focus_window".to_string(),
            description: "Brings a non-protected top-level window to the foreground by HWND (refuses OpenO1 and UAC windows).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "hwnd": { "type": "integer", "minimum": 1 }
                },
                "required": ["hwnd"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        true
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::DesktopInputExclusive
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let args: DesktopFocusWindowArgs = parse_fn_args(self.name(), &inv.payload)?;
        Ok(check_desktop_input_approval(
            inv,
            &self.lease_manager,
            format!("desktop_focus_window hwnd=0x{:x}", args.hwnd),
        ))
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: DesktopFocusWindowArgs = parse_fn_args(self.name(), &inv.payload)?;
        ensure_active_lease(&inv, &self.lease_manager)?;
        let backend = Arc::clone(&self.backend);
        let hwnd = args.hwnd;

        tokio::task::spawn_blocking(move || backend.focus_window(hwnd))
            .await
            .map_err(|e| ToolError::Fatal(format!("desktop_focus_window panicked: {e}")))?
            .map_err(ToolError::RespondToModel)?;

        Ok(ToolResult::ok_with_metadata(
            format!("Focused window hwnd=0x{hwnd:x}"),
            json!({ "hwnd": hwnd }),
        ))
    }
}
