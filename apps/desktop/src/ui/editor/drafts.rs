//! Local hot-exit buffers. Only an explicit user save may change a source
//! file. One ordered writer handles idle snapshots, removals and shutdown.
use super::{Buffer, Document, Root, TextEdit, ToastKind, Tx, file};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct State {
    pub(super) closed: Vec<u64>,
    pub(super) list: bool,
    pub(super) confirm_remove: Option<u64>,
    writer: Option<rune::task::Queue<Job>>,
    busy: Option<u64>,
    exit: Option<Exit>,
}

#[derive(Clone, Copy)]
pub(crate) enum Exit {
    Desktop,
    #[cfg(windows)]
    WithService,
}

#[derive(Default)]
pub(super) struct Backup {
    key: Option<String>,
    pub(super) due: Option<Instant>,
    pub(super) error: bool,
    pub(super) backed: bool,
    pub(super) removing: bool,
}

impl Backup {
    pub(super) fn schedule(&mut self, immediate: bool) {
        self.due = Some(
            Instant::now()
                + if immediate {
                    Duration::ZERO
                } else {
                    Duration::from_millis(450)
                },
        );
        self.backed = false;
    }

    pub(super) fn retained(&self) -> bool {
        self.due.is_some() || self.key.is_some()
    }

    pub(super) fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

#[derive(Deserialize, Serialize)]
struct Header {
    path: PathBuf,
    baseline: Option<String>,
    caret: usize,
    visible: bool,
    wrap: bool,
}

struct Snapshot {
    path: PathBuf,
    source: Option<file::Source>,
    text: String,
    caret: usize,
    visible: bool,
    wrap: bool,
}

struct Job {
    id: u64,
    key: String,
    snapshot: Option<Snapshot>,
    cleanup: Option<Arc<rune::QuitCleanup>>,
}

fn directory() -> io::Result<PathBuf> {
    crate::api::discovery::home_dir()
        .map(|home| home.join("editor-drafts"))
        .map_err(|_| io::Error::other("本机数据目录不可用"))
}

fn store(dir: &Path, key: &str, snapshot: Option<Snapshot>) -> io::Result<()> {
    let path = dir.join(format!("{key}.draft"));
    let Some(s) = snapshot else {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    };
    std::fs::create_dir_all(dir)?;
    let header = Header {
        path: s.path,
        baseline: s.source.map(|source| source.fingerprint()),
        caret: s.caret,
        visible: s.visible,
        wrap: s.wrap,
    };
    let tmp = dir.join(format!("{}.tmp", crate::api::client::idempotency_key()));
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = (|| {
        let header = serde_json::to_vec(&header)?;
        file.write_all(&header)?;
        file.write_all(b"\n")?;
        file.write_all(s.text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

struct Restored {
    key: String,
    header: Header,
    text: String,
    disk: Option<(file::Source, String)>,
}

fn load(path: &Path) -> io::Result<Option<Restored>> {
    let key = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|k| {
            k.starts_with("o1desk-") && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or(io::ErrorKind::InvalidData)?
        .to_owned();
    let mut file = io::BufReader::new(std::fs::File::open(path)?);
    let mut header = String::new();
    file.read_line(&mut header)?;
    let header: Header = serde_json::from_str(&header)?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let disk = match &header.baseline {
        Some(hash) if header.path.is_absolute() => match file::load(&header.path) {
            Ok(file::Loaded::Text(_, current)) if current == text => {
                // A completed explicit save can outlive its UI callback.
                std::fs::remove_file(path)?;
                return Ok(None);
            }
            Ok(file::Loaded::Text(source, original)) if source.fingerprint() == *hash => {
                Some((source, original))
            }
            _ => None,
        },
        _ => None,
    };
    Ok(Some(Restored {
        key,
        header,
        text,
        disk,
    }))
}

fn restore_one(root: &mut Root, snapshot: Restored) {
    let Restored {
        key,
        header,
        text,
        disk,
    } = snapshot;
    // Startup file arguments and restored buffers arrive on different workers.
    // Never substitute a private draft for an attachment the user just added.
    let occupied = disk.as_ref().is_some_and(|(source, _)| {
        root.ui.editor.docs.values().any(|doc| {
            if doc.temporary || doc.scratch {
                return false;
            }
            let same_path = super::panels::local_path(&doc.path)
                == super::panels::local_path(&header.path);
            same_path || matches!(&doc.buffer, Buffer::Text { source: other, .. } if source.same_file(other))
        })
    });
    let id = root.app.next_operation();
    let ed = &mut root.ui.editor;
    let mut edit = TextEdit::new(text);
    let pos = edit
        .text
        .floor_char_boundary(header.caret.min(edit.text.len()));
    edit.set_caret(pos);
    let disk = disk.filter(|_| !occupied);
    let scratch = disk.is_none();
    let conflict = scratch && header.baseline.is_some();
    let (source, saved) = disk.unwrap_or_else(|| (file::Source::scratch(), String::new()));
    let visible = header.visible;
    let path = if scratch {
        let name = header
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if conflict {
            PathBuf::from(format!("恢复的草稿 · {name}"))
        } else {
            PathBuf::from(name.as_ref())
        }
    } else {
        header.path
    };
    let mut doc = Document {
        path,
        scratch,
        artifact: None,
        origin: format!("file:{}", crate::api::client::idempotency_key()),
        locate: None,
        work: false,
        temporary: false,
        temporary_serial: None,
        buffer: Buffer::Text {
            edit,
            saved: saved.into(),
            source,
        },
        revision: 0,
        panel_refresh: 0,
        disk_check: Default::default(),
        upload_after: None,
        saving: false,
        wrap: header.wrap,
        error: conflict.then(|| {
            if occupied {
                "同一文件已有另一份编辑稿，这份草稿已独立恢复。".into()
            } else {
                "原文件已变化或不可用。草稿已独立恢复，原文件保持不变。".into()
            }
        }),
        preview: None,
        modified: true,
        visible,
        caret: (1, 1),
        external_change: false,
        external_dirty_check: false,
        external_bypass_stamp: false,
        external_pending_stamp: None,
        dismissed_external_stamp: None,
        backup: Backup {
            key: Some(key),
            backed: true,
            ..Default::default()
        },
    };
    doc.update_caret();
    ed.docs.insert(id, doc);
    if visible {
        ed.tabs.push(id);
        ed.active.get_or_insert(id);
    } else {
        ed.drafts.closed.push(id);
    }
}

pub(crate) fn restore(root: &mut Root) {
    if root.app.is_preview() {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let _ = rune::task::spawn("openo1-restore-drafts", move || {
        let Ok(dir) = directory() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths = entries
            .flatten()
            .filter(|e| {
                e.path().extension().is_some_and(|s| s == "draft")
                    && e.file_type().is_ok_and(|t| t.is_file())
            })
            .map(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.path()))
            .collect::<Vec<_>>();
        paths.sort_unstable();
        for (_, path) in paths {
            match load(&path) {
                Ok(Some(snapshot)) => handle.update(move |root, tx| {
                    restore_one(root, snapshot);
                    tx.request_poll();
                }),
                Ok(None) => {}
                Err(_) => handle.update(|root, _| {
                    root.app.toast(
                        ToastKind::Warning,
                        "有一份本地草稿无法读取，原稿仍保存在数据目录。",
                    );
                }),
            }
        }
    });
}

fn job(id: u64, doc: &mut Document, cleanup: Option<Arc<rune::QuitCleanup>>) -> Option<Job> {
    doc.backup.due = None;
    if doc.temporary || doc.artifact.is_some() {
        return None;
    }
    let Buffer::Text { edit, source, .. } = &doc.buffer else {
        return None;
    };
    let snapshot = if doc.dirty() && !doc.backup.removing {
        Some(Snapshot {
            path: doc.path.clone(),
            source: (!doc.scratch).then(|| source.clone()),
            text: edit.text.clone(),
            caret: edit.focus,
            visible: doc.visible,
            wrap: doc.wrap,
        })
    } else {
        doc.backup.key.as_ref()?;
        None
    };
    let key = doc
        .backup
        .key
        .get_or_insert_with(crate::api::client::idempotency_key)
        .clone();
    Some(Job {
        id,
        key,
        snapshot,
        cleanup,
    })
}

fn submit(state: &mut State, handle: rune::AppHandle<Root>, job: Job) -> bool {
    let writer = state.writer.get_or_insert_with(|| {
        rune::task::queue("openo1-editor-drafts", move |job: Job| {
            let Job {
                id,
                key,
                snapshot,
                cleanup,
            } = job;
            if id == 0 && key.is_empty() {
                return std::ops::ControlFlow::Continue(());
            }
            let keeping = snapshot.is_some();
            let result = directory().and_then(|dir| store(&dir, &key, snapshot));
            if cleanup.is_none() {
                handle.update(move |root, tx| {
                    let ed = &mut root.ui.editor;
                    ed.drafts.busy = None;
                    if let Some(doc) = ed.docs.get_mut(&id) {
                        doc.backup.error = result.is_err();
                        doc.backup.backed = result.is_ok() && keeping && doc.backup.due.is_none();
                        if !keeping && result.is_ok() {
                            doc.backup.key = None;
                        }
                        if !keeping && result.is_ok() && doc.backup.removing {
                            forget(root, id);
                        } else if result.is_err() && doc.backup.due.is_none() {
                            doc.backup.removing = false;
                            failed(root, id, keeping);
                        }
                    }
                    tx.request_poll();
                });
            }
            drop(cleanup);
            std::ops::ControlFlow::Continue(())
        })
    });
    if writer.send(job).is_err() {
        state.writer = None;
        return false;
    }
    true
}

fn failed(root: &mut Root, id: u64, keeping: bool) {
    let exiting = root.ui.editor.drafts.exit.take().is_some();
    if exiting && keeping {
        super::show(root, id);
    }
    if exiting && let Some(handle) = &root.ui.handle {
        handle.open();
    }
    root.app.toast(
        ToastKind::Error,
        if keeping {
            "草稿备份失败，修改仍在编辑器里。请检查磁盘空间和写入权限。"
        } else {
            "未能清理本地草稿，请检查数据目录的写入权限。"
        },
    );
}

pub(super) fn removable(root: &Root, id: u64) -> bool {
    root.ui
        .editor
        .docs
        .get(&id)
        .is_some_and(|doc| !doc.visible && !doc.saving && !doc.backup.removing && doc.dirty())
        && !root.app.attachments().any(|a| a.draft_id == id)
        && !crate::ui::adapter::first_turn_has_file(&root.ui.first_turn, id)
}

fn forget(root: &mut Root, id: u64) {
    let editor = &mut root.ui.editor;
    editor.drafts.closed.retain(|&key| key != id);
    editor.docs.remove(&id);
    if editor.drafts.closed.is_empty() {
        editor.drafts.list = false;
    }
}

pub(super) fn remove(root: &mut Root, id: u64, tx: &mut Tx) {
    if !removable(root, id) {
        return;
    }
    let ed = &mut root.ui.editor;
    if ed.drafts.confirm_remove != Some(id) {
        ed.drafts.confirm_remove = Some(id);
        return;
    }
    ed.drafts.confirm_remove = None;
    let Some(doc) = ed.docs.get_mut(&id) else {
        return;
    };
    if doc.backup.key.is_none() {
        forget(root, id);
    } else {
        // Serialize deletion after a write that may already be running.
        doc.backup.removing = true;
        doc.backup.schedule(true);
        tx.request_poll();
    }
}

/// A normal exit waits asynchronously for the final acknowledgement. A failure
/// keeps the editor alive, even if it occurs just after the user clicked Quit.
pub(crate) fn guard_exit(root: &mut Root, tx: &mut Tx, exit: Exit) -> bool {
    super::preview::stop(root);
    if root.app.is_preview() || root.ui.handle.is_none() {
        return false;
    }
    let mut committed = Vec::new();
    for (&id, doc) in &mut root.ui.editor.docs {
        if let Buffer::Text { edit, .. } = &mut doc.buffer
            && edit.finish_composition()
        {
            committed.push(id);
        }
    }
    for id in committed {
        super::changed(root, id, tx);
    }
    let ed = &mut root.ui.editor;
    let mut pending = ed.drafts.busy.is_some();
    for (&id, doc) in &mut ed.docs {
        pending |= doc.saving;
        if doc.temporary || doc.artifact.is_some() {
            continue;
        }
        if doc.backup.due.is_some()
            || (ed.drafts.busy != Some(id)
                && ((doc.dirty() && !doc.backup.backed) || doc.backup.error))
        {
            doc.backup.schedule(true);
            pending = true;
        }
    }
    if pending {
        ed.drafts.exit.get_or_insert(exit);
        tx.request_poll();
    } else {
        ed.drafts.exit = None;
    }
    pending
}

// One copy in flight across the editor. Rapid typing updates only a deadline.
pub(super) fn poll(root: &mut Root, tx: &mut Tx) {
    if root.app.is_preview() {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let ed = &mut root.ui.editor;
    if ed.drafts.busy.is_some() {
        return;
    }
    let now = Instant::now();
    let mut pending = false;
    for (&id, doc) in &mut ed.docs {
        pending |= doc.saving;
        let Some(due) = doc.backup.due else {
            continue;
        };
        if due > now && ed.drafts.exit.is_none() {
            tx.wake_after(due - now);
            pending = true;
            continue;
        }
        if let Buffer::Text { edit, .. } = &doc.buffer
            && edit.is_composing()
        {
            doc.backup.schedule(false);
            tx.wake_after(Duration::from_millis(450));
            pending = true;
            continue;
        }
        if let Some(job) = job(id, doc, None) {
            let keeping = job.snapshot.is_some();
            if submit(&mut ed.drafts, handle, job) {
                ed.drafts.busy = Some(id);
            } else {
                doc.backup.error = true;
                doc.backup.removing = false;
                failed(root, id, keeping);
                tx.request_poll();
            }
            return;
        }
    }
    if !pending && let Some(exit) = ed.drafts.exit.take() {
        match exit {
            Exit::Desktop => handle.request_quit(),
            #[cfg(windows)]
            Exit::WithService => crate::service_control::quit(root, tx),
        }
    }
}

pub(in crate::ui) fn flush(root: &mut Root, cleanup: &Arc<rune::QuitCleanup>) {
    if root.app.is_preview() {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let ed = &mut root.ui.editor;
    for (&id, doc) in &mut ed.docs {
        if !doc.temporary
            && doc.artifact.is_none()
            && (doc.backup.due.is_some() || doc.backup.error || !doc.backup.backed && doc.dirty())
            && let Some(job) = job(id, doc, Some(cleanup.clone()))
        {
            submit(&mut ed.drafts, handle.clone(), job);
        }
    }
    // The barrier must also follow in-flight removals of saved buffers.
    if let Some(writer) = &ed.drafts.writer {
        let _ = writer.send(Job {
            id: 0,
            key: String::new(),
            snapshot: None,
            cleanup: Some(cleanup.clone()),
        });
    }
}

pub(in crate::ui) fn reopen(root: &mut Root) -> bool {
    let ed = &mut root.ui.editor;
    if let Some(id) = ed
        .drafts
        .closed
        .iter()
        .rev()
        .copied()
        .find(|id| ed.docs.get(id).is_some_and(|doc| !doc.backup.removing))
    {
        super::show(root, id);
        return true;
    }
    false
}

#[cfg(test)]
#[test]
fn editor_drafts_survive_restart_and_keep_external_changes() {
    let dir = std::env::temp_dir().join(crate::api::client::idempotency_key());
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("核对.md");
    let original = "第一行\r\n第二行";
    std::fs::write(&path, original).unwrap();
    let file::Loaded::Text(source, _) = file::load(&path).unwrap() else {
        panic!()
    };
    let key = crate::api::client::idempotency_key();
    let backup = dir.join(format!("{key}.draft"));
    let write = |text: &str, visible| {
        store(
            &dir,
            &key,
            Some(Snapshot {
                path: path.clone(),
                source: Some(source.clone()),
                text: text.into(),
                caret: "整理".len(),
                visible,
                wrap: false,
            }),
        )
        .unwrap();
    };
    write("草稿一", true);
    write("整理\n最新草稿", false);
    let saved = load(&backup).unwrap().unwrap();
    assert_eq!(saved.text, "整理\n最新草稿");
    assert!(!saved.header.visible && !saved.header.wrap);
    assert_eq!(saved.header.caret, "整理".len());
    assert_eq!(saved.disk.unwrap().1, "第一行\n第二行");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    std::fs::write(&path, "外部更新").unwrap();
    let conflict = load(&backup).unwrap().unwrap();
    assert!(conflict.disk.is_none() && conflict.header.baseline.is_some());
    assert_eq!(conflict.text, "整理\n最新草稿");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "外部更新");
    store(&dir, &key, None).unwrap();
    assert!(!backup.exists() && path.exists());
    write("外部更新", true);
    assert!(load(&backup).unwrap().is_none() && !backup.exists());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
