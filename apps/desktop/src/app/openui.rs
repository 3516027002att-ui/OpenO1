//! Rune-free application state for OpenUI Lang documents, Canvas selection,
//! Visual-to-Source CAS annotations, and `replay.rs` unknown-outcome tracking
//! for `POST /events` and `POST /patch`.

use std::collections::{BTreeMap, BTreeSet};

use crate::api::dto::{OpenUiDocument, OpenUiPatchSourceRequest, OpenUiSubmitEventRequest};
use crate::app::replay::Replay;

/// Visual-to-Source annotation pinned against `(doc_revision, component_id, expected_slice_hash)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasSourceNote {
    pub doc_id: String,
    pub doc_revision: u64,
    pub component_id: String,
    pub expected_slice_hash: String,
    pub span_start: u32,
    pub span_end: u32,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct PendingOpenUiEvent {
    pub request: OpenUiSubmitEventRequest,
    pub key: String,
    pub operation: u64,
    pub replay: Replay,
    pub in_flight: bool,
    pub uncertain: bool,
}

#[derive(Debug, Clone)]
pub struct PendingOpenUiPatch {
    pub request: OpenUiPatchSourceRequest,
    pub key: String,
    pub operation: u64,
    pub replay: Replay,
    pub in_flight: bool,
    pub uncertain: bool,
}

#[derive(Debug, Default)]
pub struct OpenUiAppState {
    pub documents: BTreeMap<String, OpenUiDocument>,
    pub by_node: BTreeMap<String, Vec<String>>,
    /// Currently active owner scope (`chat:<id>` or `work:<id>`) so canvas panels
    /// never leak documents from previously visited conversations/works.
    pub active_owner: Option<String>,
    pub owner_generation: u64,
    pub next_op: u64,
    /// `(doc_id, chat_id_hint)` queued for REST snapshot hydration after `OpenUiUpdated`.
    pub pending_fetches: BTreeSet<(String, Option<String>)>,
    pub active_canvas_doc: Option<String>,
    pub annotation: Option<CanvasSourceNote>,
    pub in_flight: BTreeSet<String>,
    pub event_retries: BTreeMap<String, PendingOpenUiEvent>,
    pub patch_retries: BTreeMap<String, PendingOpenUiPatch>,
}

impl OpenUiAppState {
    pub fn next_operation(&mut self) -> u64 {
        self.next_op = self.next_op.wrapping_add(1).max(1);
        self.next_op
    }

    pub fn clear(&mut self) {
        self.documents.clear();
        self.by_node.clear();
        self.active_owner = None;
        self.owner_generation = self.owner_generation.wrapping_add(1);
        self.pending_fetches.clear();
        self.active_canvas_doc = None;
        self.annotation = None;
        self.in_flight.clear();
        self.event_retries.clear();
        self.patch_retries.clear();
    }

    pub fn set_active_owner(&mut self, owner: Option<String>) {
        if self.active_owner == owner {
            return;
        }
        self.active_owner = owner;
        self.owner_generation = self.owner_generation.wrapping_add(1);
        let active_id = self.active_canvas_doc.clone();
        if let Some(id) = active_id
            && !self
                .documents
                .get(&id)
                .is_some_and(|d| self.doc_matches_active_owner(d))
        {
            self.active_canvas_doc = None;
            if self.annotation.as_ref().is_some_and(|a| a.doc_id == id) {
                self.annotation = None;
            }
        }
        // Keep `event_retries` and `patch_retries` across navigation so switching
        // away from a chat/work with an uncertain outcome and returning cannot
        // silently drop the guard and cause a duplicate write; `replay::Replay`
        // handles scope/generation invalidation and `clear()` resets on logout.
    }

    fn doc_matches_active_owner(&self, doc: &OpenUiDocument) -> bool {
        let Some(owner) = self.active_owner.as_deref() else {
            return true;
        };
        if let Some(chat_id) = owner.strip_prefix("chat:") {
            let chat_id = chat_id.split(':').next().unwrap_or(chat_id);
            return doc.chat_id.as_deref() == Some(chat_id);
        }
        if let Some(work_id) = owner.strip_prefix("work:") {
            return doc.work_id.as_deref() == Some(work_id);
        }
        true
    }

    /// Upserts a fetched snapshot only if its `revision` is >= any cached version.
    pub fn upsert(&mut self, doc: OpenUiDocument) {
        if let Some(existing) = self.documents.get(&doc.doc_id)
            && doc.revision < existing.revision
        {
            return;
        }
        let doc_id = doc.doc_id.clone();
        if let Some(node_id) = doc.node_id.clone() {
            let list = self.by_node.entry(node_id).or_default();
            if !list.contains(&doc_id) {
                list.push(doc_id.clone());
            }
        }
        if doc.surface == "canvas"
            && self.active_canvas_doc.is_none()
            && self.doc_matches_active_owner(&doc)
        {
            self.active_canvas_doc = Some(doc_id.clone());
        }
        self.pending_fetches.retain(|(id, _)| id != &doc_id);
        self.documents.insert(doc_id, doc);
    }

    /// Records an SSE `OpenUiUpdated` notification idempotently by `(doc_id, revision)`.
    pub fn note_remote_update(&mut self, doc_id: String, revision: u64, chat_id_hint: Option<String>) {
        if let Some(existing) = self.documents.get(&doc_id)
            && existing.revision >= revision
        {
            return;
        }
        self.pending_fetches.insert((doc_id, chat_id_hint));
    }

    /// Applies a newer SSE `$state` JSON snapshot monotonically by `revision`.
    pub fn apply_state_snapshot(&mut self, doc_id: &str, revision: u64, state_json: String) {
        if let Some(doc) = self.documents.get_mut(doc_id)
            && revision > doc.revision
        {
            doc.revision = revision;
            doc.state_json = state_json;
        }
    }

    pub fn node_documents(&self, node_id: &str) -> Vec<&OpenUiDocument> {
        let Some(ids) = self.by_node.get(node_id) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| self.documents.get(id))
            .collect()
    }

    pub fn canvas_docs(&self) -> Vec<&OpenUiDocument> {
        self.documents
            .values()
            .filter(|d| d.surface == "canvas" && self.doc_matches_active_owner(d))
            .collect()
    }

    pub fn active_canvas(&self) -> Option<&OpenUiDocument> {
        if let Some(id) = self.active_canvas_doc.as_deref()
            && let Some(doc) = self.documents.get(id)
            && self.doc_matches_active_owner(doc)
        {
            return Some(doc);
        }
        self.documents
            .values()
            .filter(|d| d.surface == "canvas" && self.doc_matches_active_owner(d))
            .max_by_key(|d| d.updated_at_ms)
    }

    pub fn canvas_count(&self) -> usize {
        self.documents
            .values()
            .filter(|d| d.surface == "canvas" && self.doc_matches_active_owner(d))
            .count()
    }
}
