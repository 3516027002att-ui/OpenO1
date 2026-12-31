//! Native Rune rendering layer for OpenUI Lang (`openo1-openui`).
//!
//! Performance & isolation invariants (FRONTEND_SPEC §3.2 / §3.4):
//! - `OpenUiCache` lives strictly on `UiState`, NEVER mutating `virtual_rows_version`
//!   during `$state` interaction or incremental DAG dirty-cone evaluation.
//! - OpenUI message segments are rendered OUTSIDE `annotations::selectable(...)`
//!   so interactive sliders/inputs never pop the text-annotation toolbar.
//! - Nodes associated with `openui_documents` (or containing OpenUI fences) bypass
//!   the node-level `rune::memo("node-{id}", ...)` cache (`message.rs`).
//! - DSL streaming disables `animate_tail` character-level reveal.
//! - Zero JS execution (`]]>openui:scripts` / `openui-js` are stripped/rejected).

pub mod canvas;
pub mod render;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use openo1_openui::{
    ComponentNode, OpenUiRuntimeDoc, ParseMode, RuntimeActionEffect, Val, extract_readable_text,
    slice_hash, to_string_js,
};
use rune::{El, TextEdit, Tx, col, text};

use crate::api::client::idempotency_key;
use crate::api::dto::{
    OpenUiDocument, OpenUiPatchSourceRequest, OpenUiPatchStateRequest, OpenUiQueryRequest,
    OpenUiSubmitEventRequest,
};
use crate::app::openui::{PendingOpenUiEvent, PendingOpenUiPatch};
use crate::app::replay::{self, Replay, Review};
use crate::app::{RightTab, Screen, ToastKind};
use crate::features::openui as api;
use crate::ui::{Root, tokens};

#[derive(Debug, Clone)]
pub struct InputBinding {
    pub state_var: String,
    pub last_text: String,
    pub is_number: bool,
}

pub struct CachedDoc {
    pub revision: u64,
    pub source_revision: u64,
    pub state_revision: u64,
    pub local_state_version: u64,
    pub source_hash: String,
    pub state_json: String,
    pub raw_inline: String,
    pub inline_finished: bool,
    pub runtime: OpenUiRuntimeDoc,
    pub inputs: HashMap<String, TextEdit>,
    pub input_bindings: HashMap<String, InputBinding>,
    pub edit_draft: TextEdit,
    pub annotate_mode: bool,
    pub query_in_flight: HashSet<String>,
    pub collapsed: HashSet<String>,
    pub active_tabs: HashMap<String, String>,
    tables: render::table::Cache,
    chart_hover: Option<(String, usize)>,
    pub last_used: u64,
}

impl CachedDoc {
    pub(crate) fn new(mode: ParseMode, blocked_loopback_port: Option<u16>) -> Self {
        let profile = openo1_openui::Profile::read_only()
            .with_blocked_loopback_port(blocked_loopback_port);
        Self {
            revision: 0,
            source_revision: 0,
            state_revision: 0,
            local_state_version: 0,
            source_hash: String::new(),
            state_json: "{}".into(),
            raw_inline: String::new(),
            inline_finished: false,
            runtime: OpenUiRuntimeDoc::new(mode).with_profile(profile),
            inputs: HashMap::new(),
            input_bindings: HashMap::new(),
            edit_draft: TextEdit::new(""),
            annotate_mode: false,
            query_in_flight: HashSet::new(),
            collapsed: HashSet::new(),
            active_tabs: HashMap::new(),
            tables: Default::default(),
            chart_hover: None,
            last_used: 0,
        }
    }

    pub(crate) fn sync_from_dto(&mut self, dto: &OpenUiDocument) {
        self.sync_from_dto_opts(dto, false);
    }

    pub(crate) fn sync_from_dto_opts(&mut self, dto: &OpenUiDocument, skip_state: bool) {
        let next_hash = slice_hash(&dto.source_text);
        if self.source_hash != next_hash {
            self.source_hash = next_hash;
            self.tables.clear();
            self.chart_hover = None;
            self.runtime.set_source(&dto.source_text);
        }
        let dto_source_rev = dto.effective_source_revision();
        let dto_state_rev = dto.effective_state_revision();
        if !skip_state && self.state_json != dto.state_json && dto_state_rev >= self.state_revision {
            self.state_json = dto.state_json.clone();
            let changed = self.runtime.state.load_json_str(&dto.state_json);
            for var in changed {
                self.runtime.evaluator.mark_state_dirty(&var);
            }
            self.runtime.evaluator.eval_dirty(
                &self.runtime.state,
                &mut self.runtime.queries,
                &self.runtime.library,
                self.runtime.collator.as_ref(),
            );
        }
        self.revision = self.revision.max(dto.revision);
        self.source_revision = self.source_revision.max(dto_source_rev);
        self.state_revision = self.state_revision.max(dto_state_rev);
        self.seed_inputs_from_tree();
    }

    /// Incrementally advances inline streaming blocks in O(Δ) without reparsing
    /// unchanged statements or double-invoking `set_source`.
    fn sync_inline_source(&mut self, source: &str, finished: bool) {
        if self.raw_inline == source && self.inline_finished == finished {
            return;
        }
        if !self.inline_finished
            && !self.raw_inline.is_empty()
            && source.starts_with(&self.raw_inline)
        {
            let delta = &source[self.raw_inline.len()..];
            if !delta.is_empty() {
                self.runtime.push_chunk(delta);
            }
            if finished {
                self.runtime.finish();
            }
        } else {
            self.tables.clear();
            self.chart_hover = None;
            self.runtime.parser = openo1_openui::StreamParser::new(ParseMode::OpenUiOnly);
            self.runtime.parser.set_implicit_close_on_eof(true);
            if finished {
                self.runtime.set_source(source);
            } else {
                self.runtime.push_chunk(source);
            }
        }
        self.raw_inline = source.to_owned();
        self.inline_finished = finished;
        self.seed_inputs_from_tree();
    }

    /// Seeds `TextEdit` buffers and `$state` bindings for controlled text/number inputs
    /// without clobbering focused or locally edited buffers.
    pub(crate) fn seed_inputs_from_tree(&mut self) {
        let Some(Val::Component(root)) = self.runtime.root_value().cloned() else {
            return;
        };
        let mut found = Vec::new();
        collect_input_nodes(&root, &mut found, 0);
        for (field_key, state_var, initial_text, is_number) in found {
            if let Some(binding) = self.input_bindings.get_mut(&field_key) {
                binding.state_var = state_var;
                binding.is_number = is_number;
                if let Some(edit) = self.inputs.get_mut(&field_key)
                    && !edit.focused
                    && !edit.is_composing()
                    && edit.text == binding.last_text
                    && edit.text != initial_text
                {
                    *edit = TextEdit::new(&initial_text);
                    binding.last_text = initial_text;
                }
            } else {
                self.inputs
                    .entry(field_key.clone())
                    .or_insert_with(|| TextEdit::new(&initial_text));
                self.input_bindings.insert(
                    field_key,
                    InputBinding {
                        state_var,
                        last_text: initial_text,
                        is_number,
                    },
                );
            }
        }
    }

    /// Pulls any edited `TextInput`/`TextArea`/`NumberField` buffers back into `$state`
    /// so `FormControl` validation and dependent DAG bindings update live without focus loss.
    fn drain_edited_inputs(&mut self) -> bool {
        let mut dirty_vars = Vec::new();
        for (field_key, binding) in &mut self.input_bindings {
            let Some(edit) = self.inputs.get(field_key) else {
                continue;
            };
            if edit.text != binding.last_text {
                binding.last_text = edit.text.clone();
                let next_val = if binding.is_number {
                    let t = edit.text.trim();
                    if t.is_empty() {
                        Val::Null
                    } else if let Ok(n) = t.parse::<f64>()
                        && n.is_finite()
                    {
                        Val::Num(n)
                    } else {
                        Val::str(edit.text.clone())
                    }
                } else {
                    Val::str(edit.text.clone())
                };
                dirty_vars.push((binding.state_var.clone(), next_val));
            }
        }
        if dirty_vars.is_empty() {
            return false;
        }
        for (var, val) in dirty_vars {
            self.runtime.set_state_value(&var, val);
        }
        true
    }
}

fn collect_input_nodes(
    node: &ComponentNode,
    out: &mut Vec<(String, String, String, bool)>,
    depth: usize,
) {
    if depth > 48 {
        return;
    }
    match node.name.as_str() {
        "TextInput" | "TextArea" | "NumberField" => {
            let is_number = node.name == "NumberField";
            let field_key = format!("input:{}", node.id);
            let state_var = node
                .state_bindings
                .get("value")
                .cloned()
                .unwrap_or_else(|| format!("$input_{}", node.id));
            let initial_text = node
                .props
                .get("value")
                .filter(|v| !v.is_null())
                .map(to_string_js)
                .unwrap_or_default();
            out.push((field_key, state_var, initial_text, is_number));
        }
        _ => {}
    }
    if let Some(children) = node.props.get("children").and_then(Val::as_array) {
        for ch in children {
            if let Val::Component(c) = ch {
                collect_input_nodes(c, out, depth + 1);
            }
        }
    }
}

#[derive(Default, PartialEq)]
enum ListStatus {
    #[default]
    Idle,
    Loading,
    Failed,
}

#[derive(Default)]
pub struct OpenUiCache {
    pub docs: HashMap<String, CachedDoc>,
    /// Persistent incremental parser cache for live/stopped/unhydrated inline blocks.
    pub inline_docs: Mutex<HashMap<String, CachedDoc>>,
    /// Dedicated edit buffers for unhydrated inline blocks so `docs` only holds
    /// persisted `openui_documents` entries.
    pub inline_inputs: HashMap<String, TextEdit>,
    /// Monotonic LRU clock shared by `inline_docs` so eviction drops oldest blocks
    /// and their `inline_inputs` entries together.
    pub inline_clock: AtomicU64,
    listed_owner: Option<(u64, String)>,
    list_status: ListStatus,
    pub patch_in_flight: HashSet<String>,
    pub state_sync_in_flight: HashSet<String>,
    pub pending_state_sync: HashSet<String>,
    pub fallback_edit: TextEdit,
}

impl OpenUiCache {
    pub fn ensure_doc(
        &mut self,
        doc_id: &str,
        dto: &OpenUiDocument,
        blocked_loopback_port: Option<u16>,
    ) -> &mut CachedDoc {
        let entry = self
            .docs
            .entry(doc_id.to_owned())
            .or_insert_with(|| CachedDoc::new(ParseMode::OpenUiOnly, blocked_loopback_port));
        // Migrate any keystrokes typed while the doc was still unhydrated so focus/text survive hydration.
        let prefix = format!("{doc_id}::");
        let pending_keys: Vec<String> = self
            .inline_inputs
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for full_key in pending_keys {
            if let Some(edit) = self.inline_inputs.remove(&full_key) {
                let field_key = full_key[prefix.len()..].to_owned();
                entry.inputs.insert(field_key, edit);
            }
        }
        entry.sync_from_dto(dto);
        entry
    }

    /// Returns a mutable `TextEdit` buffer for a field without polluting `self.docs`
    /// with unhydrated inline blocks.
    pub fn input_mut(&mut self, doc_id: &str, field_key: &str, initial: &str) -> &mut TextEdit {
        if let Some(doc) = self.docs.get_mut(doc_id) {
            return doc
                .inputs
                .entry(field_key.to_owned())
                .or_insert_with(|| TextEdit::new(initial));
        }
        let key = format!("{doc_id}::{field_key}");
        self.inline_inputs
            .entry(key)
            .or_insert_with(|| TextEdit::new(initial))
    }

    /// Looks up a field's `TextEdit` buffer across persisted `docs` and `inline_inputs`.
    /// For unhydrated/inline blocks (`doc_id` absent from `self.docs`), `inline_inputs`
    /// takes precedence over `cached.inputs` so edits never split-brain with the initial seed.
    pub fn input_ref<'a>(&'a self, doc_id: &str, field_key: &str, cached: &'a CachedDoc) -> &'a TextEdit {
        if self.docs.contains_key(doc_id) {
            return cached.inputs.get(field_key).unwrap_or(&self.fallback_edit);
        }
        let key = format!("{doc_id}::{field_key}");
        self.inline_inputs
            .get(&key)
            .or_else(|| cached.inputs.get(field_key))
            .unwrap_or(&self.fallback_edit)
    }

    fn drain_and_prune_inline(&mut self) -> bool {
        let mut changed = false;
        let mut cache = self
            .inline_docs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Pull edits from `inline_inputs` back into `inline_docs` `$state` for live validation.
        for (doc_id, cached) in cache.iter_mut() {
            let mut dirty_vars = Vec::new();
            for (field_key, binding) in &mut cached.input_bindings {
                let full_key = format!("{doc_id}::{field_key}");
                let Some(edit) = self.inline_inputs.get(&full_key) else {
                    continue;
                };
                if edit.text != binding.last_text {
                    binding.last_text = edit.text.clone();
                    let next_val = if binding.is_number {
                        let t = edit.text.trim();
                        if t.is_empty() {
                            Val::Null
                        } else if let Ok(n) = t.parse::<f64>()
                            && n.is_finite()
                        {
                            Val::Num(n)
                        } else {
                            Val::str(edit.text.clone())
                        }
                    } else {
                        Val::str(edit.text.clone())
                    };
                    dirty_vars.push((binding.state_var.clone(), next_val));
                }
            }
            if !dirty_vars.is_empty() {
                changed = true;
                for (var, val) in dirty_vars {
                    cached.runtime.set_state_value(&var, val);
                }
            }
        }
        // Evict least-recently-used inline docs beyond 64, then drop orphaned `inline_inputs`.
        if cache.len() > 64 {
            let mut entries: Vec<(String, u64)> = cache
                .iter()
                .map(|(k, v)| (k.clone(), v.last_used))
                .collect();
            entries.sort_by_key(|(_, used)| *used);
            let drop_count = cache.len() - 64;
            for (k, _) in entries.into_iter().take(drop_count) {
                cache.remove(&k);
            }
        }
        self.inline_inputs.retain(|full_key, _| {
            let Some((doc_id, _)) = full_key.split_once("::") else {
                return false;
            };
            if doc_id.starts_with("inline:") {
                cache.contains_key(doc_id)
            } else {
                !self.docs.contains_key(doc_id)
            }
        });
        changed
    }
}

pub(crate) fn daemon_port(root: &Root) -> Option<u16> {
    let base = root.app.client.as_ref()?.base_url();
    let lower = base.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (_, port_str) = authority.rsplit_once(':')?;
    port_str.parse::<u16>().ok()
}

/// Returns true if a message node should bypass `rune::memo` and use OpenUI rendering.
pub fn node_has_openui(root: &Root, node_id: &str, content_text: &str) -> bool {
    root.app.openui.by_node.contains_key(node_id)
        || content_text.contains("```openui")
        || content_text.contains("]]>openui:")
}

/// Detects whether a streaming or stopped message contains an OpenUI fence so
/// `live_row` disables `animate_tail` character reveal during DSL streaming.
pub fn text_has_openui(content: &str) -> bool {
    content.contains("```openui") || content.contains("]]>openui:")
}

fn current_owner(root: &Root) -> Option<String> {
    match root.app.nav.screen {
        Screen::Chat => root.app.chat.chat_id.as_ref().map(|id| {
            format!(
                "chat:{id}:{}",
                root.app.chat.branch_id.as_deref().unwrap_or("")
            )
        }),
        Screen::Work => root
            .app
            .works
            .selected
            .as_ref()
            .map(|id| format!("work:{id}")),
        _ => None,
    }
}

pub(super) fn retry_missing(root: &Root, node_id: &str) -> Option<El> {
    use crate::ui::widgets;
    let cache = &root.ui.openui;
    if cache.list_status != ListStatus::Failed || root.app.openui.by_node.contains_key(node_id) {
        return None;
    }
    let owner = cache.listed_owner.clone()?;
    if owner.0 != root.app.conn.daemon_generation || Some(&owner.1) != current_owner(root).as_ref()
    {
        return None;
    }
    Some(
        rune::row()
            .w_full()
            .items_center()
            .gap(tokens::S2)
            .child(widgets::caption("交互内容未能加载").color(tokens::tokens().warn))
            .child(
                widgets::button_tx("重试", widgets::Tone::Ghost, move |root, tx| {
                    if root.ui.openui.list_status == ListStatus::Failed
                        && root.ui.openui.listed_owner.as_ref() == Some(&owner)
                        && root.app.conn.daemon_generation == owner.0
                        && current_owner(root).as_ref() == Some(&owner.1)
                    {
                        root.ui.openui.listed_owner = None;
                        root.ui.openui.list_status = ListStatus::Idle;
                        tx.request_poll();
                    }
                })
                .key(format!("openui-list-retry-{node_id}")),
            ),
    )
}

/// Synchronizes persisted OpenUI documents & dispatches pending read-only `Query` RPCs
/// off the UI thread. Never blocks rendering and never touches `virtual_rows_version`.
pub fn poll(root: &mut Root, _tx: &mut Tx) -> bool {
    let mut changed = false;
    let Some(client) = root.app.client.clone() else {
        return false;
    };
    let Some(handle) = root.ui.handle.clone() else {
        return false;
    };

    // 1. Hydrate document list when switching active Chat or Work.
    let owner_key = current_owner(root);
    root.app.openui.set_active_owner(owner_key.clone());
    let daemon = root.app.conn.daemon_generation;
    let target = owner_key.map(|key| (daemon, key));
    if root.ui.openui.list_status != ListStatus::Loading && root.ui.openui.listed_owner != target {
        root.ui.openui.listed_owner = target.clone();
        root.ui.openui.list_status = ListStatus::Idle;
        if let Some((_, key)) = target {
            let chat_id = root.app.chat.chat_id.clone();
            let branch_id = root.app.chat.branch_id.clone();
            let work_id = root.app.works.selected.clone();
            let handle_c = handle.clone();
            let client_c = client.clone();
            root.ui.openui.list_status = ListStatus::Loading;
            let request = rune::task::spawn("openui-list", move || {
                let res = if key.starts_with("chat:") {
                    if let Some(cid) = chat_id.as_deref() {
                        api::list_chat_documents(&client_c, cid, branch_id.as_deref())
                    } else {
                        Ok(Vec::new())
                    }
                } else if let Some(wid) = work_id.as_deref() {
                    api::list_work_documents(&client_c, wid)
                } else {
                    Ok(Vec::new())
                };
                handle_c.update(move |root, tx| {
                    root.ui.openui.list_status = ListStatus::Idle;
                    if root.app.conn.daemon_generation != daemon || current_owner(root).as_ref() != Some(&key) {
                        root.ui.openui.listed_owner = None;
                        tx.request_poll();
                        return;
                    }
                    let Ok(docs) = res else {
                        root.ui.openui.list_status = ListStatus::Failed;
                        return;
                    };
                    let port = daemon_port(root);
                    for dto in docs {
                        let id = dto.doc_id.clone();
                        root.app.openui.upsert(dto);
                        if let Some(saved) = root.app.openui.documents.get(&id) {
                            root.ui.openui.ensure_doc(&id, saved, port);
                        }
                    }
                    tx.request_poll();
                });
            });
            if request.is_err() {
                root.ui.openui.list_status = ListStatus::Failed;
            }
            changed = true;
        }
    }

    // 1b. Drain edited TextInput/TextArea/NumberField buffers back into `$state`
    // for live `FormControl` validation and schedule coalesced state sync.
    let mut edited_doc_ids = Vec::new();
    for (doc_id, cached) in &mut root.ui.openui.docs {
        if cached.drain_edited_inputs() {
            cached.local_state_version = cached.local_state_version.saturating_add(1);
            edited_doc_ids.push(doc_id.clone());
        }
    }
    for doc_id in edited_doc_ids {
        schedule_state_sync(root, &doc_id);
        changed = true;
    }
    if root.ui.openui.drain_and_prune_inline() {
        changed = true;
    }

    // 1c. Propagate remote `OpenUiStateChanged` snapshots directly into mounted `docs[doc_id]`.
    let state_updates: Vec<(String, OpenUiDocument)> = root
        .ui
        .openui
        .docs
        .iter()
        .filter_map(|(doc_id, cached)| {
            if root.ui.openui.state_sync_in_flight.contains(doc_id) {
                return None;
            }
            let dto = root.app.openui.documents.get(doc_id)?;
            (dto.effective_state_revision() > cached.state_revision
                || (dto.effective_state_revision() == cached.state_revision
                    && dto.state_json != cached.state_json
                    && !root.ui.openui.pending_state_sync.contains(doc_id)))
            .then(|| (doc_id.clone(), dto.clone()))
        })
        .collect();
    for (doc_id, dto) in state_updates {
        if let Some(cached) = root.ui.openui.docs.get_mut(&doc_id) {
            cached.sync_from_dto(&dto);
            changed = true;
        }
    }

    // 2. Drain `OpenUiUpdated` pending REST fetches (keyed by doc_id + target revision).
    let now = std::time::Instant::now();
    let pending_fetches: Vec<(String, u64, Option<String>)> = root
        .app
        .openui
        .pending_fetches
        .iter()
        .filter(|(id, _)| {
            !root.app.openui.in_flight.contains(*id)
                && root
                    .app
                    .openui
                    .fetch_failures
                    .get(*id)
                    .is_none_or(|(_, retry_at)| now >= *retry_at)
        })
        .map(|(id, (target_rev, hint))| (id.clone(), *target_rev, hint.clone()))
        .collect();
    for (doc_id, target_rev, chat_id_hint) in pending_fetches {
        root.app.openui.in_flight.insert(doc_id.clone());
        let handle_c = handle.clone();
        let client_c = client.clone();
        let id_c = doc_id.clone();
        let _ = rune::task::spawn("openui-fetch", move || {
            let res = api::get_document(&client_c, &id_c, chat_id_hint.as_deref());
            handle_c.update(move |root, tx| {
                root.app.openui.in_flight.remove(&id_c);
                match res {
                    Ok(doc) => {
                        let fetched_rev = doc.revision;
                        let skip_state = root.ui.openui.state_sync_in_flight.contains(&id_c)
                            || root.ui.openui.pending_state_sync.contains(&id_c);
                        let _ = root.app.openui.upsert(doc);
                        // Clear pending_fetches ONLY if no newer revision remains queued.
                        // Never compare against `target_rev` here: an older response (rev 5)
                        // must not clear a queued rev 6 fetch.
                        let effective_rev = root
                            .app
                            .openui
                            .documents
                            .get(&id_c)
                            .map_or(fetched_rev, |d| d.revision.max(fetched_rev));
                        let queued_rev = root
                            .app
                            .openui
                            .pending_fetches
                            .get(&id_c)
                            .map(|(queued, _)| *queued);
                        match queued_rev {
                            Some(queued) if queued > effective_rev => {
                                // Only back off when the server returned older than the target we
                                // asked for (avoids spinning on a stale replica). If a newer SSE
                                // arrived mid-flight (`queued > target_rev`), re-fetch immediately.
                                if fetched_rev < target_rev && queued <= target_rev {
                                    let entry = root
                                        .app
                                        .openui
                                        .fetch_failures
                                        .entry(id_c.clone())
                                        .or_insert((0, std::time::Instant::now()));
                                    entry.0 = entry.0.saturating_add(1);
                                    if entry.0 >= 3 {
                                        root.app.openui.pending_fetches.remove(&id_c);
                                        root.app.openui.fetch_failures.remove(&id_c);
                                    } else {
                                        let delay_ms = 500u64 << (entry.0 - 1);
                                        entry.1 = std::time::Instant::now()
                                            + std::time::Duration::from_millis(delay_ms);
                                    }
                                }
                            }
                            _ => {
                                root.app.openui.pending_fetches.remove(&id_c);
                                root.app.openui.fetch_failures.remove(&id_c);
                            }
                        }
                        if let Some(saved) = root.app.openui.documents.get(&id_c).cloned() {
                            let port = daemon_port(root);
                            let cached = root
                                .ui
                                .openui
                                .docs
                                .entry(id_c.clone())
                                .or_insert_with(|| CachedDoc::new(ParseMode::OpenUiOnly, port));
                            cached.sync_from_dto_opts(&saved, skip_state);
                        }
                    }
                    Err(err) => {
                        let permanent = matches!(
                            err.status(),
                            Some(403 | 404)
                        );
                        if permanent {
                            root.app.openui.pending_fetches.remove(&id_c);
                            root.app.openui.fetch_failures.remove(&id_c);
                        } else {
                            let entry = root
                                .app
                                .openui
                                .fetch_failures
                                .entry(id_c.clone())
                                .or_insert((0, std::time::Instant::now()));
                            entry.0 = entry.0.saturating_add(1);
                            if entry.0 >= 3 {
                                root.app.openui.pending_fetches.remove(&id_c);
                                root.app.openui.fetch_failures.remove(&id_c);
                                root.app.toast(ToastKind::Error, err.user_message());
                            } else {
                                let delay_ms = 500u64 << (entry.0 - 1);
                                entry.1 = std::time::Instant::now()
                                    + std::time::Duration::from_millis(delay_ms);
                            }
                        }
                    }
                }
                tx.request_poll();
            });
        });
        changed = true;
    }

    // 3. Dispatch pending read-only `Query(...)` RPCs for cached docs.
    let mut query_jobs = Vec::new();
    for (doc_id, cached) in &mut root.ui.openui.docs {
        let reqs = cached.runtime.queries.drain_pending();
        for req in reqs {
            if cached.query_in_flight.insert(req.cache_key.clone()) {
                let chat_id = root
                    .app
                    .openui
                    .documents
                    .get(doc_id)
                    .and_then(|d| d.chat_id.clone());
                query_jobs.push((doc_id.clone(), chat_id, req));
            }
        }
    }
    for (doc_id, chat_id, req) in query_jobs {
        let handle_c = handle.clone();
        let client_c = client.clone();
        let _ = rune::task::spawn("openui-query", move || {
            let res = api::execute_query(
                &client_c,
                &OpenUiQueryRequest {
                    doc_id: doc_id.clone(),
                    chat_id,
                    tool_name: req.tool_name.clone(),
                    args: req.args.clone(),
                },
            );
            handle_c.update(move |root, tx| {
                if let Some(cached) = root.ui.openui.docs.get_mut(&doc_id) {
                    cached.query_in_flight.remove(&req.cache_key);
                    match res {
                        Ok(resp) => {
                            cached.runtime.apply_query_result(&req.cache_key, resp.data);
                        }
                        Err(err) => {
                            cached
                                .runtime
                                .apply_query_error(&req.cache_key, err.user_message());
                        }
                    }
                    tx.request_poll();
                }
            });
        });
        changed = true;
    }

    changed
}

/// Renders persisted OpenUI documents attached to a chat message node.
pub fn render_node_docs(root: &Root, node_id: &str, width: f32) -> Option<El> {
    render_node_docs_excluding(root, node_id, &[], width)
}

pub fn render_single_node_doc(root: &Root, doc_id: &str, width: f32) -> Option<El> {
    let doc = root.app.openui.documents.get(doc_id)?;
    let rendered = if let Some(cached) = root.ui.openui.docs.get(&doc.doc_id) {
        render::render_document(root, &doc.doc_id, cached, width, false)
    } else {
        let mut tmp = CachedDoc::new(ParseMode::OpenUiOnly, daemon_port(root));
        tmp.sync_from_dto(doc);
        render::render_document(root, &doc.doc_id, &tmp, width, false)
    };
    Some(rendered)
}

pub fn render_node_docs_excluding(
    root: &Root,
    node_id: &str,
    excluded: &[String],
    width: f32,
) -> Option<El> {
    let docs: Vec<_> = root
        .app
        .openui
        .node_documents(node_id)
        .into_iter()
        .filter(|doc| !excluded.iter().any(|id| id == &doc.doc_id))
        .collect();
    if docs.is_empty() {
        return None;
    }
    let mut wrap = col().key(format!("openui-node-{node_id}")).w_full().gap(tokens::S3);
    for doc in docs {
        let rendered = if let Some(cached) = root.ui.openui.docs.get(&doc.doc_id) {
            render::render_document(root, &doc.doc_id, cached, width, false)
        } else {
            let mut tmp = CachedDoc::new(ParseMode::OpenUiOnly, daemon_port(root));
            tmp.sync_from_dto(doc);
            render::render_document(root, &doc.doc_id, &tmp, width, false)
        };
        wrap = wrap.child(rendered);
    }
    Some(wrap)
}

/// Renders inline extracted OpenUI blocks using the persistent incremental
/// `StreamParser` cache (`inline_docs`) instead of reparsing from scratch every frame.
pub fn render_inline_blocks(
    root: &Root,
    scope: &str,
    raw_message: &str,
    width: f32,
    finished: bool,
) -> Option<El> {
    if !text_has_openui(raw_message) {
        return None;
    }
    let split = extract_readable_text(raw_message);
    if split.blocks.is_empty() {
        return None;
    }
    let port = daemon_port(root);
    let mut cache = root
        .ui
        .openui
        .inline_docs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let scope_prefix = format!("inline:{scope}:");
    // Hard safety cap during render without wiping the current scope; `poll()`
    // performs the normal 64-entry LRU trim + `inline_inputs` pruning.
    while cache.len() >= 128 {
        let victim = cache
            .iter()
            .filter(|(k, _)| !k.starts_with(&scope_prefix))
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone());
        let Some(k) = victim else {
            break;
        };
        cache.remove(&k);
    }
    let mut wrap = col().key(format!("openui-inline-{scope}")).w_full().gap(tokens::S3);
    for (idx, block) in split.blocks.iter().enumerate() {
        let key = format!("{scope_prefix}{idx}");
        let tick = root
            .ui
            .openui
            .inline_clock
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let entry = cache
            .entry(key.clone())
            .or_insert_with(|| CachedDoc::new(ParseMode::OpenUiOnly, port));
        entry.last_used = tick;
        entry.sync_inline_source(block, finished);
        wrap = wrap.child(render::render_document(root, &key, entry, width, false));
    }
    Some(wrap)
}

/// Coalesces rapid `PATCH /state` updates per document so concurrent clicks never
/// send duplicate `expected_revision` values or overwrite newer local edits.
fn schedule_state_sync(root: &mut Root, doc_id: &str) {
    let Some(dto) = root.app.openui.documents.get(doc_id) else {
        return;
    };
    if root.ui.openui.state_sync_in_flight.contains(doc_id) {
        root.ui.openui.pending_state_sync.insert(doc_id.to_owned());
        return;
    }
    let (Some(client), Some(handle)) = (root.app.client.clone(), root.ui.handle.clone()) else {
        return;
    };
    let Some(cached) = root.ui.openui.docs.get(doc_id) else {
        return;
    };
    let state_json = cached.runtime.state.to_json_string();
    let sent_version = cached.local_state_version;
    let expected_state_rev = dto.effective_state_revision();
    let expected_rev = dto.revision;
    let chat_id = dto.chat_id.clone();
    let doc_id_c = doc_id.to_owned();
    root.ui.openui.state_sync_in_flight.insert(doc_id_c.clone());
    let req = OpenUiPatchStateRequest {
        chat_id,
        expected_revision: expected_rev,
        expected_state_revision: Some(expected_state_rev),
        state_json: state_json.clone(),
    };
    let _ = rune::task::spawn("openui-patch-state", move || {
        let res = api::patch_state(&client, &doc_id_c, &req);
        handle.update(move |root, tx| {
            root.ui.openui.state_sync_in_flight.remove(&doc_id_c);
            let follow_up = root.ui.openui.pending_state_sync.remove(&doc_id_c);
            match res {
                Ok(doc) => {
                    let current_version = root
                        .ui
                        .openui
                        .docs
                        .get(&doc_id_c)
                        .map_or(sent_version, |c| c.local_state_version);
                    let has_newer_local = follow_up || current_version > sent_version;
                    let _ = root.app.openui.upsert(doc.clone());
                    let port = daemon_port(root);
                    if has_newer_local {
                        if let Some(c) = root.ui.openui.docs.get_mut(&doc_id_c) {
                            c.revision = c.revision.max(doc.revision);
                            c.source_revision = c.source_revision.max(doc.effective_source_revision());
                            c.state_revision = c.state_revision.max(doc.effective_state_revision());
                        }
                        schedule_state_sync(root, &doc_id_c);
                    } else {
                        root.ui.openui.ensure_doc(&doc.doc_id, &doc, port);
                    }
                }
                Err(err) => {
                    root.app.toast(ToastKind::Error, err.user_message());
                    if follow_up || err.status() == Some(409) {
                        let (hint, min_rev) = root
                            .app
                            .openui
                            .documents
                            .get(&doc_id_c)
                            .map_or((None, expected_rev), |d| {
                                (d.chat_id.clone(), d.revision)
                            });
                        root.app.openui.request_refetch(doc_id_c.clone(), min_rev, hint);
                    }
                }
            }
            tx.request_poll();
        });
    });
}

/// Executes an OpenUI action (`@Set`, `@Reset`, `@ToAssistant`, `@OpenUrl`) on the UI thread.
pub fn trigger_action(root: &mut Root, doc_id: &str, action: openo1_openui::ActionVal, tx: &mut Tx) {
    let is_persisted = root.app.openui.documents.contains_key(doc_id);
    let effects = if root.ui.openui.docs.contains_key(doc_id) {
        let cached = root.ui.openui.docs.get_mut(doc_id).unwrap();
        let (eff, _patch) = cached.runtime.invoke_action(&action);
        cached.seed_inputs_from_tree();
        eff
    } else {
        let mut cache = root
            .ui
            .openui
            .inline_docs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cached) = cache.get_mut(doc_id) else {
            return;
        };
        let (eff, _patch) = cached.runtime.invoke_action(&action);
        cached.seed_inputs_from_tree();
        eff
    };

    let mut state_dirty = false;
    let chat_id = root
        .app
        .openui
        .documents
        .get(doc_id)
        .and_then(|d| d.chat_id.clone());

    for effect in effects {
        match effect {
            RuntimeActionEffect::SetState { .. } | RuntimeActionEffect::ResetState { .. } => {
                state_dirty = true;
            }
            RuntimeActionEffect::ToAssistant { message, context } => {
                if is_persisted {
                    submit_to_assistant(root, doc_id, chat_id.clone(), message, context);
                } else {
                    root.app
                        .toast(ToastKind::Info, "文档正在同步，请稍候再发送给助手。");
                }
            }
            RuntimeActionEffect::OpenUrl { url } => {
                root.app
                    .toast(ToastKind::Info, format!("已校验安全链接：{url}"));
            }
            RuntimeActionEffect::RunQuery { .. } => {
                root.app
                    .toast(ToastKind::Warning, "只读模式已禁用 @Run 动作。");
            }
        }
    }

    if state_dirty && is_persisted {
        if let Some(c) = root.ui.openui.docs.get_mut(doc_id) {
            c.local_state_version = c.local_state_version.saturating_add(1);
        }
        schedule_state_sync(root, doc_id);
    }
    tx.request_poll();
}

/// Mutates a single `$state` binding directly from a controlled input/slider/toggle.
pub fn set_state_and_sync(root: &mut Root, doc_id: &str, var: &str, value: Val, tx: &mut Tx) {
    let var_key = if var.starts_with('$') {
        var.to_owned()
    } else {
        format!("${var}")
    };
    if let Some(cached) = root.ui.openui.docs.get_mut(doc_id) {
        cached.runtime.set_state_value(&var_key, value);
        cached.local_state_version = cached.local_state_version.saturating_add(1);
        cached.seed_inputs_from_tree();
        if root.app.openui.documents.contains_key(doc_id) {
            schedule_state_sync(root, doc_id);
        }
    } else if let Ok(mut cache) = root.ui.openui.inline_docs.lock()
        && let Some(cached) = cache.get_mut(doc_id)
    {
        cached.runtime.set_state_value(&var_key, value);
        cached.seed_inputs_from_tree();
    }
    tx.request_poll();
}

fn replay_scope(root: &Root, doc_id: &str) -> u64 {
    let is_work = root
        .app
        .openui
        .documents
        .get(doc_id)
        .is_some_and(|d| d.work_id.is_some());
    if is_work {
        root.app.openui.owner_generation
    } else {
        root.app.chat.generation
    }
}

pub fn event_review(root: &Root, doc_id: &str) -> Option<Review> {
    let retry = root.app.openui.event_retries.get(doc_id)?;
    if retry.in_flight || !retry.uncertain {
        return None;
    }
    retry
        .replay
        .needed(&root.app.conn, replay_scope(root, doc_id))
}

pub fn acknowledge_event(root: &mut Root, doc_id: &str, shown: &Review) {
    let scope = replay_scope(root, doc_id);
    if event_review(root, doc_id).as_ref() != Some(shown) {
        return;
    }
    if let Some(retry) = root.app.openui.event_retries.get_mut(doc_id) {
        retry.replay.acknowledge(&root.app.conn, scope, shown);
    }
}

pub fn patch_review(root: &Root, doc_id: &str) -> Option<Review> {
    let retry = root.app.openui.patch_retries.get(doc_id)?;
    if retry.in_flight || !retry.uncertain {
        return None;
    }
    retry
        .replay
        .needed(&root.app.conn, replay_scope(root, doc_id))
}

pub fn acknowledge_patch(root: &mut Root, doc_id: &str, shown: &Review) {
    let scope = replay_scope(root, doc_id);
    if patch_review(root, doc_id).as_ref() != Some(shown) {
        return;
    }
    if let Some(retry) = root.app.openui.patch_retries.get_mut(doc_id) {
        retry.replay.acknowledge(&root.app.conn, scope, shown);
    }
}

fn submit_to_assistant(
    root: &mut Root,
    doc_id: &str,
    chat_id: Option<String>,
    message: String,
    context: Option<serde_json::Value>,
) {
    let (Some(client), Some(handle)) = (root.app.client.clone(), root.ui.handle.clone()) else {
        return;
    };
    let req = OpenUiSubmitEventRequest {
        chat_id,
        message,
        context,
    };
    let scope = replay_scope(root, doc_id);
    if let Some(prev) = root.app.openui.event_retries.get(doc_id)
        && prev.in_flight
    {
        root.app.toast(ToastKind::Info, "上一次助手事件仍在发送中，请稍候。");
        return;
    }
    let reuse = if let Some(prev) = root.app.openui.event_retries.get(doc_id)
        && prev.uncertain
        && prev.request == req
    {
        let Some(reusable) = prev.replay.approved(&root.app.conn, scope) else {
            root.app.toast(
                ToastKind::Warning,
                "上次发送结果未确认，请先点击确认后再重试，避免重复发送。",
            );
            return;
        };
        reusable.then(|| (prev.key.clone(), prev.replay.clone()))
    } else {
        None
    };

    let op = root.app.openui.next_operation();
    let (idem, replay) = match reuse {
        Some((key, prev_replay)) => (key, prev_replay.retry(op)),
        None => (idempotency_key(), Replay::new(&root.app.conn, op)),
    };
    let doc_id_c = doc_id.to_owned();
    root.app.openui.event_retries.insert(
        doc_id_c.clone(),
        PendingOpenUiEvent {
            request: req.clone(),
            key: idem.clone(),
            operation: op,
            replay,
            in_flight: true,
            uncertain: false,
        },
    );
    let _ = rune::task::spawn("openui-submit-event", move || {
        let res = api::submit_event(&client, &doc_id_c, &req, &idem);
        handle.update(move |root, tx| {
            let is_current = root
                .app
                .openui
                .event_retries
                .get(&doc_id_c)
                .is_some_and(|p| p.operation == op);
            match res {
                Ok(_) => {
                    if is_current {
                        root.app.openui.event_retries.remove(&doc_id_c);
                    }
                    root.app.toast(ToastKind::Success, "已发送给助手");
                }
                Err(err) => {
                    if is_current {
                        if replay::uncertain(&err) {
                            if let Some(p) = root.app.openui.event_retries.get_mut(&doc_id_c) {
                                p.in_flight = false;
                                p.uncertain = true;
                                p.replay.invalidate_review(op);
                            }
                        } else {
                            root.app.openui.event_retries.remove(&doc_id_c);
                        }
                    }
                    root.app.toast(ToastKind::Error, err.user_message());
                }
            }
            tx.request_poll();
        });
    });
}

/// Submits an atomic Edit Mode patch merge guarded by CAS `(expected_revision, component_id, expected_slice_hash)`
/// and `app::replay` unknown-outcome reconciliation.
pub fn submit_canvas_patch(root: &mut Root, doc_id: &str) {
    let (Some(client), Some(handle)) = (root.app.client.clone(), root.ui.handle.clone()) else {
        return;
    };
    let Some(dto) = root.app.openui.documents.get(doc_id).cloned() else {
        return;
    };
    let patch_source = root
        .ui
        .openui
        .docs
        .get(doc_id)
        .map(|d| d.edit_draft.text.clone())
        .unwrap_or_default();
    if patch_source.trim().is_empty() {
        root.app.toast(ToastKind::Warning, "请输入要合并的 OpenUI 补丁代码。");
        return;
    }
    let note = root
        .app
        .openui
        .annotation
        .clone()
        .filter(|n| n.doc_id == doc_id);
    let expected_source_rev = note
        .as_ref()
        .map_or(dto.effective_source_revision(), |n| n.doc_revision);
    let body = OpenUiPatchSourceRequest {
        chat_id: dto.chat_id,
        expected_revision: expected_source_rev,
        expected_source_revision: Some(expected_source_rev),
        patch_source,
        title: None,
        component_id: note.as_ref().map(|n| n.component_id.clone()),
        expected_slice_hash: note.as_ref().map(|n| n.expected_slice_hash.clone()),
        root_id: "root".into(),
    };
    if root.ui.openui.patch_in_flight.contains(doc_id) {
        return;
    }
    let scope = replay_scope(root, doc_id);
    let reuse = if let Some(prev) = root.app.openui.patch_retries.get(doc_id)
        && prev.uncertain
        && prev.request == body
    {
        let Some(reusable) = prev.replay.approved(&root.app.conn, scope) else {
            root.app.toast(
                ToastKind::Warning,
                "上次补丁结果未确认，请先点击确认后再重试。",
            );
            return;
        };
        reusable.then(|| (prev.key.clone(), prev.replay.clone()))
    } else {
        None
    };

    let doc_id_c = doc_id.to_owned();
    let op = root.app.openui.next_operation();
    let (idem, replay) = match reuse {
        Some((key, prev_replay)) => (key, prev_replay.retry(op)),
        None => (idempotency_key(), Replay::new(&root.app.conn, op)),
    };
    root.ui.openui.patch_in_flight.insert(doc_id_c.clone());
    root.app.openui.patch_retries.insert(
        doc_id_c.clone(),
        PendingOpenUiPatch {
            request: body.clone(),
            key: idem.clone(),
            operation: op,
            replay,
            in_flight: true,
            uncertain: false,
        },
    );
    let _ = rune::task::spawn("openui-patch-source", move || {
        let res = api::patch_source(&client, &doc_id_c, &body, &idem);
        handle.update(move |root, tx| {
            root.ui.openui.patch_in_flight.remove(&doc_id_c);
            let is_current = root
                .app
                .openui
                .patch_retries
                .get(&doc_id_c)
                .is_some_and(|p| p.operation == op);
            match res {
                Ok(doc) => {
                    if is_current {
                        root.app.openui.patch_retries.remove(&doc_id_c);
                    }
                    let applied = root.app.openui.upsert(doc.clone());
                    let port = daemon_port(root);
                    if applied {
                        let cached = root.ui.openui.ensure_doc(&doc.doc_id, &doc, port);
                        cached.edit_draft = TextEdit::new("");
                        root.app.openui.annotation = None;
                        root.app.toast(
                            ToastKind::Success,
                            format!("已合并到 source rev {}", doc.effective_source_revision()),
                        );
                    } else {
                        // Response was older than cached state: keep draft/annotation and refetch latest.
                        let min_rev = root
                            .app
                            .openui
                            .documents
                            .get(&doc_id_c)
                            .map_or(doc.revision, |d| d.revision);
                        root.app
                            .openui
                            .request_refetch(doc_id_c.clone(), min_rev, doc.chat_id.clone());
                        root.app.toast(
                            ToastKind::Warning,
                            "合并响应已过期，正在刷新最新文档，草稿与批注已保留。",
                        );
                    }
                }
                Err(err) => {
                    if is_current {
                        if replay::uncertain(&err) {
                            if let Some(p) = root.app.openui.patch_retries.get_mut(&doc_id_c) {
                                p.in_flight = false;
                                p.uncertain = true;
                                p.replay.invalidate_review(op);
                            }
                        } else {
                            root.app.openui.patch_retries.remove(&doc_id_c);
                        }
                    }
                    root.app.toast(ToastKind::Error, err.user_message());
                }
            }
            tx.request_poll();
        });
    });
}

/// Switches the right panel to the Canvas tab for a specific document ID.
pub fn open_canvas(root: &mut Root, doc_id: String) {
    root.app.openui.active_canvas_doc = Some(doc_id);
    root.app.prefs.right_collapsed = false;
    root.app.nav.right_tab = RightTab::Canvas;
}

pub fn empty_canvas_notice() -> El {
    let t = tokens::tokens();
    col()
        .w_full()
        .padding(tokens::S6)
        .gap(tokens::S2)
        .center()
        .child(text("暂无画布文档").font(tokens::section()).color(t.text_secondary))
}
