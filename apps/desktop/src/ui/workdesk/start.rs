//! One in-flight launch. Keep unresolved requests independently of the selected
//! Work, so switching scopes or starting an unrelated draft cannot erase them.
use std::sync::Arc;

use super::{Root, StartWorkRequest, online, parent_node, same_draft, target_project, widgets};
use crate::api::ApiError;
use crate::app::replay::{Replay, uncertain};
use rune::{El, row};

#[derive(Debug, Clone)]
pub(crate) struct Attempt {
    pub(crate) request: Arc<StartWorkRequest>,
    pub(crate) key: String,
    branch: Option<String>,
    replay: Replay,
}

fn branch(root: &Root) -> Option<&str> {
    root.app.work_chat_filter()?;
    root.app.chat.branch_id.as_deref()
}

fn previous(root: &Root) -> Option<&Attempt> {
    root.ui.workspace.uncertain_starts.iter().find(|attempt| {
        let req = &attempt.request;
        req.project_id.as_deref() == target_project(root)
            && req.parent_chat_id.as_deref() == root.app.work_chat_filter()
            && super::prompt(root) == req.prompt
    })
}

impl Attempt {
    fn unchanged(&self, root: &Root) -> bool {
        self.branch.as_deref() == branch(root)
            && parent_node(root).is_ok_and(|node| node == self.request.parent_node_id.as_deref())
            && same_draft(root, &self.request)
    }

    fn matches(&self, other: &Attempt) -> bool {
        self.branch == other.branch && self.request == other.request
    }
}

pub(super) fn allowed(root: &Root) -> bool {
    previous(root).is_none_or(|last| {
        last.unchanged(root)
            && last
                .replay
                .approved(&root.app.conn, root.app.works.selection_generation())
                .is_some()
    })
}

pub(super) fn review(root: &Root) -> Option<El> {
    if !online(root)
        || root.ui.workspace.starting.is_some()
        || parent_node(root).is_err()
        || root.ui.new_work_prompt.is_composing()
        || root.ui.new_work_title.is_composing()
    {
        return None;
    }
    let last = previous(root)?;
    let selection = root.app.works.selection_generation();
    let original = Arc::clone(&last.request);
    if !last.unchanged(root) {
        // A newer leaf or a different model can't share the old wire request.
        // Retiring a stale attempt is local, separate from a subsequent launch.
        let stream = root.app.conn.stream_generation;
        let resync = root.app.conn.resync_generation;
        let daemon = root.app.conn.daemon_generation;
        return Some(row().w_full().items_center().gap(6.0)
            .child(widgets::caption("上次启动结果未确认，分支或任务设置已变化。请先核对任务列表，再按当前设置新建。")
                .min_w(0.0).grow(1.0).wrap())
            .child(widgets::button("已核对原任务", widgets::Tone::Secondary, move |root| {
                if online(root) && root.ui.workspace.starting.is_none()
                    && selection == root.app.works.selection_generation()
                    && stream == root.app.conn.stream_generation
                    && resync == root.app.conn.resync_generation
                    && daemon == root.app.conn.daemon_generation
                    && parent_node(root).is_ok()
                    && previous(root).is_some_and(|a| Arc::ptr_eq(&original, &a.request) && !a.unchanged(root))
                {
                    root.ui.workspace.uncertain_starts.retain(|a| !Arc::ptr_eq(&original, &a.request));
                }
            })));
    }
    let shown = last.replay.needed(&root.app.conn, selection)?;
    Some(widgets::retry_review(
        "已核对任务列表",
        shown,
        move |root, shown| {
            if !online(root)
                || root.ui.workspace.starting.is_some()
                || !previous(root)
                    .is_some_and(|a| Arc::ptr_eq(&original, &a.request) && a.unchanged(root))
            {
                return;
            }
            if let Some(last) = root
                .ui
                .workspace
                .uncertain_starts
                .iter_mut()
                .find(|a| Arc::ptr_eq(&original, &a.request))
            {
                last.replay.acknowledge(
                    &root.app.conn,
                    root.app.works.selection_generation(),
                    shown,
                );
            }
        },
    ))
}

pub(crate) fn begin(root: &mut Root, req: StartWorkRequest, operation: u64) -> Option<Attempt> {
    let mut retry = None;
    if let Some(last) = previous(root) {
        if !last.unchanged(root) || *last.request != req {
            return None;
        }
        if last
            .replay
            .approved(&root.app.conn, root.app.works.selection_generation())?
        {
            retry = Some((last.key.clone(), last.replay.retry(operation)));
        }
    }
    let (key, replay) = retry.unwrap_or_else(|| {
        (
            root.app.next_idempotency_key(),
            Replay::new(&root.app.conn, operation),
        )
    });
    root.ui.workspace.starting = Some(operation);
    Some(Attempt {
        request: Arc::new(req),
        key,
        branch: branch(root).map(str::to_owned),
        replay,
    })
}

pub(crate) fn settle<T>(
    root: &mut Root,
    operation: u64,
    sent: &Attempt,
    same_daemon: bool,
    result: &Result<T, ApiError>,
) {
    let workspace = &mut root.ui.workspace;
    workspace.starting = None;
    let attempts = &mut workspace.uncertain_starts;
    if matches!(result, Err(ApiError::Invalid(_))) {
        // The worker never started. Preserve any earlier uncertain write.
        if let Some(prev) = attempts.iter_mut().find(|a| a.matches(sent)) {
            prev.replay.invalidate_review(operation);
        }
        return;
    }
    attempts.retain(|a| !a.matches(sent));
    if !same_daemon
        || result.as_ref().is_err_and(|err| {
            !err.is_missing_provider()
                && (uncertain(err) || matches!(err, ApiError::ResponseTooLarge { .. }))
        })
    {
        attempts.push(sent.clone());
        root.app.works.refresh.changed();
    }
}
