use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::api::Client;
use crate::api::dto::ComposerDraft;
use crate::app::ToastKind;
use crate::features::artifacts;
use crate::ui::Root;
use crate::ui::adapter::worker_result;

#[derive(Default)]
pub(in crate::ui::adapter) struct DraftStore {
    queue: Option<rune::task::Queue<Job>>,
    latest: HashMap<String, u64>,
    daemon: u64,
}

pub(super) enum DraftWrite {
    Save(ComposerDraft),
    Delete(String),
}

enum Job {
    Read(Client, super::ConnectionStamp),
    Write(Client, u64, u64, DraftWrite),
    Finish(Arc<rune::QuitCleanup>),
}

impl DraftWrite {
    fn key(&self) -> &str {
        match self {
            Self::Save(draft) => &draft.draft_key,
            Self::Delete(key) => key,
        }
    }
}

impl DraftStore {
    pub(super) fn pending(&self, key: &str) -> bool {
        self.latest.contains_key(key)
    }

    pub(in crate::ui::adapter) fn flush(&self, cleanup: &Arc<rune::QuitCleanup>) {
        if let Some(queue) = &self.queue {
            let _ = queue.send(Job::Finish(Arc::clone(cleanup)));
        }
    }

    fn settle(&mut self, key: &str, daemon: u64, op: u64, ok: bool) -> bool {
        if self.daemon != daemon || self.latest.get(key) != Some(&op) {
            return false;
        }
        // Keep the local decision authoritative if a later reconnect reads an older row.
        if ok {
            self.latest.remove(key);
        }
        !ok
    }
}

fn worker(handle: rune::AppHandle<Root>) -> rune::task::Queue<Job> {
    rune::task::queue("openo1-composer-drafts", move |job| {
        match job {
            Job::Read(client, stamp) => {
                if let Ok(response) = worker_result(|| artifacts::list_composer_drafts(&client)) {
                    handle.update(move |root, tx| {
                        if stamp.matches(&root.app.conn) {
                            super::restore_composer_drafts(root, response.drafts);
                            tx.request_poll();
                        }
                    });
                }
            }
            Job::Write(client, daemon, op, write) => {
                let ok = worker_result(|| match &write {
                    DraftWrite::Save(draft) => artifacts::put_composer_draft(&client, draft),
                    DraftWrite::Delete(key) => artifacts::delete_composer_draft(&client, key),
                })
                .is_ok();
                let key = match write {
                    DraftWrite::Save(draft) => draft.draft_key,
                    DraftWrite::Delete(key) => key,
                };
                handle.update(move |root, tx| {
                    if root.ui.first_turn.drafts.settle(&key, daemon, op, ok)
                        && root.app.conn.daemon_generation == daemon
                    {
                        root.app.toast(
                            ToastKind::Warning,
                            "未能更新本机草稿，重启后请核对正文和附件。",
                        );
                        tx.instant();
                    }
                });
            }
            Job::Finish(cleanup) => drop(cleanup),
        }
        ControlFlow::Continue(())
    })
}

// Reads share the writer so a reconnect cannot overtake a pending save or delete.
fn enqueue(root: &mut Root, write: Option<DraftWrite>) {
    let (Some(handle), Some(client)) = (root.ui.handle.clone(), root.app.client.clone()) else {
        return;
    };
    let daemon = root.app.conn.daemon_generation;
    let store = &mut root.ui.first_turn.drafts;
    if store.daemon != daemon {
        store.latest.clear();
        store.daemon = daemon;
    }
    let job = if let Some(write) = write {
        let op = root.app.next_operation();
        store.latest.insert(write.key().to_owned(), op);
        Job::Write(client, daemon, op, write)
    } else {
        Job::Read(client, super::ConnectionStamp::new(&root.app.conn))
    };
    let queue = store.queue.get_or_insert_with(|| worker(handle));
    if queue.send(job).is_err() {
        store.queue = None;
        root.app.toast(
            ToastKind::Warning,
            "本机草稿暂时无法同步，请核对正文和附件。",
        );
    }
}

pub(super) fn queue_draft_write(root: &mut Root, write: DraftWrite) {
    super::release_entrance(root, write.key());
    enqueue(root, Some(write));
}

pub(in crate::ui::adapter) fn load_drafts(root: &mut Root) {
    enqueue(root, None);
}

#[cfg(test)]
#[test]
fn stale_write_or_reconnect_cannot_revive_a_removed_attachment() {
    let mut store = DraftStore::default();
    let key = "chat:a:main";
    store.latest.insert(key.to_owned(), 2);
    assert!(!store.settle(key, 0, 1, true));
    assert!(store.pending(key));
    assert!(store.settle(key, 0, 2, false));
    assert!(store.pending(key));
    store.latest.insert(key.to_owned(), 3);
    assert!(!store.settle(key, 0, 2, false));
    assert!(!store.settle(key, 0, 3, true));
    assert!(!store.pending(key));
}
