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
pub(super) use workspace::{
    injection_drop_zone, pick_files, pick_folder, receiving, receiving_injection, search, terminal,
};

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::dto::WorkDispatchSpec;
use crate::app::{AttachmentDraft, RightTab, Screen, ToastKind};
use crate::ui::{Root, adapter, shell};
use rune::{TextEdit, Tx};
pub(super) use view::{retry_button, work_chips};
pub(super) use workspace::panel;
pub(in crate::ui) use terminal::{poll_work_commands, work_commands_view};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Space {
    Files,
    Search,
    #[default]
    Edit,
    Preview,
    Swarm,
    Terminal,
}

fn has_swarm(root: &Root) -> bool {
    root.app
        .selected_work()
        .is_some_and(|w| w.execution_tier == crate::api::dto::OrchestrationProfileKind::Swarm)
}

pub(in crate::ui) fn swarm_visible(root: &Root) -> bool {
    !root.app.prefs.right_collapsed
        && root.app.nav.right_tab == RightTab::Editor
        && root.ui.editor.space == Space::Swarm
        && has_swarm(root)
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
    seen_disk_change_epoch: u64,
    next_external_poll: Option<Instant>,
    external_checking: bool,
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
    disk_check: DiskCheck,
    upload_after: Option<Instant>,
    saving: bool,
    error: Option<String>,
    wrap: bool,
    preview: Option<rune::Image>,
    modified: bool,
    visible: bool,
    caret: (usize, usize),
    external_change: bool,
    external_dirty_check: bool,
    external_bypass_stamp: bool,
    /// Disk stamp observed when `external_change` was last raised (`Some(None)` means missing/non-file).
    external_pending_stamp: Option<Option<file::DiskStamp>>,
    /// Disk stamp explicitly dismissed via「继续编辑」so the banner does not re-pop every poll
    /// until the file changes again; `source.original` stays untouched for save CAS checks.
    dismissed_external_stamp: Option<Option<file::DiskStamp>>,
}

enum Buffer {
    Loading,
    Text {
        edit: TextEdit,
        saved: Arc<str>,
        source: file::Source,
    },
    Image(Arc<[u8]>),
    External(String),
    Failed(String),
}

#[derive(Default)]
struct DiskCheck {
    generation: u64,
    manual: bool,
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
    if !doc.scratch && doc.artifact.is_none() && matches!(doc.buffer, Buffer::Text { .. }) {
        doc.external_dirty_check = true;
    }
    shell::show_panel(root, RightTab::Editor);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileTarget {
    Chat,
    NewWork,
    Injection,
}

pub(super) fn register(root: &mut Root, id: u64, path: PathBuf, work: bool, temporary: bool) {
    let target = if work { FileTarget::NewWork } else { FileTarget::Chat };
    register_document(root, id, path, target, temporary, None);
}

pub(super) fn register_document(
    root: &mut Root,
    id: u64,
    path: PathBuf,
    target: FileTarget,
    temporary: bool,
    external_len: Option<u64>,
) {
    let background = target == FileTarget::Injection && crate::ui::workdesk::in_panel_conversation(root);
    let wrap = external_len.is_some() || path.extension().and_then(|v| v.to_str()).is_none_or(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "txt" | "md" | "markdown" | "log"
        )
    });
    let (kind, buffer) = if let Some(len) = external_len {
        let message = format!(
            "本地引用文件（{}）\n路径：{}\n未复制到资料库，避免占用双份空间。",
            crate::ui::tokens::human_bytes(len),
            path.display(),
        );
        ("xref", Buffer::External(message))
    } else {
        ("file", Buffer::Loading)
    };
    let editor = &mut root.ui.editor;
    editor.docs.insert(
        id,
        Document {
            backup: Default::default(),
            path,
            scratch: false,
            artifact: None,
            origin: format!("{kind}:{}", crate::api::client::idempotency_key()),
            locate: None,
            work: target != FileTarget::Chat,
            temporary,
            temporary_serial: temporary.then_some(root.app.nav.temporary_serial),
            buffer,
            revision: 0,
            panel_refresh: 0,
            disk_check: DiskCheck::default(),
            upload_after: None,
            saving: false,
            error: None,
            wrap,
            preview: None,
            modified: false,
            visible: background,
            caret: (1, 1),
            external_change: false,
            external_dirty_check: false,
            external_bypass_stamp: false,
            external_pending_stamp: None,
            dismissed_external_stamp: None,
        },
    );
    if background {
        editor.tabs.push(id);
        editor.active.get_or_insert(id);
    } else {
        show(root, id);
    }
    if external_len.is_none() {
        root.ui.editor.queued.push_back(id);
        pump_reads(root);
    }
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
            disk_check: DiskCheck::default(),
            upload_after: None,
            saving: false,
            error: None,
            wrap: true,
            preview: None,
            modified: true,
            visible: false,
            caret: (1, 1),
            external_change: false,
            external_dirty_check: false,
            external_bypass_stamp: false,
            external_pending_stamp: None,
            dismissed_external_stamp: None,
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
                disk_check: DiskCheck::default(),
                upload_after: None,
                saving: false,
                error: None,
                wrap,
                preview: None,
                modified: false,
                visible: false,
                caret: (1, 1),
                external_change: false,
                external_dirty_check: false,
                external_bypass_stamp: false,
                external_pending_stamp: None,
                dismissed_external_stamp: None,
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
                slot.byte_len = saved.len() as u64;
                if doc.temporary {
                    slot.inline_text = Some(saved.clone());
                    slot.uploading = false;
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
    Text(Arc<str>),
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
        if doc.temporary || doc.upload_after.is_some() || doc.disk_check.manual {
            return None;
        }
        let data = match &doc.buffer {
            Buffer::Text { edit, saved, .. } if !edit.is_composing() => {
                Payload::Text(if doc.modified { edit.text.as_str().into() } else { Arc::clone(saved) })
            }
            Buffer::Image(bytes) => Payload::Image(Arc::clone(bytes)),
            _ => return None,
        };
        Some((doc.revision, data))
    }

    pub(super) fn external_revision(&self, id: u64) -> Option<u64> {
        let doc = self.docs.get(&id)?;
        matches!(doc.buffer, Buffer::External(_)).then_some(doc.revision)
    }

    pub(super) fn updating(&self, file: &AttachmentDraft) -> bool {
        self.docs.get(&file.draft_id).is_some_and(|doc| {
            doc.disk_check.manual || (file.uploading && doc.revision != 0)
        })
    }

    pub(super) fn source_path(&self, id: u64) -> Option<&std::path::Path> {
        let doc = self.docs.get(&id)?;
        (!doc.scratch && !doc.dirty()).then_some(&doc.path)
    }

    pub(super) fn draft_key(&self, id: u64) -> Option<&str> {
        self.docs.get(&id)?.backup.key()
    }

    pub(super) fn current(&self, id: u64, revision: u64) -> bool {
        self.docs
            .get(&id)
            .is_some_and(|doc| doc.revision == revision)
    }

    pub(super) fn settled(&self, id: u64) -> bool {
        self.docs.get(&id).is_none_or(|doc| {
            !doc.disk_check.manual && doc.upload_after.is_none()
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

    #[cfg(all(test, debug_assertions))]
    pub(super) fn tab_count(&self) -> usize {
        self.tabs.len()
    }
}

const EXTERNAL_POLL_INTERVAL: Duration = Duration::from_millis(2500);

enum ExternalCheckOutcome {
    TouchOnly(Option<file::DiskStamp>),
    Changed(Option<file::DiskStamp>, Result<file::Loaded, String>),
}

/// Marks visible local text tabs for an immediate metadata check when the window regains focus.
pub(in crate::ui) fn window_focused(root: &mut Root, tx: &mut Tx) {
    let mut any = false;
    for doc in root.ui.editor.docs.values_mut() {
        if doc.visible
            && !doc.scratch
            && doc.artifact.is_none()
            && !doc.saving
            && matches!(doc.buffer, Buffer::Text { .. })
        {
            doc.external_dirty_check = true;
            any = true;
        }
    }
    if any {
        tx.request_poll();
    }
}

pub(super) fn reload_from_disk(root: &mut Root, id: u64, force: bool, tx: &mut Tx) {
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    if doc.scratch || doc.artifact.is_some() || doc.saving || doc.disk_check.manual {
        return;
    }
    // Manual check/reload supersedes any previous banner dismissal.
    doc.dismissed_external_stamp = None;
    let Buffer::Text { edit, source, .. } = &doc.buffer else {
        return;
    };
    if force && edit.is_composing() {
        root.app.toast(ToastKind::Info, "请先确认正在输入的文字，再重新加载。");
        return;
    }
    let path = doc.path.clone();
    let expected_revision = doc.revision;
    let prev_source = source.clone();
    doc.disk_check.generation = doc.disk_check.generation.wrapping_add(1);
    let generation = doc.disk_check.generation;
    doc.disk_check.manual = true;
    if rune::task::spawn("openo1-reload-document", move || {
        let observed_stamp = file::Source::read_disk_stamp(&path);
        let loaded = file::load(&path);
        let outcome = match loaded {
            Ok(file::Loaded::Text(next_source, _)) if !force && prev_source.matches_loaded(&next_source) => {
                ExternalCheckOutcome::TouchOnly(next_source.disk_stamp().cloned())
            }
            other => ExternalCheckOutcome::Changed(observed_stamp, other),
        };
        handle.update(move |root, tx| {
            let Some(doc) = root.ui.editor.docs.get_mut(&id) else { return };
            if doc.disk_check.generation != generation { return; }
            doc.disk_check.manual = false;
            apply_external_check(root, id, expected_revision, force, outcome);
            tx.request_poll();
        });
    })
    .is_err()
    {
        doc.disk_check.manual = false;
        root.app.toast(ToastKind::Warning, "无法启动文件重载任务。");
    } else {
        tx.request_poll();
    }
}

fn apply_external_check(
    root: &mut Root,
    id: u64,
    expected_revision: u64,
    force: bool,
    outcome: ExternalCheckOutcome,
) {
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    if doc.scratch || doc.artifact.is_some() || doc.saving {
        return;
    }
    if doc.revision != expected_revision && (force || matches!(&outcome, ExternalCheckOutcome::TouchOnly(_))) {
        doc.external_dirty_check = true;
        return;
    }
    match outcome {
        ExternalCheckOutcome::TouchOnly(stamp) => {
            if let Buffer::Text { source, .. } = &mut doc.buffer {
                source.set_stamp(stamp);
            }
            doc.external_pending_stamp = None;
            doc.dismissed_external_stamp = None;
            if force {
                doc.external_change = false;
            }
        }
        ExternalCheckOutcome::Changed(observed_stamp, Ok(file::Loaded::Text(next_source, next_text))) => {
            let is_composing =
                matches!(&doc.buffer, Buffer::Text { edit, .. } if edit.is_composing());
            let can_replace = if force {
                !is_composing
            } else {
                !doc.dirty() && doc.revision == expected_revision
            };
            if !can_replace {
                let effective_stamp = next_source.disk_stamp().cloned().or(observed_stamp);
                if !force && doc.dismissed_external_stamp.as_ref() == Some(&effective_stamp) {
                    return;
                }
                doc.external_pending_stamp = Some(effective_stamp);
                doc.external_change = true;
                return;
            }
            let saved: Arc<str> = next_text.as_str().into();
            if let Buffer::Text {
                edit,
                saved: old_saved,
                source,
            } = &mut doc.buffer
            {
                let prev_anchor = edit.anchor;
                let prev_focus = edit.focus;
                let prev_focused = edit.focused;
                let mut next_edit = TextEdit::new(next_text);
                let new_anchor = next_edit
                    .text
                    .floor_char_boundary(prev_anchor.min(next_edit.text.len()));
                let new_focus = next_edit
                    .text
                    .floor_char_boundary(prev_focus.min(next_edit.text.len()));
                next_edit.set_selection(new_anchor, new_focus);
                next_edit.focused = prev_focused;
                *edit = next_edit;
                *old_saved = saved;
                *source = next_source;
            } else {
                return;
            }
            let name = doc.name();
            doc.modified = false;
            doc.external_change = false;
            doc.external_pending_stamp = None;
            doc.dismissed_external_stamp = None;
            doc.error = None;
            doc.revision = doc.revision.wrapping_add(1);
            doc.update_caret();
            if !doc.temporary {
                doc.backup.schedule(true);
            }
            root.ui.editor.drafts.closed.retain(|prev| *prev != id);
            if root.ui.editor.active == Some(id) {
                root.ui.editor.proposal = None;
            }
            if refresh_attachment(&mut root.app, id, doc, None) {
                adapter::persist_attachment(root, id);
            }
            root.app.toast(
                ToastKind::Info,
                if force {
                    format!("已重新加载 {name}")
                } else {
                    format!("已随磁盘更新重载 {name}")
                },
            );
        }
        ExternalCheckOutcome::Changed(observed_stamp, Ok(file::Loaded::Image(_, _))) => {
            if !force && doc.dismissed_external_stamp.as_ref() == Some(&observed_stamp) {
                return;
            }
            doc.external_pending_stamp = Some(observed_stamp);
            doc.external_change = true;
        }
        ExternalCheckOutcome::Changed(observed_stamp, Err(err)) => {
            if doc.dirty() {
                if !force && doc.dismissed_external_stamp.as_ref() == Some(&observed_stamp) {
                    return;
                }
                doc.external_pending_stamp = Some(observed_stamp);
                doc.external_change = true;
            } else if force {
                root.app
                    .toast(ToastKind::Warning, format!("无法重新加载：{err}"));
            } else {
                doc.error = Some(format!("原文件已变化或无法读取：{err}"));
            }
        }
    }
}

fn pump_external_checks(root: &mut Root, tx: &mut Tx) -> bool {
    let Some(handle) = root.ui.handle.clone() else {
        return false;
    };
    let now = Instant::now();
    let epoch = root.app.disk_change_epoch;
    let editor_visible = !root.app.prefs.right_collapsed
        && root.app.nav.right_tab == RightTab::Editor
        && root.ui.editor.space == Space::Edit;

    let ed = &mut root.ui.editor;
    let epoch_bumped = epoch != ed.seen_disk_change_epoch;
    if epoch_bumped {
        ed.seen_disk_change_epoch = epoch;
        for doc in ed.docs.values_mut() {
            if doc.visible
                && !doc.scratch
                && doc.artifact.is_none()
                && !doc.saving
                && matches!(doc.buffer, Buffer::Text { .. })
            {
                doc.external_dirty_check = true;
                // Tool completions / turn ends bypass the mtime+size shortcut so
                // same-tick, same-length writes are never missed.
                doc.external_bypass_stamp = true;
            }
        }
    }

    let due_periodic = editor_visible
        && ed.next_external_poll.is_none_or(|due| due <= now);
    if due_periodic {
        ed.next_external_poll = Some(now + EXTERNAL_POLL_INTERVAL);
        for doc in ed.docs.values_mut() {
            if doc.visible
                && !doc.scratch
                && doc.artifact.is_none()
                && !doc.saving
                && matches!(doc.buffer, Buffer::Text { .. })
            {
                doc.external_dirty_check = true;
            }
        }
    }

    if editor_visible
        && let Some(due) = ed.next_external_poll
        && due > now
    {
        tx.wake_after(due - now);
    }

    if ed.external_checking {
        return false;
    }

    let mut targets = Vec::new();
    for (&id, doc) in &mut ed.docs {
        if !doc.external_dirty_check {
            continue;
        }
        doc.external_dirty_check = false;
        let bypass_stamp = std::mem::take(&mut doc.external_bypass_stamp);
        if !doc.visible || doc.scratch || doc.artifact.is_some() || doc.saving || doc.disk_check.manual {
            continue;
        }
        if let Buffer::Text { source, .. } = &doc.buffer {
            targets.push((id, doc.path.clone(), doc.revision, doc.disk_check.generation, source.clone(), bypass_stamp));
        }
    }
    if targets.is_empty() {
        return false;
    }

    ed.external_checking = true;
    let spawned = rune::task::spawn("openo1-check-external", move || {
        let mut results = Vec::new();
        for (id, path, revision, generation, prev_source, bypass_stamp) in targets {
            let current_stamp = file::Source::read_disk_stamp(&path);
            let stamp_matches = !bypass_stamp
                && current_stamp.is_some()
                && prev_source.disk_stamp().is_some()
                && current_stamp.as_ref() == prev_source.disk_stamp();
            if stamp_matches {
                continue;
            }
            let outcome = match file::load(&path) {
                Ok(file::Loaded::Text(next_source, _))
                    if prev_source.matches_loaded(&next_source) =>
                {
                    ExternalCheckOutcome::TouchOnly(next_source.disk_stamp().cloned())
                }
                other => ExternalCheckOutcome::Changed(current_stamp, other),
            };
            results.push((id, revision, generation, outcome));
        }
        handle.update(move |root, tx| {
            root.ui.editor.external_checking = false;
            for (id, revision, generation, outcome) in results {
                if root.ui.editor.docs.get(&id).is_some_and(|doc| doc.disk_check.generation == generation) {
                    apply_external_check(root, id, revision, false, outcome);
                }
            }
            tx.request_poll();
        });
    });
    if spawned.is_err() {
        root.ui.editor.external_checking = false;
        return false;
    }
    true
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
    if refresh_attachment(&mut root.app, id, doc, Some(tx)) {
        adapter::persist_attachment(root, id);
    }
}

fn refresh_attachment(
    app: &mut crate::app::AppState,
    id: u64,
    doc: &mut Document,
    tx: Option<&mut Tx>,
) -> bool {
    if app.works.injections.invalidate_file(id) {
        app.toast(ToastKind::Info, "文件已修改，已取消旧版本的全文选择。上传完成后可重新添加。");
    }
    let Some(slot) = app.attachment_mut(id) else { return false };
    let Buffer::Text { edit, saved, .. } = &doc.buffer else { return false };
    slot.uploading = true;
    let invalidated = slot.artifact_id.take().is_some();
    slot.inline_text = None;
    slot.error = None;
    slot.byte_len = edit.text.len() as u64;
    doc.upload_after = None;
    if let Some(tx) = tx {
        let delay = Duration::from_millis(if doc.temporary { 120 } else { 450 });
        doc.upload_after = Some(Instant::now() + delay);
        tx.wake_after(delay);
        tx.request_poll();
    } else if doc.temporary {
        slot.inline_text = Some(Arc::clone(saved));
        slot.uploading = false;
    } else if !app.upload_queue.iter().any(|(queued, _)| *queued == id) {
        app.upload_queue.push_back((id, doc.path.clone()));
    }
    invalidated && !doc.temporary
}

fn can_retry(doc: &Document) -> bool {
    !doc.temporary && !doc.disk_check.manual
        && matches!(doc.buffer, Buffer::Text { .. } | Buffer::Image(_) | Buffer::External(_))
}

fn retry_upload(root: &mut Root, id: u64, selection: Option<u64>) {
    let Some(doc) = root.ui.editor.docs.get(&id).filter(|doc| can_retry(doc)) else { return };
    let files = if let Some(selection) = selection {
        if !root.app.injection_target(selection) { return; }
        &root.app.works.injections.active.uploads[..]
    } else if doc.work {
        work_files(root)
    } else {
        &root.app.composer.attachments[..]
    };
    if !files.iter().any(|a| a.draft_id == id && !a.uploading && a.error.is_some()) {
        return;
    }
    let Some(file) = root.app.attachment_mut(id) else { return };
    file.error = None;
    file.uploading = true;
    if !root.app.upload_queue.iter().any(|(queued, _)| *queued == id) {
        root.app.upload_queue.push_back((id, doc.path.clone()));
    }
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let mut changed = pump_reads(root);
    if root.ui.editor.space == Space::Swarm && !has_swarm(root) {
        root.ui.editor.space = Space::Edit;
        changed = true;
    }
    changed |= pump_external_checks(root, tx);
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
    if doc.saving || doc.disk_check.manual || ((doc.scratch || !doc.dirty()) && copy_to.is_none()) {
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
    doc.disk_check.generation = doc.disk_check.generation.wrapping_add(1);
    doc.saving = true;
    doc.error = None;
    if rune::task::spawn("openo1-save-document", move || {
        let result = source.save(&path, &text, copy);
        handle.update(move |root, tx| {
            let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
                return;
            };
            doc.saving = false;
            let next_doc_path = path.clone();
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
                    doc.path = next_doc_path;
                    doc.scratch = false;
                    doc.artifact = None;
                    doc.external_change = false;
                    doc.external_pending_stamp = None;
                    doc.dismissed_external_stamp = None;
                    doc.error = None;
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
            && root.ui.editor.settled(file.draft_id)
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
    if root.app.nav.screen == Screen::Work {
        pick_work_files(root, tx, workspace::Owner::new(root));
    }
}

pub(super) fn choose_injection_files(root: &mut Root, selection: u64, tx: &mut Tx) {
    if let Some(owner) = workspace::Owner::injection(root, selection) {
        pick_work_files(root, tx, owner);
    }
}

fn pick_work_files(root: &mut Root, tx: &mut Tx, owner: workspace::Owner) {
    let daemon = root.app.conn.daemon_generation;
    tx.open_files(
        rune::FileDialogOptions {
            title: "添加任务文件".into(),
            ..Default::default()
        },
        move |root: &mut Root, result, _| match result {
            Ok(Some(paths)) if owner.matches(root) && root.app.conn.daemon_generation == daemon => {
                owner.attach(root, &paths)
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

#[cfg(test)]
pub(super) fn reload_test_text(root: &mut Root, id: u64, text: &str) {
    let load = |s: &str| Ok(file::Loaded::Text(file::Source::scratch(), s.into()));
    loaded_file(root, id, load("初版"));
    apply_external_check(root, id, 0, false, ExternalCheckOutcome::Changed(None, load(text)));
}

#[cfg(test)]
#[test]
fn reloaded_attachment_replaces_ready_snapshot_and_revokes_work_selection() {
    use crate::app::work::injection::SelectedFile;

    let mut root = Root::new();
    let id = root.app.next_operation();
    let mut file = AttachmentDraft {
        draft_id: id, name: "集合计划.txt".into(), mime: "text/plain".into(),
        artifact_id: Some("old".into()), inline_text: None, byte_len: 6,
        width: None, height: None, uploading: false, error: None,
    };
    let path = PathBuf::from(&file.name);
    register(&mut root, id, path.clone(), false, false);
    let load = |s: &str| Ok(file::Loaded::Text(file::Source::scratch(), s.into()));
    loaded_file(&mut root, id, load("北门"));
    root.app.works.injections.active.files.push(SelectedFile {
        draft_id: id, selection_id: 9, artifact_id: "old".into(),
        name: file.name.clone(), byte_len: file.byte_len,
    });
    root.app.composer.attachments.push(file.clone());
    let change = |s| ExternalCheckOutcome::Changed(None, load(s));
    apply_external_check(&mut root, id, 0, false, change("南门"));
    assert!(!ready(&root, &root.app.composer.attachments));
    assert!(root.app.composer.attachments[0].artifact_id.is_none());
    assert!(root.app.works.injections.active.files.is_empty());
    assert_eq!(root.app.upload_queue.len(), 1);
    let (rev, pending) = root.ui.editor.payload(id).unwrap();
    assert_eq!(pending.bytes(), "南门".as_bytes());
    apply_external_check(&mut root, id, rev, false, change("改在东门"));
    assert!(!root.ui.editor.current(id, rev));
    assert_eq!(root.app.upload_queue.len(), 1);
    assert_eq!(root.app.composer.attachments[0].byte_len, "改在东门".len() as u64);
    assert_eq!(pending.bytes(), "南门".as_bytes());
    root.app.upload_queue.clear();
    crate::app::apply::upload(&mut root.app, id, Err(crate::api::ApiError::Invalid("失败".into())));
    assert!(!ready(&root, &root.app.composer.attachments));
    retry_upload(&mut root, id, None);
    retry_upload(&mut root, id, None);
    assert_eq!(root.app.upload_queue.len(), 1);
    assert!(root.app.pending_attachment(id).unwrap().error.is_none());
    apply_external_check(&mut root, id, rev, true, change("过期重载"));
    assert_eq!(root.ui.editor.payload(id).unwrap().1.bytes(), "改在东门".as_bytes());

    let id = root.app.next_operation();
    file.draft_id = id;
    file.artifact_id = None;
    file.inline_text = Some("北门".into());
    root.app.composer.attachments = vec![file];
    root.app.upload_queue.clear();
    register(&mut root, id, path, false, true);
    loaded_file(&mut root, id, load("北门"));
    apply_external_check(&mut root, id, 0, false, change("南门"));
    assert_eq!(root.app.composer.attachments[0].inline_text.as_deref(), Some("南门"));
    assert!(ready(&root, &root.app.composer.attachments));
    assert!(root.app.upload_queue.is_empty());
}

#[cfg(test)]
#[test]
fn external_disk_change_auto_reloads_clean_and_protects_dirty_buffers() {
    let dir = std::env::temp_dir().join(format!("openo1-ext-{}", crate::api::client::idempotency_key()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("note.md");
    std::fs::write(&path, "第一行很长很长\n第二行很长很长\n第三行").unwrap();

    let mut root = Root::new();
    let id = 1u64;
    register(&mut root, id, path.clone(), false, false);
    loaded_file(&mut root, id, file::load(&path));
    let initial_rev = root.ui.editor.docs.get(&id).unwrap().revision;
    if let Buffer::Text { edit, .. } = &mut root.ui.editor.docs.get_mut(&id).unwrap().buffer {
        let end = edit.text.len();
        edit.set_selection(end, end);
        edit.focused = true;
    }

    // 1. Clean buffer auto-reloads, preserves keyboard focus, and clamps caret safely when the file shrinks.
    std::fs::write(&path, "短").unwrap();
    let stamp1 = file::Source::read_disk_stamp(&path);
    let reloaded = file::load(&path).unwrap();
    apply_external_check(&mut root, id, initial_rev, false, ExternalCheckOutcome::Changed(stamp1, Ok(reloaded)));
    let doc = root.ui.editor.docs.get(&id).unwrap();
    assert!(!doc.external_change);
    assert!(!doc.dirty());
    let Buffer::Text { edit, saved, source } = &doc.buffer else { panic!() };
    assert_eq!(edit.text, "短");
    assert_eq!(saved.as_ref(), "短");
    assert_eq!(edit.focus, "短".len());
    assert!(edit.focused);
    let saved_rev = doc.revision;
    assert_ne!(saved_rev, initial_rev);
    // Baseline source matches the new file so a subsequent save succeeds.
    assert!(source.clone().save(&path, "短+", false).is_ok());

    // 2. Touch-only updates stamp without triggering external_change.
    let loaded_same = file::load(&path).unwrap();
    let file::Loaded::Text(touch_src, _) = loaded_same else { panic!() };
    apply_external_check(
        &mut root,
        id,
        saved_rev,
        false,
        ExternalCheckOutcome::TouchOnly(touch_src.disk_stamp().cloned()),
    );
    assert!(!root.ui.editor.docs.get(&id).unwrap().external_change);

    // 3. Stale revision (user started typing while worker read disk) refuses silent overwrite.
    std::fs::write(&path, "外部更新A").unwrap();
    let stamp_a = file::Source::read_disk_stamp(&path);
    apply_external_check(
        &mut root,
        id,
        saved_rev.wrapping_sub(1),
        false,
        ExternalCheckOutcome::Changed(stamp_a, Ok(file::load(&path).unwrap())),
    );
    assert!(root.ui.editor.docs.get(&id).unwrap().external_change);

    // 4. Dirty buffer never gets overwritten silently.
    {
        let doc = root.ui.editor.docs.get_mut(&id).unwrap();
        doc.modified = true;
        doc.external_change = false;
        doc.external_pending_stamp = None;
        doc.dismissed_external_stamp = None;
        if let Buffer::Text { edit, .. } = &mut doc.buffer {
            *edit = TextEdit::new("用户未保存编辑");
        }
    }
    let dirty_rev = root.ui.editor.docs.get(&id).unwrap().revision;
    std::fs::write(&path, "外部更新B").unwrap();
    let stamp_b = file::Source::read_disk_stamp(&path);
    apply_external_check(
        &mut root,
        id,
        dirty_rev,
        false,
        ExternalCheckOutcome::Changed(stamp_b.clone(), Ok(file::load(&path).unwrap())),
    );
    let doc = root.ui.editor.docs.get(&id).unwrap();
    assert!(doc.external_change);
    assert!(doc.dirty());
    let Buffer::Text { edit, .. } = &doc.buffer else { panic!() };
    assert_eq!(edit.text, "用户未保存编辑");

    // 4b. Dismissing the banner via「继续编辑」suppresses re-alerting for the same stamp,
    //     while a subsequent external change re-raises the banner.
    {
        let doc = root.ui.editor.docs.get_mut(&id).unwrap();
        doc.external_change = false;
        doc.dismissed_external_stamp = doc.external_pending_stamp.clone();
    }
    apply_external_check(
        &mut root,
        id,
        dirty_rev,
        false,
        ExternalCheckOutcome::Changed(stamp_b, Ok(file::load(&path).unwrap())),
    );
    assert!(!root.ui.editor.docs.get(&id).unwrap().external_change);
    std::fs::write(&path, "外部更新B2 — 更长").unwrap();
    let stamp_b2 = file::Source::read_disk_stamp(&path);
    apply_external_check(
        &mut root,
        id,
        dirty_rev,
        false,
        ExternalCheckOutcome::Changed(stamp_b2.clone(), Ok(file::load(&path).unwrap())),
    );
    assert!(root.ui.editor.docs.get(&id).unwrap().external_change);

    // 5. Explicit force reload replaces buffer, clears dirty, external_change & dismissal.
    apply_external_check(
        &mut root,
        id,
        dirty_rev,
        true,
        ExternalCheckOutcome::Changed(stamp_b2, Ok(file::load(&path).unwrap())),
    );
    let doc = root.ui.editor.docs.get(&id).unwrap();
    assert!(!doc.external_change);
    assert!(doc.dismissed_external_stamp.is_none());
    assert!(!doc.dirty());
    let Buffer::Text { edit, saved, .. } = &doc.buffer else { panic!() };
    assert_eq!(edit.text, "外部更新B2 — 更长");
    assert_eq!(saved.as_ref(), "外部更新B2 — 更长");

    // 6. Active IME composition protects even a non-dirty buffer.
    if let Buffer::Text { edit, .. } = &mut root.ui.editor.docs.get_mut(&id).unwrap().buffer {
        let _ = edit.ime(&rune::Ime::Preedit("zhong".into(), None, vec![]));
    }
    let ime_rev = root.ui.editor.docs.get(&id).unwrap().revision;
    std::fs::write(&path, "外部更新C").unwrap();
    let stamp_c = file::Source::read_disk_stamp(&path);
    apply_external_check(
        &mut root,
        id,
        ime_rev,
        true,
        ExternalCheckOutcome::Changed(stamp_c, Ok(file::load(&path).unwrap())),
    );
    assert!(root.ui.editor.docs.get(&id).unwrap().external_change);
    let _ = std::fs::remove_dir_all(&dir);
}
