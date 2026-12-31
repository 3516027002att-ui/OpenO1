//! Text, model overrides and files follow the draft. The last explicitly
//! chosen execution mode and permission belong to the device across projects.
use std::collections::BTreeMap;

use rune::TextEdit;

use super::{BoostRoute, PermissionTier, ReasoningEffort, Root, Tier, WorkModelSelection, target_project};

type Owner = (Option<String>, Option<String>);

#[derive(Debug, Clone, Default)]
struct Saved {
    quotes: Vec<crate::api::dto::InlineAnnotation>,
    title: String,
    prompt: String,
    tier_override: Option<Tier>,
    permission_override: Option<PermissionTier>,
    route: Option<BoostRoute>,
    model: Option<WorkModelSelection>,
    effort: Option<ReasoningEffort>,
}

impl Saved {
    fn empty(&self) -> bool {
        self.title.is_empty()
            && self.quotes.is_empty()
            && self.prompt.is_empty()
            && self.tier_override.is_none()
            && self.permission_override.is_none()
            && self.route.is_none()
            && self.model.is_none()
            && self.effort.is_none()
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Drafts {
    owner: Owner,
    parked: BTreeMap<Owner, Saved>,
}

impl Drafts {
    pub(super) fn reset_modes(&mut self) {
        self.parked.retain(|_, saved| {
            saved.tier_override = None;
            !saved.empty()
        });
    }

    pub(super) fn reset_permissions(&mut self) {
        self.parked.retain(|_, saved| {
            saved.permission_override = None;
            !saved.empty()
        });
    }
}

fn matches_owner(owner: &Owner, project: Option<&str>, chat: Option<&str>) -> bool {
    owner.0.as_deref() == project && owner.1.as_deref() == chat
}

pub(in crate::ui) fn bound(root: &Root) -> bool {
    matches_owner(
        &root.ui.workspace.drafts.owner,
        target_project(root),
        root.app.work_chat_filter(),
    )
}

pub(in crate::ui) fn bind(root: &mut Root) -> bool {
    if bound(root) {
        return false;
    }
    let target = crate::ui::editor::work_owner(root);
    crate::ui::slash::Field::Launch.close(root);
    let ui = &mut root.ui;
    ui.new_work_title.finish_composition();
    ui.new_work_prompt.finish_composition();
    crate::ui::annotations::park(&mut ui.launch_quotes, &mut ui.launch_notes);
    let work = &mut ui.workspace;
    let old = Saved {
        quotes: std::mem::take(&mut ui.launch_quotes),
        title: std::mem::take(&mut ui.new_work_title.text),
        prompt: std::mem::take(&mut ui.new_work_prompt.text),
        tier_override: work.tier_override.take(),
        permission_override: work.permission_override.take(),
        route: work.boost_route.take(),
        model: work.model_override.take(),
        effort: work.effort.take(),
    };
    work.menu = None;
    work.naming = false;
    let next = work.drafts.parked.remove(&target).unwrap_or_default();
    let previous = std::mem::replace(&mut work.drafts.owner, target);
    if !old.empty() {
        work.drafts.parked.insert(previous, old);
    }
    ui.new_work_title = TextEdit::new(next.title);
    ui.new_work_prompt = TextEdit::new(next.prompt);
    ui.launch_quotes = next.quotes;
    crate::ui::annotations::restore(&ui.launch_quotes, &mut ui.launch_notes);
    work.tier_override = next.tier_override.map(crate::app::state::DisplayPreferences::new_work_tier);
    work.permission_override = next.permission_override;
    work.model_override = next.model;
    work.effort = next.effort;
    root.ui.workspace.boost_route = next.route.filter(|_| super::mode(root) == Tier::Boost);
    true
}

/// New Work always returns to the selected Work project. Check that exact
/// destination before offering a copy from a new Chat.
pub(in crate::ui) fn can_copy(root: &Root) -> bool {
    let target = (root.app.nav.work_project_id.clone(), None);
    if root
        .app
        .work_attachments
        .get(&target)
        .is_some_and(|files| !files.is_empty())
    {
        return false;
    }
    let ui = &root.ui;
    let drafts = &ui.workspace.drafts;
    if drafts.owner == target {
        ui.new_work_prompt.text.is_empty()
            && ui.launch_quotes.is_empty()
            && ui.new_work_title.text.is_empty()
            && !ui.new_work_prompt.is_composing()
            && !ui.new_work_title.is_composing()
    } else {
        drafts
            .parked
            .get(&target)
            .is_none_or(|draft| draft.title.is_empty() && draft.prompt.is_empty() && draft.quotes.is_empty())
    }
}

pub(in crate::ui) fn forget(root: &mut Root, project: Option<&str>, chat: Option<&str>) {
    if project.is_none() && chat.is_none() {
        return;
    }
    let key = (project.map(str::to_owned), chat.map(str::to_owned));
    if let Some(files) = root.app.work_attachments.remove(&key) {
        let ids: std::collections::HashSet<_> = files.iter().map(|file| file.draft_id).collect();
        root.app.upload_queue.retain(|(id, _)| !ids.contains(id));
    }
    let ui = &mut root.ui;
    ui.workspace.drafts.parked.remove(&key);
    if ui.workspace.drafts.owner == key {
        ui.new_work_title = TextEdit::new("");
        ui.new_work_prompt = TextEdit::new("");
        ui.launch_quotes.clear();
        ui.launch_notes.clear();
        ui.workspace.reset_choices();
    }
}
