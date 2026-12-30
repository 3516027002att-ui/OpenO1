pub mod apply_patch;
pub mod browser;
pub mod computer_use;
pub mod grep_files;
pub mod list_dir;
pub mod loop_tool;
pub mod math;
pub mod milestone;
pub mod plan;
pub mod read_file;
pub mod shell;
pub mod web;

use crate::registry::ToolRegistry;
use crate::registry::ToolRegistryBuilder;
use crate::spec::ApplyPatchMode;

pub use apply_patch::ApplyPatchHandler;
pub use browser::BrowserClickHandler;
pub use browser::BrowserCloseTabHandler;
pub use browser::BrowserDomSnapshotHandler;
pub use browser::BrowserNavigateHandler;
pub use browser::BrowserOpenTabHandler;
pub use browser::BrowserScreenshotHandler;
pub use browser::BrowserScrollHandler;
pub use browser::BrowserTypeHandler;
pub use computer_use::DesktopClickHandler;
pub use computer_use::DesktopDragHandler;
pub use computer_use::DesktopFocusWindowHandler;
pub use computer_use::DesktopHotkeyHandler;
pub use computer_use::DesktopListWindowsHandler;
pub use computer_use::DesktopScreenshotHandler;
pub use computer_use::DesktopScrollHandler;
pub use computer_use::DesktopTypeHandler;
pub use computer_use::DesktopUiTreeHandler;
pub use grep_files::GrepFilesHandler;
pub use list_dir::ListDirHandler;
pub use loop_tool::LOOP_TOOL_NAME;
pub use loop_tool::LoopAction;
pub use loop_tool::LoopHandler;
pub use loop_tool::ParsedLoopArgs;
pub use loop_tool::parse_loop_args;
pub use math::MathEvalHandler;
pub use milestone::EmitMilestoneHandler;
pub use plan::PlanHandler;
pub use read_file::ReadFileHandler;
pub use shell::ExecCommandHandler;
pub use shell::ShellCommandHandler;
pub use shell::is_known_safe_read_only_command;
pub use web::WebFetchHandler;
pub use web::WebSearchHandler;

/// Backward-compatible default workspace + shell + plan registry builder.
/// Prefer [`crate::CapabilityRegistry`] for full-capable Work/Chat bundles.
pub fn build_default_registry(apply_patch_mode: ApplyPatchMode) -> ToolRegistry {
    ToolRegistryBuilder::new()
        .register(ExecCommandHandler)
        .register(ShellCommandHandler)
        .register(ApplyPatchHandler::new(apply_patch_mode))
        .register(ReadFileHandler)
        .register(ListDirHandler)
        .register(GrepFilesHandler)
        .register(PlanHandler)
        .build()
}
