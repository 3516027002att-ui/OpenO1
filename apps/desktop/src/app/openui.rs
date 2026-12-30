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
    /// `doc_id -> (target_revision, chat_id_hint)` queued for REST snapshot hydration
    /// after `OpenUiUpdated`. Keyed by `doc_id` with monotonic target revision so
    /// completing an older fetch never clears a newer queued revision.
    pub pending_fetches: BTreeMap<String, (u64, Option<String>)>,
    /// Bounded backoff tracking for transient fetch failures: `(retries, next_retry_after)`.
    pub fetch_failures: BTreeMap<String, (u32, std::time::Instant)>,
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
        self.fetch_failures.clear();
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
            return false;
        };
        if let Some(chat_id) = owner.strip_prefix("chat:") {
            let chat_id = chat_id.split(':').next().unwrap_or(chat_id);
            return doc.chat_id.as_deref() == Some(chat_id);
        }
        if let Some(work_id) = owner.strip_prefix("work:") {
            return doc.work_id.as_deref() == Some(work_id);
        }
        false
    }

    /// Upserts a fetched snapshot only if its `(source_revision, state_revision, revision)`
    /// is not older than the cached version. Returns `true` when accepted, `false` when discarded as stale.
    pub fn upsert(&mut self, doc: OpenUiDocument) -> bool {
        if let Some(existing) = self.documents.get(&doc.doc_id)
            && (doc.revision < existing.revision
                || doc.effective_source_revision() < existing.effective_source_revision()
                || doc.effective_state_revision() < existing.effective_state_revision())
        {
            return false;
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
        if let Some((target_rev, _)) = self.pending_fetches.get(&doc_id)
            && doc.revision >= *target_rev
        {
            self.pending_fetches.remove(&doc_id);
            self.fetch_failures.remove(&doc_id);
        }
        self.documents.insert(doc_id, doc);
        true
    }

    /// Records an SSE `OpenUiUpdated` notification idempotently by `(doc_id, revision)`.
    pub fn note_remote_update(
        &mut self,
        doc_id: String,
        revision: u64,
        chat_id_hint: Option<String>,
    ) {
        if let Some(existing) = self.documents.get(&doc_id)
            && existing.revision >= revision
        {
            return;
        }
        self.pending_fetches
            .entry(doc_id)
            .and_modify(|(target, hint)| {
                if revision >= *target {
                    *target = revision;
                    if chat_id_hint.is_some() {
                        *hint = chat_id_hint.clone();
                    }
                }
            })
            .or_insert((revision, chat_id_hint));
    }

    /// Forces a REST snapshot re-fetch even when `existing.revision >= min_rev`
    /// (e.g. after a 409 conflict or discarding a stale patch response).
    pub fn request_refetch(
        &mut self,
        doc_id: String,
        min_rev: u64,
        chat_id_hint: Option<String>,
    ) {
        self.pending_fetches
            .entry(doc_id)
            .and_modify(|(target, hint)| {
                if min_rev >= *target {
                    *target = min_rev;
                    if chat_id_hint.is_some() {
                        *hint = chat_id_hint.clone();
                    }
                }
            })
            .or_insert((min_rev, chat_id_hint));
    }

    /// Applies a newer SSE `$state` JSON snapshot monotonically by `state_revision`
    /// (falling back to `revision` only for legacy events omitting `state_revision`).
    pub fn apply_state_snapshot(
        &mut self,
        doc_id: &str,
        revision: u64,
        state_revision: u64,
        state_json: String,
    ) {
        if let Some(doc) = self.documents.get_mut(doc_id) {
            let eff_state = if state_revision > 0 {
                state_revision
            } else {
                revision
            };
            if eff_state > doc.effective_state_revision() {
                doc.revision = doc.revision.max(revision);
                doc.state_revision = eff_state;
                doc.state_json = state_json;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: &str, rev: u64, src_rev: u64, state_rev: u64, work_id: Option<&str>) -> OpenUiDocument {
        OpenUiDocument {
            doc_id: id.into(),
            owner_kind: if work_id.is_some() { "work".into() } else { "chat_canvas".into() },
            chat_id: work_id.is_none().then(|| "c1".into()),
            branch_id: None,
            node_id: None,
            work_id: work_id.map(str::to_owned),
            title: "t".into(),
            surface: "canvas".into(),
            library_id: "openo1-core".into(),
            library_version: "1.0.0".into(),
            source_text: "root = Text(\"hi\")".into(),
            state_json: "{}".into(),
            saved_queries_json: "{}".into(),
            revision: rev,
            source_revision: src_rev,
            state_revision: state_rev,
            archived: false,
            created_at_ms: 1,
            updated_at_ms: rev,
        }
    }

    #[test]
    fn openui_app_state_guards_pending_rev_stale_upsert_and_ownerless_canvas() {
        let mut st = OpenUiAppState::default();
        // When active_owner is None, background Work/Chat canvas docs must NOT match.
        assert!(!st.upsert(doc("d1", 1, 1, 1, Some("w1"))) || st.active_canvas().is_none());
        assert!(st.active_canvas_doc.is_none());
        assert_eq!(st.canvas_count(), 0);

        // Queue rev 6 while rev 5 fetch completes: pending_fetches must NOT be cleared.
        st.note_remote_update("d2".into(), 6, Some("c1".into()));
        assert!(st.upsert(doc("d2", 5, 2, 3, None)));
        assert_eq!(st.pending_fetches.get("d2").map(|(r, _)| *r), Some(6));

        // Stale upsert (rev 4 < 5) must return false.
        assert!(!st.upsert(doc("d2", 4, 2, 2, None)));
        // Completing rev 6 clears pending_fetches.
        assert!(st.upsert(doc("d2", 6, 2, 4, None)));
        assert!(!st.pending_fetches.contains_key("d2"));

        // Older state_revision must NOT overwrite state_json even when total revision is higher.
        st.apply_state_snapshot("d2", 7, 3, r#"{"stale":true}"#.into());
        assert_eq!(st.documents.get("d2").unwrap().state_json, "{}");
        assert_eq!(st.documents.get("d2").unwrap().state_revision, 4);

        // Newer state_revision updates state_json cleanly.
        st.apply_state_snapshot("d2", 7, 5, r#"{"fresh":true}"#.into());
        assert_eq!(st.documents.get("d2").unwrap().state_json, r#"{"fresh":true}"#);
        assert_eq!(st.documents.get("d2").unwrap().state_revision, 5);

        // request_refetch queues even when existing.revision >= min_rev.
        st.request_refetch("d2".into(), 7, Some("c1".into()));
        assert_eq!(st.pending_fetches.get("d2").map(|(r, _)| *r), Some(7));
    }
}
