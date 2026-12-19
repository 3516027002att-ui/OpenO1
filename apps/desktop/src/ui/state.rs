//! The only state allowed to hold Rune types.
//!
//! Everything here is view plumbing: text buffers, image handles, the SSE
//! receiver and transient UI flags. Domain state stays in `app::AppState`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;

use rune::{Image, ImageCache, TextEdit};

use crate::api::dto::{ModelProviderView, StoredProviderDialect};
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
    pub dialect: StoredProviderDialect,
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
            dialect: StoredProviderDialect::OpenAiCompatible,
        }
    }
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
            editing_node: None,
            reset_ack: None,
            hover_node: None,
        }
    }
}
