//! One editor buffer per locally added attachment. The document can outlive
//! the draft (sent or removed), but never attaches itself to another draft.
pub(super) mod collaboration;
mod drafts;
pub(crate) use drafts::{Exit, guard_exit, restore as restore_drafts};
pub(in crate::ui) use drafts::{flush as flush_drafts, reopen};
mod explorer;
mod file;
pub(super) mod panels;
mod preview;
mod terminal;
mod view;
mod workspace;
pub(in crate::ui) use preview::flush_preview;
pub(crate) use workspace::drop_paths;
use workspace::{locate, open_local};
pub(super) use workspace::{pick_files, pick_folder, receiving, search, terminal};

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::dto::WorkDispatchSpec;
use crate::app::{AttachmentDraft, RightTab, Screen, ToastKind};
use crate::ui::{Root, adapter, shell};
use rune::{TextEdit, Tx};
pub(super) use view::work_chips;
pub(super) use workspace::panel;
pub(in crate::ui) use terminal::{poll_work_commands, work_commands_view};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Space {
    Files,
    Search,
    #[default]
    Edit,
    Preview,
    Terminal,
}

#[derive(Default)]
pub struct Editor {
    drops: workspace::Drops,
    proposal: Option<collaboration::Proposal>,
    space: Space,
    explorer: explorer::Explorer,
    terminal: terminal::Terminal,
    preview: preview::Preview,
    docs: BTreeMap<u64, Document>,
    tabs: Vec<u64>,
    active: Option<u64>,
    drafts: drafts::State,
    queued: VecDeque<u64>,
    panel_files: BTreeMap<u64, panels::FileRequest>,
    reading: usize,
    reveal: Option<u64>,
}

#[derive(Clone)]
pub(super) struct ArtifactBacking {
    pub(super) id: String,
    pub(super) load_failed: bool,
}

#[derive(Clone)]
pub(in crate::ui) struct ArtifactOpenRequest {
    pub(in crate::ui) artifact_id: String,
    pub(in crate::ui) name: String,
    pub(in crate::ui) mime_type: String,
    pub(in crate::ui) byte_len: u64,
}

struct Document {
    backup: drafts::Backup,
    path: PathBuf,
    scratch: bool,
    artifact: Option<ArtifactBacking>,
    // Opaque, per-open identifier. A later file with the same name can never
    // become the target of an old chat annotation after a restart.
    origin: String,
    locate: Option<(usize, String)>,
    work: bool,
    temporary: bool,
    // A kept, unsaved buffer from a closed temporary chat may be saved by
    // the user, but no later temporary session inherits its quote targets.
    temporary_serial: Option<u64>,
    buffer: Buffer,
    revision: u64,
    // Independent from edits: a later Work display can supersede a read
    // without invalidating references to the currently visible document.
    panel_refresh: u64,
    upload_after: Option<Instant>,
    saving: bool,
    error: Option<String>,
    wrap: bool,
    preview: Option<rune::Image>,
    modified: bool,
    visible: bool,
    caret: (usize, usize),
}

enum Buffer {
    Loading,
    Text {
        edit: TextEdit,
        saved: Arc<str>,
        source: file::Source,
    },
    Image(Arc<[u8]>),
    Failed(String),
}

impl Document {
    fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    fn dirty(&self) -> bool {
        self.modified || matches!(&self.buffer, Buffer::Text { edit, .. } if edit.is_composing())
    }

    // Keep the status line out of the per-frame text scanning path. Selecting
    // text and committing an edit can each change the current line or column.
    fn update_caret(&mut self) {
        if let Buffer::Text { edit, .. } = &self.buffer {
            let prefix = edit.text.get(..edit.focus).unwrap_or_default();
            let column = prefix
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count()
                + 1;
            self.caret = (edit.line_of_byte(edit.focus) + 1, column);
        }
    }
}

pub(crate) fn show(root: &mut Root, id: u64) {
    preview::stop(root);
    let editor = &mut root.ui.editor;
    if editor.active != Some(id) {
        editor.proposal = None;
    }
    let Some(doc) = editor.docs.get_mut(&id) else {
        return;
    };
    if doc.backup.removing { return; }
    let was_closed = !doc.visible;
    if !doc.visible {
        editor.tabs.push(id);
        doc.visible = true;
    }
    editor.active = Some(id);
    editor.space = Space::Edit;
    editor.reveal = Some(id);
    editor.drafts.list = false;
    editor.drafts.confirm_remove = None;
    editor.drafts.closed.retain(|prev| *prev != id);
    if was_closed && doc.dirty() && !doc.temporary && !doc.backup.error { doc.backup.schedule(true); }
    shell::show_panel(root, RightTab::Editor);
}

pub(super) fn register(root: &mut Root, id: u64, path: PathBuf, work: bool, temporary: bool) {
    let wrap = path.extension().and_then(|v| v.to_str()).is_none_or(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "txt" | "md" | "markdown" | "log"
        )
    });
    let editor = &mut root.ui.editor;
    editor.docs.insert(
        id,
        Document {
            backup: Default::default(),
            path,
            scratch: false,
            artifact: None,
            origin: format!("file:{}", crate::api::client::idempotency_key()),
            locate: None,
            work,
            temporary,
            temporary_serial: temporary.then_some(root.app.nav.temporary_serial),
            buffer: Buffer::Loading,
            revision: 0,
            panel_refresh: 0,
            upload_after: None,
            saving: false,
            error: None,
            wrap,
            preview: None,
            modified: false,
            visible: false,
            caret: (1, 1),
        },
    );
    editor.queued.push_back(id);
    show(root, id);
    pump_reads(root);
}

/// Registers a lightweight reference tab for large unmodified local files (`> 1 MiB`)
/// without eagerly loading up to 64 MiB into editor RAM.
pub(super) fn register_external_ref_tab(
    root: &mut Root,
    id: u64,
    path: PathBuf,
    byte_len: u64,
    work: bool,
) {
    let message = format!(
        "本地引用文件（{}）\n路径：{}\n未复制到资料库，避免占用双份空间。",
        crate::ui::tokens::human_bytes(byte_len),
        path.display(),
    );
    let editor = &mut root.ui.editor;
    editor.docs.insert(
        id,
        Document {
            backup: Default::default(),
            path,
            scratch: false,
            artifact: None,
            origin: format!("xref:{}", crate::api::client::idempotency_key()),
            locate: None,
            work,
            temporary: false,
            temporary_serial: None,
            buffer: Buffer::Failed(message),
            revision: 0,
            panel_refresh: 0,
            upload_after: None,
            saving: false,
            error: None,
            wrap: true,
            preview: None,
            modified: false,
            visible: false,
            caret: (1, 1),
        },
    );
    show(root, id);
}

pub(super) fn scratch(root: &mut Root, name: &str, text: String) {
    let id = root.app.next_operation();
    root.ui.editor.docs.insert(
        id,
        Document {
            backup: Default::default(),
            path: PathBuf::from(name),
            scratch: true,
            artifact: None,
            origin: format!("file:{}", crate::api::client::idempotency_key()),
            locate: None,
            work: false,
            temporary: root.app.nav.screen == Screen::Chat && root.app.nav.temporary,
            temporary_serial: (root.app.nav.screen == Screen::Chat && root.app.nav.temporary)
                .then_some(root.app.nav.temporary_serial),
            buffer: Buffer::Text {
                edit: TextEdit::new(text),
                saved: Arc::from(""),
                source: file::Source::scratch(),
            },
            revision: 0,
            panel_refresh: 0,
            upload_after: None,
            saving: false,
            error: None,
            wrap: true,
            preview: None,
            modified: true,
            visible: false,
            caret: (1, 1),
        },
    );
    show(root, id);
}

/// Opens a library/chat artifact inside the right workspace editor pane.
/// Reuses an already-open tab for the same `artifact_id` to avoid duplicate downloads.
pub(in crate::ui) fn open_artifact(root: &mut Root, req: ArtifactOpenRequest) {
    let max_bytes = crate::features::artifacts::MAX_PREVIEW_DOWNLOAD_BYTES;
    let retry_id = if let Some((&existing, doc)) = root
        .ui
        .editor
        .docs
        .iter()
        .find(|(_, doc)| doc.artifact.as_ref().is_some_and(|a| a.id == req.artifact_id))
    {
        let can_retry = doc
            .artifact
            .as_ref()
            .is_some_and(|a| a.load_failed)
            && req.byte_len <= max_bytes;
        if !can_retry {
            show(root, existing);
            return;
        }
        Some(existing)
    } else {
        None
    };
    let Some(client) = root.app.client().cloned() else {
        if let Some(existing) = retry_id {
            show(root, existing);
        }
        root.app.toast(ToastKind::Warning, "尚未连接到本机服务，无法打开资料库文件");
        return;
    };
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let daemon = root.app.conn.daemon_generation;
    let display_name = if req.name.trim().is_empty() {
        req.artifact_id.clone()
    } else {
        req.name.clone()
    };
    let wrap = req.mime_type.starts_with("text/")
        || PathBuf::from(&display_name)
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "txt" | "md" | "markdown" | "log"
                )
            });
    let too_large = req.byte_len > max_bytes;
    let initial_buffer = if too_large {
        Buffer::Failed(format!(
            "文件超过 {} 预览上限，请点击「另存为」下载到本地打开。",
            crate::ui::tokens::human_bytes(max_bytes)
        ))
    } else {
        Buffer::Loading
    };
    let id = if let Some(existing) = retry_id {
        if let Some(doc) = root.ui.editor.docs.get_mut(&existing) {
            doc.buffer = initial_buffer;
            doc.preview = None;
            doc.error = None;
            if let Some(backing) = &mut doc.artifact {
                backing.load_failed = false;
            }
        }
        existing
    } else {
        let id = root.app.next_operation();
        let backing = ArtifactBacking {
            id: req.artifact_id.clone(),
            load_failed: false,
        };
        root.ui.editor.docs.insert(
            id,
            Document {
                backup: Default::default(),
                path: PathBuf::from(&display_name),
                scratch: true,
                artifact: Some(backing),
                origin: format!("artifact:{}", req.artifact_id),
                locate: None,
                work: false,
                temporary: false,
                temporary_serial: None,
                buffer: initial_buffer,
                revision: 0,
                panel_refresh: 0,
                upload_after: None,
                saving: false,
                error: None,
                wrap,
                preview: None,
                modified: false,
                visible: false,
                caret: (1, 1),
            },
        );
        id
    };
    show(root, id);
    if too_large {
        return;
    }

    let art_id = req.artifact_id;
    let mime = req.mime_type;
    let cache = root.ui.images.clone();
    let spawned = rune::task::spawn("openo1-open-artifact", move || {
        let fetched = crate::features::artifacts::download(&client, &art_id);
        let decoded = match fetched {
            Ok(bytes) => {
                if mime.starts_with("image/") {
                    let shared: Arc<[u8]> = bytes.into();
                    let preview = cache.map(|c| adapter::local_image(&c, Arc::clone(&shared)));
                    Ok((Buffer::Image(shared), preview, None))
                } else if !bytes.contains(&0)
                    && let Ok(raw_text) = String::from_utf8(bytes)
                {
                    let normalized = raw_text.replace("\r\n", "\n");
                    let saved: Arc<str> = normalized.as_str().into();
                    let mut edit = TextEdit::new(normalized);
                    edit.set_selection(0, 0);
                    Ok((
                        Buffer::Text {
                            edit,
                            saved,
                            source: file::Source::scratch(),
                        },
                        None,
                        None,
                    ))
                } else {
                    Ok((
                        Buffer::Failed(format!(
                            "暂不支持在工作区直接预览 {mime} 文件，请点击「另存为」下载到本地打开。"
                        )),
                        None,
                        None,
                    ))
                }
            }
            Err(err) => Err(err.user_message()),
        };
        handle.update(move |root, tx| {
            let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
                return;
            };
            if root.app.conn.daemon_generation != daemon {
                if let Some(backing) = &mut doc.artifact {
                    backing.load_failed = true;
                }
                doc.buffer = Buffer::Failed("连接已切换，请重新打开此文件。".into());
                tx.request_poll();
                return;
            }
            match decoded {
                Ok((buffer, preview, err)) => {
                    if let Some(backing) = &mut doc.artifact {
                        backing.load_failed = false;
                    }
                    doc.buffer = buffer;
                    doc.preview = preview;
                    doc.error = err;
                }
                Err(message) => {
                    if let Some(backing) = &mut doc.artifact {
                        backing.load_failed = true;
                    }
                    doc.buffer = Buffer::Failed(format!("无法读取资料库文件：{message}"));
                }
            }
            tx.request_poll();
        });
    });
    if spawned.is_err()
        && let Some(doc) = root.ui.editor.docs.get_mut(&id)
    {
        if let Some(backing) = &mut doc.artifact {
            backing.load_failed = true;
        }
        doc.buffer = Buffer::Failed("无法启动文件读取任务。".into());
    }
}

fn pump_reads(root: &mut Root) -> bool {
    let Some(handle) = root.ui.handle.clone() else {
        return false;
    };
    let mut changed = false;
    // Share a small number of workers across a multi-file drop. A disconnected
    // daemon never blocks opening or saving a local document.
    while root.ui.editor.reading < 2 {
        let Some(id) = root.ui.editor.queued.pop_front() else {
            break;
        };
        let panel = root.ui.editor.panel_files.remove(&id);
        let Some(doc) = root.ui.editor.docs.get(&id) else {
            continue;
        };
        let refreshing = !matches!(doc.buffer, Buffer::Loading);
        if refreshing && !panel.as_ref().is_some_and(|request| request.can_refresh(root, id)) {
            continue;
        }
        let path = doc.path.clone();
        let handle = handle.clone();
        let cache = root.ui.images.clone();
        let result = rune::task::spawn("openo1-open-document", move || {
            let loaded = match panel.as_ref() {
                Some(request) => file::load_checked(&path, request),
                None => file::load(&path),
            };
            let preview = match (&loaded, cache) {
                (Ok(file::Loaded::Image(bytes, _)), Some(cache)) => {
                    Some(adapter::local_image(&cache, Arc::clone(bytes)))
                }
                _ => None,
            };
            handle.update(move |root, tx| {
                root.ui.editor.reading -= 1;
                if let Some(request) = &panel
                    && !request.apply_read(root, id, &path, loaded.as_ref().err().map(String::as_str))
                {
                    tx.request_poll();
                    return;
                }
                if let Some(doc) = root.ui.editor.docs.get_mut(&id) {
                    doc.preview = preview;
                }
                loaded_file(root, id, loaded);
                locate(root, id, tx);
                if let Some(request) = panel {
                    request.loaded(root, id, tx);
                }
                tx.request_poll();
            });
        });
        if result.is_ok() {
            root.ui.editor.reading += 1;
        } else if refreshing {
            root.app.toast(ToastKind::Warning, "无法启动文件读取任务，已保留原来的内容。");
        } else {
            loaded_file(root, id, Err("无法启动文件读取任务。".into()));
        }
        changed = true;
    }
    changed
}

fn loaded_file(root: &mut Root, id: u64, loaded: Result<file::Loaded, String>) {
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    let slot = root.app.pending_attachment(id);
    match loaded {
        Ok(file::Loaded::Text(source, text)) => {
            let saved: Arc<str> = text.as_str().into();
            if let Some(slot) = slot {
                // Keep exact text MIME types (`.json`, `.xml`, `.js`, `.svg`, etc.);
                // daemon disambiguates raw uploads via `X-Artifact-Encoding: raw`.
                if !crate::features::artifacts::is_text_mime(&slot.mime) {
                    slot.mime = "text/plain".into();
                }
                if doc.temporary {
                    slot.inline_text = Some(saved.clone());
                    slot.uploading = false;
                    slot.byte_len = text.len() as u64;
                }
            }
            let mut edit = TextEdit::new(text);
            edit.set_selection(0, 0);
            doc.buffer = Buffer::Text {
                edit,
                saved,
                source,
            };
        }
        Ok(file::Loaded::Image(bytes, mime)) if slot.is_none() || (!doc.work && !doc.temporary) => {
            if let Some(slot) = slot {
                slot.mime = mime.into();
            }
            doc.buffer = Buffer::Image(bytes);
        }
        other => {
            let message = other.err().unwrap_or_else(|| {
                if doc.temporary {
                    "临时聊天仅支持文本附件，图片未上传。".into()
                } else {
                    "Work 暂仅支持文本附件。请在 Chat 中添加图片。".into()
                }
            });
            doc.buffer = Buffer::Failed(message.clone());
            if let Some(slot) = slot {
                slot.error = Some(message.clone());
                slot.uploading = false;
            }
            root.app.upload_queue.retain(|(queued, _)| *queued != id);
            root.app.toast(ToastKind::Warning, message);
        }
    }
}

pub(super) enum Payload {
    Text(String),
    Image(Arc<[u8]>),
}

impl Payload {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Image(bytes) => bytes.as_ref(),
        }
    }
}

impl Editor {
    pub(super) fn receiving(&self, app: &crate::app::AppState) -> bool {
        // Only Chat and new Work include dropped files in the next send.
        self.drops.current(app, false)
    }

    /// A file can be open in both a local tab and one or more attachment
    /// tabs. Keep files with the same basename in other directories distinct.
    pub(super) fn same_file(&self, id: u64, other: u64) -> bool {
        if id == other {
            return true;
        }
        let (Some(a), Some(b)) = (self.docs.get(&id), self.docs.get(&other)) else {
            return false;
        };
        if a.scratch || b.scratch {
            return false;
        }
        a.path == b.path
            || matches!((&a.buffer, &b.buffer),
            (Buffer::Text {source, ..}, Buffer::Text {source: other, ..})
            if source.same_file(other))
    }

    pub(super) fn terminal_source(&self) -> Option<&'static str> {
        (self.space == Space::Terminal).then(|| self.terminal.source())
    }

    pub(super) fn reviewing(&self) -> bool {
        self.proposal.is_some() && self.space == Space::Edit
    }

    pub(super) fn payload(&self, id: u64) -> Option<(u64, Payload)> {
        let doc = self.docs.get(&id)?;
        if doc.temporary || doc.upload_after.is_some() {
            return None;
        }
        let data = match &doc.buffer {
            Buffer::Text { edit, .. } if !edit.is_composing() => Payload::Text(edit.text.clone()),
            Buffer::Image(bytes) => Payload::Image(Arc::clone(bytes)),
            _ => return None,
        };
        Some((doc.revision, data))
    }

    /// Returns `(is_dirty_or_scratch, editor_draft_key, path)` so attach logic
    /// chooses streaming `upload_file`, in-memory `upload_bytes`, or `external_ref`.
    pub(super) fn source_info(&self, id: u64) -> Option<(bool, Option<String>, PathBuf)> {
        let doc = self.docs.get(&id)?;
        let dirty_or_scratch = doc.scratch || doc.dirty();
        let draft_key = doc.backup.key().map(str::to_owned);
        Some((dirty_or_scratch, draft_key, doc.path.clone()))
    }

    pub(super) fn current(&self, id: u64, revision: u64) -> bool {
        self.docs
            .get(&id)
            .is_some_and(|doc| doc.revision == revision)
    }

    pub(super) fn settled(&self, id: u64) -> bool {
        self.docs.get(&id).is_none_or(|doc| {
            doc.upload_after.is_none()
                && !matches!(&doc.buffer, Buffer::Text { edit, .. } if edit.is_composing())
        })
    }

    pub(super) fn steering_ready(&self, app: &crate::app::AppState) -> bool {
        app.works.injections.active.files.iter().all(|file| self.settled(file.draft_id))
    }

    pub(super) fn contains(&self, id: u64) -> bool {
        self.docs.contains_key(&id)
    }

    pub(super) fn unsaved(&self, id: u64) -> bool {
        self.docs.get(&id).is_some_and(Document::dirty)
    }

    pub(super) fn tab_count(&self) -> usize {
        self.tabs.len()
    }
}

fn changed(root: &mut Root, id: u64, tx: &mut Tx) {
    if root.ui.editor.active == Some(id) && root.ui.editor.proposal.take().is_some() {
        root.app
            .toast(ToastKind::Info, "编辑稿已变化，已取消原来的替换建议。");
    }
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    if !doc.temporary && doc.artifact.is_none() {
        doc.backup.schedule(false);
        tx.wake_after(Duration::from_millis(450));
        tx.request_poll();
    }
    doc.revision = doc.revision.wrapping_add(1);
    doc.update_caret();
    if let Buffer::Text { edit, saved, .. } = &doc.buffer {
        doc.modified = edit.text != saved.as_ref();
    }
    if root.app.works.injections.invalidate_file(id) {
        root.app.toast(ToastKind::Info, "文件已修改，已取消旧版本的全文选择。上传完成后可重新添加。");
    }
    if let Some(slot) = root.app.attachment_mut(id) {
        slot.uploading = true;
        slot.artifact_id = None;
        // Invalidate the submitted inline snapshot immediately. An acceptance
        // arriving during the debounce must leave this newly edited draft alone.
        slot.inline_text = None;
        slot.error = None;
        let delay = Duration::from_millis(if doc.temporary { 120 } else { 450 });
        doc.upload_after = Some(Instant::now() + delay);
        tx.wake_after(delay);
        tx.request_poll();
    }
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let mut changed = pump_reads(root);
    changed |= panels::poll(root, tx);
    changed |= collaboration::retire_stale(root);
    changed |= explorer::poll(root, tx);
    changed |= preview::poll(root, tx);
    changed |= terminal::poll(root, tx);
    drafts::poll(root, tx);
    let now = Instant::now();
    let ed = &mut root.ui.editor;
    if let Some(id) = ed.reveal.take() {
        tx.scroll_into_view_in("editor-tabs", format!("file-tab-{id}"));
    }
    ed.docs.retain(|id, doc| {
        if !doc.visible
            && !doc.dirty()
            && !doc.backup.retained()
            && !doc.saving
            && root.app.attachment_mut(*id).is_none()
            && !adapter::first_turn_has_file(&root.ui.first_turn, *id)
        {
            return false;
        }
        if let Some(due) = doc.upload_after {
            if due > now {
                tx.wake_after(due - now);
            } else {
                doc.upload_after = None;
                if let Some(slot) = root.app.pending_attachment(*id) {
                    if doc.temporary
                        && let Buffer::Text { edit, .. } = &doc.buffer
                    {
                        slot.inline_text = Some(edit.text.as_str().into());
                        slot.byte_len = edit.text.len() as u64;
                        slot.uploading = false;
                    } else if !doc.temporary
                        && !root.app.upload_queue.iter().any(|(queued, _)| queued == id)
                    {
                        root.app.upload_queue.push_back((*id, doc.path.clone()));
                    }
                    changed = true;
                }
            }
        }
        true
    });
    changed
}

fn close(root: &mut Root, id: u64, tx: &mut Tx) {
    if let Some(doc) = root.ui.editor.docs.get_mut(&id)
        && let Buffer::Text { edit, .. } = &mut doc.buffer
        && edit.finish_composition()
    {
        changed(root, id, tx);
    }
    let ed = &mut root.ui.editor;
    let Some(doc) = ed.docs.get_mut(&id) else { return; };
    if !doc.visible || doc.saving { return; }
    ed.drafts.confirm_remove = None;
    if doc.dirty() && doc.artifact.is_none() {
        ed.drafts.closed.retain(|prev| *prev != id);
        ed.drafts.closed.push(id);
        if !doc.temporary { doc.backup.schedule(true); }
    }
    let Some(index) = ed.tabs.iter().position(|tab| *tab == id) else {
        return;
    };
    ed.tabs.remove(index);
    if ed.active == Some(id) {
        ed.proposal = None;
    }
    if let Some(doc) = ed.docs.get_mut(&id) {
        doc.visible = false;
    }
    if ed.active == Some(id) {
        ed.active = ed.tabs.get(index).or_else(|| ed.tabs.last()).copied();
    }
    ed.reveal = ed.active;
    tx.request_poll();
}

pub(super) fn stop_preview(root: &mut Root) {
    preview::stop(root);
}

/// A temporary chat owns no durable artifacts or previews. Preserve only
/// user edits which would otherwise be lost and detach them from the draft.
pub(crate) fn end_temporary(root: &mut Root) {
    preview::stop(root);
    root.ui.editor.proposal = None;
    root.ui.pending_quote = None;
    let ed = &mut root.ui.editor;
    let mut kept = false;
    ed.docs.retain(|_, doc| {
        if !doc.temporary {
            return true;
        }
        if !doc.dirty() && !doc.saving {
            return false;
        }
        doc.upload_after = None;
        doc.temporary_serial = None;
        kept = true;
        true
    });
    ed.queued.retain(|id| ed.docs.contains_key(id));
    ed.panel_files.retain(|id, _| ed.docs.contains_key(id));
    ed.tabs.retain(|id| ed.docs.contains_key(id));
    if ed.active.is_some_and(|id| !ed.docs.contains_key(&id)) {
        ed.active = ed.tabs.last().copied();
        ed.reveal = ed.active;
    }
    ed.drafts.closed.retain(|id| ed.docs.contains_key(id));
    if kept {
        root.app.toast(
            ToastKind::Info,
            "临时编辑仅保留到应用退出，可用 Ctrl + Shift + S 另存。",
        );
    }
}

fn active_text(root: &Root) -> Option<u64> {
    if root.app.nav.right_tab != RightTab::Editor
        || root.app.prefs.right_collapsed
        || root.ui.editor.space != Space::Edit
    {
        return None;
    }
    let id = root.ui.editor.active?;
    let doc = root.ui.editor.docs.get(&id)?;
    matches!(doc.buffer, Buffer::Text { .. }).then_some(id)
}

pub(super) fn toggle_wrap(root: &mut Root) -> bool {
    let Some(id) = active_text(root) else {
        return false;
    };
    if let Some(doc) = root.ui.editor.docs.get_mut(&id) {
        doc.wrap = !doc.wrap;
    }
    true
}

pub(super) fn save_active(root: &mut Root, copy: bool, tx: &mut Tx) -> bool {
    let Some(id) = active_text(root) else {
        return false;
    };
    save_or_pick(root, id, copy, tx);
    true
}

fn save_or_pick(root: &mut Root, id: u64, copy: bool, tx: &mut Tx) {
    let Some(doc) = root.ui.editor.docs.get(&id) else {
        return;
    };
    if doc.saving {
        return;
    }
    if copy || doc.scratch {
        let file_name = if doc.artifact.is_some() {
            crate::ui::message::sanitize_save_name(&doc.name(), "artifact")
        } else {
            doc.name()
        };
        tx.save_file(
            rune::FileDialogOptions {
                title: "另存为新文件".into(),
                file_name: Some(file_name),
                ..Default::default()
            },
            move |root: &mut Root, result, _| match result {
                Ok(Some(path)) => save(root, id, Some(path)),
                Err(err) => root
                    .app
                    .toast(ToastKind::Error, format!("无法打开保存窗口。{err}")),
                Ok(None) => {}
            },
        );
    } else {
        save(root, id, None);
    }
}

fn save(root: &mut Root, id: u64, copy_to: Option<PathBuf>) {
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    if doc.saving || ((doc.scratch || !doc.dirty()) && copy_to.is_none()) {
        return;
    }
    let Buffer::Text { edit, source, .. } = &doc.buffer else {
        return;
    };
    if edit.is_composing() {
        root.app.toast(ToastKind::Info, "请先确认输入中的文字。");
        return;
    }
    let source = source.clone();
    let text = edit.text.clone();
    let copy = copy_to.is_some();
    let path = copy_to.unwrap_or_else(|| doc.path.clone());
    doc.saving = true;
    doc.error = None;
    if rune::task::spawn("openo1-save-document", move || {
        let result = source.save(&path, &text, copy);
        handle.update(move |root, tx| {
            let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
                return;
            };
            doc.saving = false;
            match result {
                Ok(next) => {
                    if let Buffer::Text {
                        source,
                        saved,
                        edit,
                    } = &mut doc.buffer
                    {
                        doc.modified = edit.text != text;
                        *source = next;
                        *saved = text.into();
                    }
                    doc.path = path;
                    doc.scratch = false;
                    doc.artifact = None;
                    if !doc.temporary {
                        doc.backup.schedule(true);
                        doc.backup.error = false;
                    }
                    if !doc.dirty() {
                        root.ui.editor.drafts.closed.retain(|prev| *prev != id);
                    }
                    root.app
                        .toast(ToastKind::Success, format!("已保存 {}", doc.name()));
                    if copy && let Some(slot) = root.app.attachment_mut(id) {
                        slot.name = doc.name();
                        changed(root, id, tx);
                    }
                }
                Err(message) => {
                    doc.error = Some(message.clone());
                    root.app.toast(ToastKind::Error, message);
                }
            }
            tx.request_poll();
        });
    })
    .is_err()
    {
        doc.saving = false;
        doc.error = Some("无法启动保存任务。".into());
    }
}

pub(super) fn work_owner(root: &Root) -> (Option<String>, Option<String>) {
    root.app.work_draft_owner()
}

pub(super) fn work_files(root: &Root) -> &[AttachmentDraft] {
    root.app
        .work_attachments
        .get(&work_owner(root))
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(super) fn ready(root: &Root, files: &[AttachmentDraft]) -> bool {
    files.iter().all(|file| {
        !file.uploading
            && file.error.is_none()
            && (file.inline_text.is_some()
                || file
                    .artifact_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty()))
            && !root.ui.editor.docs.get(&file.draft_id).is_some_and(
                |doc| matches!(&doc.buffer, Buffer::Text { edit, .. } if edit.is_composing()),
            )
    })
}

pub(super) fn work_spec(root: &Root) -> Option<WorkDispatchSpec> {
    let files = work_files(root);
    (!files.is_empty()).then(|| WorkDispatchSpec {
        artifact_ids: files
            .iter()
            .filter_map(|file| file.artifact_id.clone())
            .collect(),
        ..Default::default()
    })
}

pub(super) fn choose_work_files(root: &mut Root, tx: &mut Tx) {
    let owner = workspace::Owner::new(root);
    let daemon = root.app.conn.daemon_generation;
    tx.open_files(
        rune::FileDialogOptions {
            title: "添加任务文件".into(),
            ..Default::default()
        },
        move |root: &mut Root, result, _| match result {
            Ok(Some(paths))
                if root.app.nav.screen == Screen::Work
                    && owner.matches(root)
                    && root.app.conn.daemon_generation == daemon =>
            {
                adapter::attach_files(root, &paths)
            }
            Ok(Some(_)) => root
                .app
                .toast(ToastKind::Warning, "目标或连接已切换，请重新选择附件。"),
            Err(error) => root
                .app
                .toast(ToastKind::Warning, format!("无法打开文件选择器。{error}")),
            Ok(None) => {}
        },
    );
}

#[cfg(all(test, debug_assertions))]
#[test]
fn editor_drop_opens_real_buffer_and_isolates_work_and_temporary_chat() {
    use rune::{Env, Key, KeyEvent, Runtime};
    fn settle(rt: &mut Runtime<Root>) {
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
    }
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
            let mut root = Root::new();
            root.app.nav.temporary = true;
            let mut rt = Runtime::new(
                root,
                shell::view,
                crate::ui::tokens::WINDOW_MIN,
                Env::new(false, 1.0),
            );
            settle(&mut rt);
            rt.drop_files(vec![path.clone()], Some((440.0, 320.0)));
            settle(&mut rt);
            let id = rt.state.app.composer.attachments[0].draft_id;
            assert_eq!(rt.state.ui.editor.active, Some(id));
            assert!(rt.state.app.upload_queue.is_empty());
            rt.update(|root, _| loaded_file(root, id, file::load(&path)));
            settle(&mut rt);
            assert_eq!(rt.state.app.nav.right_tab, RightTab::Editor);
            assert!(
                rt.state.app.composer.attachments[0]
                    .inline_text
                    .as_ref()
                    .unwrap()
                    .contains("openo1-desktop")
            );
            assert!(
                rt.presented("editor-pane").is_some()
                    && rt.presented("composer-attachments").is_some()
            );
            assert!(rt.presented("editor-footer").is_some());
            for action in ["editor-save-as", "editor-save", "editor-wrap"] {
                assert!(rt.presented(action).is_none());
            }
            assert!(
                rt.overflow_warnings().is_empty(),
                "{:?}",
                rt.overflow_warnings()
            );
            rt.click("input");
            rt.key(KeyEvent {
                key: Key::Text("本地修改".into()),
                mods: Default::default(),
            });
            settle(&mut rt);
            assert!(rt.state.ui.editor.unsaved(id));
            assert!(rt.state.app.composer.attachments[0].inline_text.is_none());
            rt.update(|root, tx| {
                root.ui.editor.docs.get_mut(&id).unwrap().upload_after = Some(Instant::now());
                poll(root, tx);
            });
            assert!(
                rt.state.app.composer.attachments[0]
                    .inline_text
                    .as_ref()
                    .unwrap()
                    .contains("本地修改")
            );
            assert!(rt.state.app.upload_queue.is_empty());
            rt.update(|root, tx| assert!(!guard_exit(root, tx, Exit::Desktop)));
            rt.update(|root, _| {
                adapter::end_temporary(root);
                root.app.nav.screen = Screen::Work;
                root.app.nav.work_scope_project_only = true;
                root.app.nav.work_project_id = Some("work-a".into());
                adapter::sync_selection(root);
            });
            settle(&mut rt);
            assert!(rt.state.ui.editor.unsaved(id));
            assert!(rt.state.app.composer.attachments.is_empty());
            rt.drop_files(vec![path.clone()], Some((240.0, 320.0)));
            settle(&mut rt);
            let wid = work_files(&rt.state)[0].draft_id;
            assert_ne!(wid, id);
            assert_eq!(rt.state.app.upload_queue.front().unwrap().0, wid);
            rt.update(|root, _| loaded_file(root, wid, file::load(&path)));
            settle(&mut rt);
            assert!(rt.presented("work-attachments").is_some());
            assert!(
                rt.overflow_warnings().is_empty(),
                "{:?}",
                rt.overflow_warnings()
            );
            let (_, payload) = rt.state.ui.editor.payload(wid).unwrap();
            assert!(
                !std::str::from_utf8(payload.bytes())
                    .unwrap()
                    .contains("本地修改")
            );
            rt.state.ui.new_work_title = TextEdit::new("甲项目");
            rt.state.ui.new_work_prompt = TextEdit::new("指令");
            rt.state.app.prefs.display.work_execution_tier = crate::api::dto::OrchestrationProfileKind::Boost;
            let _ = rt
                .state
                .ui
                .new_work_prompt
                .ime(&rune::Ime::Preedit("甲".into(), None, vec![]));
            rt.state.app.nav.work_project_id = Some("work-b".into());
            adapter::sync_selection(&mut rt.state);
            assert!(rt.state.ui.new_work_title.text.is_empty());
            assert!(rt.state.ui.new_work_prompt.text.is_empty());
            assert_eq!(
                rt.state.app.prefs.display.work_execution_tier,
                crate::api::dto::OrchestrationProfileKind::Boost
            );
            assert!(work_files(&rt.state).is_empty() && work_spec(&rt.state).is_none());
            rt.state.ui.new_work_prompt = TextEdit::new("指令乙");
            rt.state.app.nav.work_project_id = Some("work-a".into());
            adapter::sync_selection(&mut rt.state);
            assert_eq!(rt.state.ui.new_work_title.text, "甲项目");
            assert_eq!(rt.state.ui.new_work_prompt.text, "指令甲");
            assert_eq!(
                rt.state.app.prefs.display.work_execution_tier,
                crate::api::dto::OrchestrationProfileKind::Boost
            );
            assert_eq!(work_files(&rt.state)[0].draft_id, wid);
            assert!(!crate::ui::workdesk::drafts::can_copy(&rt.state));
            rt.update(|root, tx| {
                close(root, id, tx);
                poll(root, tx);
            });
            assert!(rt.state.ui.editor.unsaved(id));
            assert!(!rt.state.ui.editor.tabs.contains(&id));
            assert!(reopen(&mut rt.state));
            assert_eq!(rt.state.ui.editor.active, Some(id));
            assert!(rt.state.ui.editor.unsaved(id));
            rt.update(|root, tx| assert!(!guard_exit(root, tx, Exit::Desktop)));
        })
        .unwrap()
        .join()
        .unwrap_or_else(|err| std::panic::resume_unwind(err));
}
