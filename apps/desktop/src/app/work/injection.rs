//! Work steering drafts are scoped by project, Chat and Work. Selecting an
//! uploaded file copies its reference, never ownership of the Chat attachment.

use std::collections::HashMap;
use std::sync::Arc;

use crate::api::dto::{WorkInjection, WorkRecord, WorkStatus};
use crate::app::replay::{Replay, Review};
use crate::app::state::{DaemonIdentity, PendingWrite};
use crate::app::{AppState, AttachmentDraft, ConnPhase};

type Owner = (Option<String>, Option<String>, String);

#[derive(Clone, Debug)]
pub struct SelectedFile {
    pub selection_id: u64,
    pub artifact_id: String,
    pub name: String,
    pub byte_len: u64,
}

#[derive(Clone, Debug)]
pub struct Attempt {
    pub project: Option<String>,
    pub parent: Option<String>,
    pub replay: Replay,
    pub request: WorkInjection,
    pub key: String,
}

#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub files: Vec<SelectedFile>,
    pub pending: Option<PendingWrite>,
    pub error: Option<String>,
}

impl Draft {
    pub fn interrupt(&mut self) {
        if self.pending.take().is_some() && self.error.is_none() {
            self.error = Some("上次纠偏结果未确认，请核对后再重试".into());
        }
    }

    pub fn contains(&self, artifact_id: &str) -> bool {
        self.files.iter().any(|f| f.artifact_id == artifact_id)
    }

    pub fn request(&self, text: &str) -> Option<WorkInjection> {
        let message = text.trim();
        if message.is_empty() && self.files.is_empty() {
            return None;
        }
        Some(WorkInjection {
            message: message.into(),
            artifact_ids: self.files.iter().map(|f| f.artifact_id.clone()).collect(),
            target_worker_id: None,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Drafts {
    owner: Option<Owner>,
    pub active: Draft,
    parked: HashMap<Owner, (String, Draft)>,
    // Navigation filters can differ for the same Work. Keep the last
    // unconfirmed POST with its actual target, independent of editor drafts.
    pub(crate) retries: HashMap<String, Arc<Attempt>>,
    // Detaching an editor or resyncing SSE does not cancel its HTTP request.
    // The same Work ID can be in flight on different daemon instances.
    in_flight: HashMap<String, Vec<(PendingWrite, DaemonIdentity)>>,
    // The Rune editor may still hold the deleted owner's text when both
    // owner and selection have become None. Force one final unbind.
    discard_editor: bool,
}

impl Drafts {
    pub(crate) fn retry(&self, work: &WorkRecord) -> Option<&Arc<Attempt>> {
        self.retries.get(&work.id).filter(|attempt| {
            attempt.project == work.project_id && attempt.parent == work.parent_chat_id
        })
    }

    pub(crate) fn finish(&mut self, work: &str, operation: PendingWrite) -> Option<DaemonIdentity> {
        let requests = self.in_flight.get_mut(work)?;
        let index = requests.iter().position(|(op, _)| *op == operation)?;
        let (_, daemon) = requests.swap_remove(index);
        if requests.is_empty() {
            self.in_flight.remove(work);
        }
        Some(daemon)
    }

    pub fn forget_chat(&mut self, chat: &str) {
        self.retries
            .retain(|_, attempt| attempt.parent.as_deref() != Some(chat));
        self.forget(|(_, owner, _)| owner.as_deref() == Some(chat));
    }

    pub fn forget_work(&mut self, work: &str) {
        self.retries.remove(work);
        self.forget(|(_, _, owner)| owner == work);
    }

    fn forget(&mut self, matches: impl Fn(&Owner) -> bool) {
        self.parked.retain(|owner, _| !matches(owner));
        if self.owner.as_ref().is_some_and(matches) {
            self.owner = None;
            self.active = Draft::default();
            self.discard_editor = true;
        }
    }

    pub fn bound(&self, project: Option<&str>, chat: Option<&str>, work: Option<&str>) -> bool {
        if self.discard_editor {
            return false;
        }
        match (&self.owner, work) {
            (None, None) => true,
            (Some((p, c, w)), Some(id)) => {
                p.as_deref() == project && c.as_deref() == chat && w == id
            }
            _ => false,
        }
    }

    /// The caller finishes any visible IME preedit before handing off the text.
    pub fn switch(
        &mut self,
        project: Option<&str>,
        chat: Option<&str>,
        work: Option<&str>,
        text: String,
    ) -> String {
        self.discard_editor = false;
        self.active.interrupt();
        let draft = std::mem::take(&mut self.active);
        if let Some(owner) = self.owner.take()
            && (!text.is_empty() || !draft.files.is_empty())
        {
            self.parked.insert(owner, (text, draft));
        }
        let Some(work) = work else {
            return String::new();
        };
        let owner = (
            project.map(str::to_owned),
            chat.map(str::to_owned),
            work.to_owned(),
        );
        let (text, draft) = self.parked.remove(&owner).unwrap_or_default();
        self.owner = Some(owner);
        self.active = draft;
        text
    }
}

impl AppState {
    pub(crate) fn track_injection(&mut self, work: &str, operation: PendingWrite) {
        let daemon = DaemonIdentity::capture(self);
        self.works
            .injections
            .in_flight
            .entry(work.to_owned())
            .or_default()
            .push((operation, daemon));
    }

    pub fn injection_sending(&self) -> bool {
        self.works
            .selected
            .as_ref()
            .and_then(|id| self.works.injections.in_flight.get(id))
            .is_some_and(|requests| requests.iter().any(|(_, daemon)| daemon.same_daemon(self)))
    }

    pub fn injection_bound(&self) -> bool {
        self.works.injections.bound(
            self.nav.project_id.as_deref(),
            self.chat.chat_id.as_deref(),
            self.works.selected.as_deref(),
        )
    }

    pub fn injection_target(&self, selection: u64) -> bool {
        selection == self.works.selection_generation()
            && self.injection_bound()
            && self.selected_work().is_some()
    }

    pub fn injection_ready(&self) -> bool {
        !self.is_preview()
            && self.conn.phase == ConnPhase::Ready
            && self.conn.resync_pending.is_none()
            && self.injection_target(self.works.selection_generation())
            && self
                .selected_work()
                .is_some_and(|w| w.status == WorkStatus::Running && !self.work_busy(&w.id))
            && !self.injection_sending()
    }

    pub fn injection_review(&self, text: &str) -> Option<Review> {
        if !self.injection_ready() {
            return None;
        }
        let draft = &self.works.injections.active;
        let previous = self.works.injections.retry(self.selected_work()?)?;
        if previous.request.target_worker_id.is_some()
            || previous.request.message != text.trim()
            || !previous
                .request
                .artifact_ids
                .iter()
                .eq(draft.files.iter().map(|f| &f.artifact_id))
        {
            return None;
        }
        previous
            .replay
            .needed(&self.conn, self.works.selection_generation())
    }

    pub fn acknowledge_injection(&mut self, text: &str, shown: &Review) {
        if self.injection_review(text).as_ref() != Some(shown) {
            return;
        }
        let selection = self.works.selection_generation();
        if let Some(id) = self.works.selected.as_ref()
            && let Some(previous) = self.works.injections.retries.get_mut(id)
        {
            Arc::make_mut(previous)
                .replay
                .acknowledge(&self.conn, selection, shown);
        }
    }

    /// Only a live, bound branch can offer Chat attachments. No Chat is
    /// selected in the global Work view, even if a composer is still parked.
    pub fn injection_uploads(&self) -> impl Iterator<Item = (&AttachmentDraft, &str)> {
        let available = self.injection_target(self.works.selection_generation())
            && self.draft_owner.as_ref().is_some_and(|(chat, branch)| {
                !branch.is_empty()
                    && self.chat.chat_id.as_ref() == Some(chat)
                    && self.chat.branch_id.as_ref() == Some(branch)
            });
        self.composer.attachments.iter().filter_map(move |file| {
            let id = file.artifact_id.as_deref()?;
            (available && !file.uploading && file.error.is_none() && !id.trim().is_empty())
                .then_some((file, id))
        })
    }

    pub fn add_injection_file(&mut self, selection: u64, draft_id: u64, artifact_id: &str) {
        if !self.injection_target(selection) || self.works.injections.active.contains(artifact_id) {
            return;
        }
        let Some((name, byte_len)) = self
            .injection_uploads()
            .find(|(file, id)| file.draft_id == draft_id && *id == artifact_id)
            .map(|(file, _)| (file.name.clone(), file.byte_len))
        else {
            return;
        };
        let selection_id = self.next_operation();
        self.works.injections.active.files.push(SelectedFile {
            selection_id,
            artifact_id: artifact_id.to_owned(),
            name,
            byte_len,
        });
    }

    pub fn remove_injection_file(&mut self, selection: u64, selection_id: u64) {
        if self.injection_target(selection) {
            self.works
                .injections
                .active
                .files
                .retain(|f| f.selection_id != selection_id);
        }
    }
}
