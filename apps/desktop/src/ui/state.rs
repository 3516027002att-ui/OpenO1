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
    AuthMode, MemoryLayer, ModelProviderKind, ModelProviderView, OutputTokenField, PermissionTier,
    ReasoningEffort, ReasoningReplayMode, StoredProviderDialect, TemperaturePolicy,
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
        super::annotations::park(&mut self.app.works.injections.active.annotations, &mut self.ui.inject_notes);
        let text = self.app.works.injections.switch(
            self.app.nav.work_project().as_deref(),
            self.app.nav.work_parent(self.app.chat.chat_id.as_deref()),
            self.app.works.selected.as_deref(),
            std::mem::take(&mut self.ui.inject_message.text),
        );
        self.ui.inject_message = TextEdit::new(text);
        super::annotations::restore(&self.app.works.injections.active.annotations, &mut self.ui.inject_notes);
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyRemoval {
    #[default]
    Keep,
    Confirm,
    Clear,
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
    pub key_removal: KeyRemoval,
    pub drop_headers_for: Option<String>,
    pub search_post: bool,
    pub query_param: TextEdit,
    pub results_field: TextEdit,
    pub kind: ModelProviderKind,
    pub dialect: StoredProviderDialect,
    pub auth_mode: AuthMode,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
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
            key_removal: KeyRemoval::Keep,
            drop_headers_for: None,
            search_post: false,
            query_param: TextEdit::new("q"),
            results_field: TextEdit::new("results"),
            kind: ModelProviderKind::Llm,
            dialect: StoredProviderDialect::OpenAiCompatible,
            auth_mode: AuthMode::Bearer,
            supports_vision: false,
            supports_reasoning: true,
            enabled: true,
        }
    }
}

/// Editable per-model override row inside `models_view`.
/// `override_api_key` is write-only and cleared on save/cancel/switch.
pub struct ModelProfileForm {
    pub provider_id: String,
    pub model_id: String,
    pub original_base_url: Option<String>,
    pub had_override_api_key: bool,
    pub had_non_empty_headers: bool,
    pub override_base_url: TextEdit,
    pub override_api_key: TextEdit,
    pub override_extra_headers: TextEdit,
    pub original_headers_text: String,
    pub key_removal: KeyRemoval,
    pub clear_headers_override: bool,
    pub inherit_headers_override: bool,
    pub auth_mode: Option<AuthMode>,
    pub dialect_override: Option<openo1_protocol::ProviderDialect>,
    pub reasoning_replay_mode: ReasoningReplayMode,
    pub temperature_policy: TemperaturePolicy,
    pub output_token_field: OutputTokenField,
    pub supports_vision: Option<bool>,
    pub supports_documents: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub supports_tool_role_images: Option<bool>,
    pub enabled: bool,
}

impl ModelProfileForm {
    pub fn from_existing(
        provider_id: String,
        model_id: String,
        existing: Option<&crate::api::dto::ModelProfileView>,
    ) -> Self {
        let had_non_empty_headers = existing
            .and_then(|p| p.override_extra_headers.as_ref())
            .is_some_and(|m| !m.is_empty());
        let headers_text = existing
            .and_then(|p| p.override_extra_headers.as_ref())
            .map(|m| {
                m.iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        Self {
            provider_id,
            model_id,
            original_base_url: existing.and_then(|p| p.override_base_url.clone()),
            had_override_api_key: existing.is_some_and(|p| p.has_override_api_key),
            had_non_empty_headers,
            override_base_url: TextEdit::new(
                existing
                    .and_then(|p| p.override_base_url.clone())
                    .unwrap_or_default(),
            ),
            override_api_key: TextEdit::new(""),
            override_extra_headers: TextEdit::new(&headers_text),
            original_headers_text: headers_text,
            key_removal: KeyRemoval::Keep,
            clear_headers_override: false,
            inherit_headers_override: existing
                .is_some_and(|p| p.override_extra_headers.is_none()),
            auth_mode: existing.and_then(|p| p.auth_mode),
            dialect_override: existing.and_then(|p| p.dialect_override),
            reasoning_replay_mode: existing
                .map(|p| p.reasoning_replay_mode)
                .unwrap_or_default(),
            temperature_policy: existing.map(|p| p.temperature_policy).unwrap_or_default(),
            output_token_field: existing.map(|p| p.output_token_field).unwrap_or_default(),
            supports_vision: existing.and_then(|p| p.supports_vision),
            supports_documents: existing.and_then(|p| p.supports_documents),
            supports_reasoning: existing.and_then(|p| p.supports_reasoning),
            supports_tool_role_images: existing.and_then(|p| p.supports_tool_role_images),
            enabled: existing.is_none_or(|p| p.enabled),
        }
    }
}

/// Pending text selection waiting for explicit user confirmation before entering
/// the composer annotation queue (prevents normal Ctrl+C selection from polluting).
#[derive(Debug, Clone)]
pub struct PendingQuote {
    pub daemon: u64,
    pub node_id: String,
    pub quote: String,
    pub start_offset: Option<u32>,
    pub end_offset: Option<u32>,
    pub backward: bool,
    pub screen: crate::app::Screen,
    pub generation: u64,
    pub work: Option<String>,
}

/// Lazy-fetched archive payload for OpenAI-imported historical reasoning blobs.
#[derive(Debug, Clone)]
pub enum ImportedArchiveState {
    Loading,
    Loaded(String),
    Error(String),
}

pub struct UiState {
    // Retained by Rune across patches, including callbacks from newly loaded code.
    pub(crate) handle: Option<rune::AppHandle<super::Root>>,
    #[cfg(windows)]
    pub(crate) tray: Option<crate::tray::DesktopTray>,
    #[cfg(windows)]
    pub(crate) service_busy: bool,
    pub(super) display_writer: Option<rune::task::Queue<super::adapter::display::Write>>,
    pub(super) max_agents_writer: Option<rune::task::Queue<super::settings_view::MaxAgentsJob>>,
    pub(super) storage_policy_writer:
        Option<rune::task::Queue<super::settings_view::StoragePolicyJob>>,
    pub settings: crate::ui::settings_view::SettingsUi,
    pub workspace: crate::ui::workdesk::WorkUi,
    pub(super) questions: super::adapter::questions::Queue,
    pub editor: crate::ui::editor::Editor,
    pub(super) inline_files: super::inline_files::Receipts,
    pub first_turn: crate::ui::adapter::FirstTurn,
    pub(crate) typing: crate::ui::adapter::Typing,
    pub shell: crate::ui::shell::ShellUi,
    pub compose: crate::ui::composer::ComposeUi,
    pub(super) slash: Option<super::slash::Menu>,
    // Text buffers (Rune `TextEdit` handles).
    pub composer: TextEdit,
    pub edit_draft: TextEdit,
    pub find: TextEdit,
    pub library_query: TextEdit,
    pub library_rename: TextEdit,
    pub memory_query: TextEdit,
    pub inject_message: TextEdit,
    pub new_project_name: TextEdit,
    pub provider_form: ProviderForm,
    pub provider_form_generation: u64,
    pub model_profile_form: Option<ModelProfileForm>,
    /// Stable annotation ids survive removal or reordering of adjacent quotes.
    pub annotation_notes: HashMap<String, TextEdit>,
    /// Only the active quote and review page, never a second copy of its text.
    pub(super) expanded_quote: Option<(String, usize)>,
    pub launch_quotes: Vec<crate::api::dto::InlineAnnotation>,
    pub launch_notes: HashMap<String, TextEdit>,
    pub inject_notes: HashMap<String, TextEdit>,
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
    pub sidebar_renaming: bool,
    pub sidebar_rename_draft: TextEdit,
    pub sidebar_confirm_delete: Option<String>,
    pub model_manual_id: bool,
    pub chat_windows: std::collections::BTreeMap<String, super::chat_window::ChatWindowState>,
    pub(super) project_editor: super::sidebar::ProjectEditor,
    pub new_project_instructions: TextEdit,
    pub new_project_workspace: TextEdit,
    pub new_project_permission: PermissionTier,

    // Work creation & worker steering.
    pub new_work_title: TextEdit,
    pub new_work_prompt: TextEdit,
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
    pub expanded_persisted_reasoning: HashSet<String>,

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
    pub reading: crate::ui::transcript::Reading,
    pub openui: crate::ui::openui::OpenUiCache,
    pub visible_message_rows: std::ops::Range<usize>,
    /// Last `(turn_generation, whole_second)` rendered for the active chat turn's `思考中 x 秒` label.
    pub live_thinking_tick: Option<(u64, u64)>,
    pub bound_project_id: Option<String>,
    pub bound_chat_id: Option<String>,
    pub bound_work_project_only: bool,
    pub bound_work_project_id: Option<String>,
    pub bound_work_parent_id: Option<String>,

    // Event stream.
    pub stream: Option<StreamHandle>,
    /// Worker lifetimes, including any retired reader still in a blocking read.
    pub stream_readers: Vec<Weak<StreamStop>>,

    // Transient UI flags.
    pub file_drag: bool,
    pub palette_open: bool,
    /// Narrow-window drawer visibility is independent of the docked pane preference.
    pub find_open: bool,
    pub find_match_index: usize,
    pub tree_modal_open: bool,
    pub pending_quote: Option<PendingQuote>,
    pub node_menu_open: Option<String>,
    pub editing_node: Option<String>,
    /// Reject a queued press after closing and reopening the same message.
    pub message_action_id: u64,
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
            handle: None,
            #[cfg(windows)]
            tray: None,
            #[cfg(windows)]
            service_busy: false,
            display_writer: None,
            max_agents_writer: None,
            storage_policy_writer: None,
            settings: Default::default(),
            workspace: Default::default(),
            questions: Default::default(),
            editor: Default::default(),
            inline_files: Default::default(),
            first_turn: Default::default(),
            typing: Default::default(),
            shell: Default::default(),
            compose: Default::default(),
            slash: None,
            composer: TextEdit::new(""),
            edit_draft: TextEdit::new(""),
            find: TextEdit::new(""),
            library_query: TextEdit::new(""),
            library_rename: TextEdit::new(""),
            memory_query: TextEdit::new(""),
            inject_message: TextEdit::new(""),
            new_project_name: TextEdit::new(""),
            provider_form: ProviderForm::default(),
            provider_form_generation: 0,
            model_profile_form: None,
            annotation_notes: HashMap::new(),
            expanded_quote: None,
            launch_quotes: Vec::new(),
            launch_notes: HashMap::new(),
            inject_notes: HashMap::new(),
            binding_role: TextEdit::new("chat"),
            binding_provider: TextEdit::new(""),
            binding_model: TextEdit::new(""),
            binding_effort: None,
            binding_temp_bps: TextEdit::new(""),
            binding_max_tokens: TextEdit::new(""),
            binding_params_explicit: None,
            sidebar_menu_project: None,
            sidebar_menu_chat: None,
            sidebar_renaming: false,
            sidebar_rename_draft: TextEdit::new(""),
            sidebar_confirm_delete: None,
            model_manual_id: false,
            chat_windows: std::collections::BTreeMap::new(),
            project_editor: Default::default(),
            new_project_instructions: TextEdit::new(""),
            new_project_workspace: TextEdit::new(""),
            new_project_permission: PermissionTier::FullAccess,
            new_work_title: TextEdit::new(""),
            new_work_prompt: TextEdit::new(""),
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
            expanded_persisted_reasoning: HashSet::new(),
            images: None,
            previews: HashMap::new(),
            preview_order: VecDeque::new(),
            preview_wanted: Vec::new(),
            preview_loading: HashSet::new(),
            preview_failures: HashMap::new(),
            reading: Default::default(),
            openui: Default::default(),
            visible_message_rows: 0..0,
            live_thinking_tick: None,
            bound_project_id: None,
            bound_chat_id: None,
            bound_work_project_only: false,
            bound_work_project_id: None,
            bound_work_parent_id: None,
            stream: None,
            stream_readers: Vec::new(),
            file_drag: false,
            palette_open: false,
            find_open: false,
            find_match_index: 0,
            tree_modal_open: false,
            pending_quote: None,
            node_menu_open: None,
            editing_node: None,
            message_action_id: 0,
            reset_ack: None,
            hover_node: None,
        }
    }
}
