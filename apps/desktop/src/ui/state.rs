//! The only state allowed to hold Rune types.
//!
//! Everything here is view plumbing: text buffers, image handles, the SSE
//! receiver and transient UI flags. Domain state stays in `app::AppState`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;

use rune::{Image, ImageCache, TextEdit};

use crate::api::dto::{
    MemoryLayer, ModelProviderKind, ModelProviderView, OrchestrationProfileKind, PermissionTier,
    ReasoningEffort, StoredProviderDialect,
};
use crate::api::event_io::StreamStop;
use crate::api::sse::SseItem;

impl super::Root {
    /// Called after a Work selection or Chat change, including snapshot recovery.
    pub fn bind_injection(&mut self) -> bool {
        if self.app.injection_bound() {
            return false;
        }
        self.ui.inject_message.finish_composition();
        let text = self.app.works.injections.switch(
            self.app.nav.project_id.as_deref(),
            self.app.chat.chat_id.as_deref(),
            self.app.works.selected.as_deref(),
            std::mem::take(&mut self.ui.inject_message.text),
        );
        self.ui.inject_message = TextEdit::new(text);
        true
    }
}

/// Dropping a retired stream or the entire UI releases every kind of reader wait.
pub struct StreamHandle {
    pub rx: Receiver<SseItem>,
    pub stop: Arc<StreamStop>,
    pub wake_pending: Arc<AtomicBool>,
    pub generation: u64,
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
#[test]
fn dropping_stream_releases_a_full_send_and_retires_the_reader() {
    use std::sync::mpsc::{RecvTimeoutError, channel, sync_channel};
    use std::time::Duration;

    let timeout = Duration::from_secs(3);
    let (tx, rx) = sync_channel(1);
    let (wake, observed) = channel();
    let stop = Arc::new(StreamStop::default());
    let weak = Arc::downgrade(&stop);
    let handle = StreamHandle {
        rx,
        stop: Arc::clone(&stop),
        wake_pending: Arc::new(AtomicBool::new(false)),
        generation: 1,
    };
    let worker = std::thread::spawn(move || {
        crate::api::sse::read_stream(
            Box::new(std::io::empty()),
            tx,
            Arc::clone(&stop),
            None,
            None,
            || wake.send(()).unwrap(),
        );
        assert!(stop.is_cancelled());
    });
    // Opened fills the one slot. Disconnected must block until the UI retires it.
    observed.recv_timeout(timeout).unwrap();
    assert_eq!(
        observed.recv_timeout(Duration::from_millis(40)),
        Err(RecvTimeoutError::Timeout)
    );
    drop(handle);
    assert_eq!(observed.recv_timeout(timeout), Err(RecvTimeoutError::Disconnected));
    worker.join().unwrap();
    assert!(weak.upgrade().is_none());
}

/// The public record fixes the edit target and preserves fields not shown in the form.
/// A key is never populated from a response, including its masked hint.
pub struct ProviderForm {
    pub original: Option<ModelProviderView>,
    pub invalidated: bool,
    pub name: TextEdit,
    pub base_url: TextEdit,
    pub models: TextEdit,
    pub default_model: TextEdit,
    pub key: TextEdit,
    pub kind: ModelProviderKind,
    pub dialect: StoredProviderDialect,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub supports_tools: bool,
    pub enabled: bool,
}

impl Default for ProviderForm {
    fn default() -> Self {
        Self {
            original: None,
            invalidated: false,
            name: TextEdit::new(""),
            base_url: TextEdit::new(""),
            models: TextEdit::new(""),
            default_model: TextEdit::new(""),
            key: TextEdit::new(""),
            kind: ModelProviderKind::Llm,
            dialect: StoredProviderDialect::OpenAiCompatible,
            supports_vision: false,
            supports_reasoning: true,
            supports_tools: true,
            enabled: true,
        }
    }
}

/// Pending text selection waiting for explicit user confirmation before entering
/// the composer annotation queue (prevents normal Ctrl+C selection from polluting).
#[derive(Debug, Clone)]
pub struct PendingQuote {
    pub node_id: String,
    pub quote: String,
    pub start_offset: Option<u32>,
    pub end_offset: Option<u32>,
}

/// Lazy-fetched archive payload for OpenAI-imported historical reasoning blobs.
#[derive(Debug, Clone)]
pub enum ImportedArchiveState {
    Loading,
    Loaded(String),
    Error(String),
}

pub struct UiState {
    // Text buffers (Rune `TextEdit` handles).
    pub composer: TextEdit,
    pub edit_draft: TextEdit,
    pub find: TextEdit,
    pub memory_query: TextEdit,
    pub inject_message: TextEdit,
    pub new_project_name: TextEdit,
    pub provider_form: ProviderForm,
    pub provider_form_generation: u64,
    /// Stable annotation ids survive removal or reordering of adjacent quotes.
    pub annotation_notes: HashMap<String, TextEdit>,
    /// Role-binding form fields.
    pub binding_role: TextEdit,
    pub binding_provider: TextEdit,
    pub binding_model: TextEdit,
    pub binding_effort: Option<ReasoningEffort>,
    pub binding_temp_bps: TextEdit,
    pub binding_max_tokens: TextEdit,
    /// When `Some(role)`, the user explicitly opened or modified parameters for
    /// that role, so blank inputs clear the parameter instead of keeping old values.
    pub binding_params_explicit: Option<String>,

    // Sidebar project & chat management.
    pub sidebar_menu_project: Option<String>,
    pub sidebar_menu_chat: Option<String>,
    pub sidebar_rename_draft: TextEdit,
    pub sidebar_confirm_delete: Option<String>,
    pub new_project_options_open: bool,
    pub new_project_workspace: TextEdit,
    pub new_project_permission: PermissionTier,

    // Work creation & worker steering.
    pub new_work_open: bool,
    pub new_work_title: TextEdit,
    pub new_work_prompt: TextEdit,
    pub new_work_tier: OrchestrationProfileKind,
    pub new_work_budget: u64,
    pub new_work_budget_unlimited: bool,
    pub worker_steer_target: Option<String>,
    pub worker_steer_draft: TextEdit,

    // Diff UI state.
    pub collapsed_diff_files: HashSet<String>,
    pub selected_diff_files: HashSet<String>,
    pub expanded_diffs: HashSet<String>,

    // Screenshot options.
    pub screenshot_menu_open: bool,
    pub screenshot_region_x: TextEdit,
    pub screenshot_region_y: TextEdit,
    pub screenshot_region_w: TextEdit,
    pub screenshot_region_h: TextEdit,

    // Memory centre forms.
    pub memory_create_open: bool,
    pub memory_edit_id: Option<String>,
    pub memory_form_layer: MemoryLayer,
    pub memory_form_title: TextEdit,
    pub memory_form_summary: TextEdit,
    pub memory_form_content: TextEdit,
    pub memory_form_tags: TextEdit,
    pub memory_form_source_chat: TextEdit,
    pub memory_form_source_range: TextEdit,
    pub memory_form_locked: bool,
    pub thread_edit_id: Option<String>,
    pub thread_edit_topic: TextEdit,
    pub thread_edit_summary: TextEdit,
    pub thread_merge_target: TextEdit,
    pub dream_edit_open: bool,
    pub dream_idle_enabled: bool,
    pub dream_idle_minutes: TextEdit,
    pub dream_min_turns: TextEdit,
    pub dream_nightly_enabled: bool,
    pub dream_nightly_start: TextEdit,
    pub dream_nightly_end: TextEdit,
    pub dream_daily_budget: TextEdit,
    pub proj_mem_open: bool,
    pub proj_mem_edit_id: Option<String>,
    pub proj_mem_category: TextEdit,
    pub proj_mem_title: TextEdit,
    pub proj_mem_content: TextEdit,
    pub proj_mem_locked: bool,

    // Imported reasoning archive cache (bounded, isolated from live reasoning).
    pub imported_reasoning: HashMap<String, ImportedArchiveState>,
    pub expanded_imported_reasoning: HashSet<String>,

    // Images.
    pub images: Option<Arc<ImageCache>>,
    pub previews: HashMap<String, Image>,
    /// Least-recently-used order for the bounded chat preview handle cache.
    pub preview_order: VecDeque<String>,
    pub preview_wanted: Vec<String>,
    /// Includes downloads and asynchronous Rune decodes, preventing duplicate
    /// requests and bounding in-flight image work.
    pub preview_loading: HashSet<String>,
    pub preview_failures: HashMap<String, PreviewFailure>,
    pub visible_message_rows: std::ops::Range<usize>,
    pub bound_project_id: Option<String>,
    pub bound_chat_id: Option<String>,

    // Event stream.
    pub stream: Option<StreamHandle>,
    /// Worker lifetimes, including any retired reader still in a blocking read.
    pub stream_readers: Vec<Weak<StreamStop>>,

    // Transient UI flags.
    pub file_drag: bool,
    pub palette_open: bool,
    pub shortcuts_open: bool,
    /// Narrow-window drawer visibility is independent of the docked pane preference.
    pub right_drawer_open: bool,
    pub find_open: bool,
    pub find_match_index: usize,
    pub tree_modal_open: bool,
    pub pending_quote: Option<PendingQuote>,
    pub node_menu_open: Option<String>,
    pub revert_cancel_works: bool,
    pub editing_node: Option<String>,
    /// The user has confirmed a manual check; gates the emergency-stop reset.
    pub reset_ack: Option<u64>,
    /// Hovered chat node id (hover actions).
    pub hover_node: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct PreviewFailure {
    pub attempts: u32,
    pub retry_at_ms: Option<u64>,
    pub failed_at_ms: u64,
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

impl UiState {
    pub fn new() -> Self {
        Self {
            composer: TextEdit::new(""),
            edit_draft: TextEdit::new(""),
            find: TextEdit::new(""),
            memory_query: TextEdit::new(""),
            inject_message: TextEdit::new(""),
            new_project_name: TextEdit::new(""),
            provider_form: ProviderForm::default(),
            provider_form_generation: 0,
            annotation_notes: HashMap::new(),
            binding_role: TextEdit::new("chat"),
            binding_provider: TextEdit::new(""),
            binding_model: TextEdit::new(""),
            binding_effort: None,
            binding_temp_bps: TextEdit::new(""),
            binding_max_tokens: TextEdit::new(""),
            binding_params_explicit: None,
            sidebar_menu_project: None,
            sidebar_menu_chat: None,
            sidebar_rename_draft: TextEdit::new(""),
            sidebar_confirm_delete: None,
            new_project_options_open: false,
            new_project_workspace: TextEdit::new(""),
            new_project_permission: PermissionTier::Restricted,
            new_work_open: false,
            new_work_title: TextEdit::new(""),
            new_work_prompt: TextEdit::new(""),
            new_work_tier: OrchestrationProfileKind::Standard,
            new_work_budget: 200_000,
            new_work_budget_unlimited: false,
            worker_steer_target: None,
            worker_steer_draft: TextEdit::new(""),
            collapsed_diff_files: HashSet::new(),
            selected_diff_files: HashSet::new(),
            expanded_diffs: HashSet::new(),
            screenshot_menu_open: false,
            screenshot_region_x: TextEdit::new("0"),
            screenshot_region_y: TextEdit::new("0"),
            screenshot_region_w: TextEdit::new("800"),
            screenshot_region_h: TextEdit::new("600"),
            memory_create_open: false,
            memory_edit_id: None,
            memory_form_layer: MemoryLayer::LA1,
            memory_form_title: TextEdit::new(""),
            memory_form_summary: TextEdit::new(""),
            memory_form_content: TextEdit::new(""),
            memory_form_tags: TextEdit::new(""),
            memory_form_source_chat: TextEdit::new(""),
            memory_form_source_range: TextEdit::new(""),
            memory_form_locked: false,
            thread_edit_id: None,
            thread_edit_topic: TextEdit::new(""),
            thread_edit_summary: TextEdit::new(""),
            thread_merge_target: TextEdit::new(""),
            dream_edit_open: false,
            dream_idle_enabled: true,
            dream_idle_minutes: TextEdit::new("20"),
            dream_min_turns: TextEdit::new("3"),
            dream_nightly_enabled: false,
            dream_nightly_start: TextEdit::new("2"),
            dream_nightly_end: TextEdit::new("6"),
            dream_daily_budget: TextEdit::new("50000"),
            proj_mem_open: false,
            proj_mem_edit_id: None,
            proj_mem_category: TextEdit::new("architecture"),
            proj_mem_title: TextEdit::new(""),
            proj_mem_content: TextEdit::new(""),
            proj_mem_locked: false,
            imported_reasoning: HashMap::new(),
            expanded_imported_reasoning: HashSet::new(),
            images: None,
            previews: HashMap::new(),
            preview_order: VecDeque::new(),
            preview_wanted: Vec::new(),
            preview_loading: HashSet::new(),
            preview_failures: HashMap::new(),
            visible_message_rows: 0..0,
            bound_project_id: None,
            bound_chat_id: None,
            stream: None,
            stream_readers: Vec::new(),
            file_drag: false,
            palette_open: false,
            shortcuts_open: false,
            right_drawer_open: false,
            find_open: false,
            find_match_index: 0,
            tree_modal_open: false,
            pending_quote: None,
            node_menu_open: None,
            revert_cancel_works: false,
            editing_node: None,
            reset_ack: None,
            hover_node: None,
        }
    }
}
