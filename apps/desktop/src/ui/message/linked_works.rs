//! Cancellation belongs to one rendered action. A normal save, Enter or revert
//! never inherits it, even when Rune parks an editor for a different branch.
use std::collections::HashSet;

use rune::{El, col, text};

use super::{ChatNode, ChatRole, NodeVisibility, Root};
use crate::api::dto::{EditNodeRequest, RevertNodeRequest, WorkRecord, WorkStatus};
use crate::app::{Command, ToastKind};
use crate::ui::{adapter, tokens, widgets};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Edit,
    Revert,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Edit => "保存",
            Self::Revert => "撤回",
        }
    }

    fn includes(self, visibility: NodeVisibility) -> bool {
        matches!(self, Self::Edit) || visibility == NodeVisibility::Visible
    }

    pub(super) fn action(self, root: &Root, node: &ChatNode) -> Action {
        Action {
            operation: self,
            node_id: node.id.clone(),
            generation: root.app.chat.generation,
            action_id: root.ui.message_action_id,
            cancel_work_ids: None,
        }
    }
}

pub(super) struct Action {
    operation: Operation,
    node_id: String,
    generation: u64,
    action_id: u64,
    cancel_work_ids: Option<Vec<String>>,
}

impl Action {
    fn with_tasks(mut self, tasks: &[&WorkRecord]) -> Self {
        self.cancel_work_ids = Some(tasks.iter().map(|w| w.id.clone()).collect());
        self
    }

    fn command(&self, root: &mut Root) -> Option<Command> {
        let chat = &root.app.chat;
        let chat_id = chat.chat_id.as_ref()?;
        let node = chat.node(&self.node_id)?;
        if self.generation != chat.generation
            || self.action_id != root.ui.message_action_id
            || node.chat_id != *chat_id
            || node.visibility != NodeVisibility::Visible
        {
            return None;
        }
        let current = match self.operation {
            Operation::Edit => {
                root.ui.editing_node.as_ref() == Some(&self.node_id)
                    && node.role == ChatRole::User
                    && can_save(root)
            }
            Operation::Revert => root.ui.node_menu_open.as_ref() == Some(&self.node_id),
        };
        if !current {
            return None;
        }
        if let Some(ids) = &self.cancel_work_ids
            && (!supported(root)
                || ids.is_empty()
                || !linked(root, node, self.operation)
                    .iter()
                    .map(|w| &w.id)
                    .eq(ids.iter()))
        {
            root.app
                .toast(ToastKind::Warning, "关联任务或服务状态已变化，请重新核对");
            return None;
        }
        let chat_id = chat_id.clone();
        let node_id = self.node_id.clone();
        let idem = root.app.next_idempotency_key();
        // Leave the legacy cancel-all flag false, including on scoped actions.
        // An old daemon after a restart may ignore the new field.
        let cancel_work_ids = self.cancel_work_ids.clone();
        Some(match self.operation {
            Operation::Edit => Command::EditNode {
                chat_id,
                node_id,
                idem,
                req: EditNodeRequest {
                    content: root.ui.edit_draft.text.clone(),
                    regenerate: true,
                    cancel_work_ids,
                    ..Default::default()
                },
            },
            Operation::Revert => {
                root.ui.node_menu_open = None;
                Command::RevertNode {
                    chat_id,
                    node_id,
                    idem,
                    req: RevertNodeRequest {
                        cancel_work_ids,
                        ..Default::default()
                    },
                }
            }
        })
    }

    pub(super) fn submit(&self, root: &mut Root) {
        if let Some(command) = self.command(root) {
            adapter::dispatch(root, command);
        }
    }
}

fn can_save(root: &Root) -> bool {
    !root.ui.edit_draft.is_composing()
        && !root.ui.edit_draft.text.trim().is_empty()
        && crate::ui::slash::Field::Chat
            .issue_for(root, &root.ui.edit_draft.text)
            .is_none()
}

fn supported(root: &Root) -> bool {
    root.app
        .health
        .as_ref()
        .is_some_and(|h| h.chat_cancel_work_ids)
}

// Both the tree and message window are ordered parent first. Only allocate the
// descendant set while an action is open and this chat has unfinished tasks.
fn linked<'a>(root: &'a Root, node: &ChatNode, op: Operation) -> Vec<&'a WorkRecord> {
    let chat = &root.app.chat;
    if chat.chat_id.as_ref() != Some(&node.chat_id) || node.visibility != NodeVisibility::Visible {
        return Vec::new();
    }
    let mut tasks: Vec<_> = root
        .app
        .visible_works()
        .iter()
        .filter(|work| {
            work.parent_chat_id.as_ref() == Some(&node.chat_id)
                && work.parent_node_id.is_some()
                && !work.id.trim().is_empty()
                && matches!(
                    work.status,
                    WorkStatus::Queued
                        | WorkStatus::Running
                        | WorkStatus::Paused
                        | WorkStatus::WaitingApproval
                )
        })
        .collect();
    if tasks.is_empty() {
        return tasks;
    }
    let mut affected = HashSet::from([node.id.as_str()]);
    // The current window usually answers the question without walking history.
    for n in &chat.nodes[chat.nodes.partition_point(|n| n.depth <= node.depth)..] {
        if n.chat_id == node.chat_id
            && op.includes(n.visibility)
            && n.parent_id.as_deref().is_some_and(|p| affected.contains(p))
        {
            affected.insert(&n.id);
        }
    }
    if tasks.iter().any(|w| {
        w.parent_node_id
            .as_deref()
            .is_some_and(|id| !affected.contains(id))
    }) && let Some(tree) = chat
        .tree
        .as_ref()
        .filter(|tree| tree.chat_id == node.chat_id)
    {
        for n in &tree.nodes[tree.nodes.partition_point(|n| n.depth <= node.depth)..] {
            if op.includes(n.visibility)
                && n.parent_id.as_deref().is_some_and(|p| affected.contains(p))
            {
                affected.insert(&n.id);
            }
        }
    }
    tasks.retain(|w| {
        w.parent_node_id
            .as_deref()
            .is_some_and(|id| affected.contains(id))
    });
    tasks
}

pub(super) fn panel(root: &Root, node: &ChatNode, op: Operation) -> Option<El> {
    let tasks = linked(root, node, op);
    if tasks.is_empty() {
        return None;
    }
    let t = tokens::tokens();
    let scope = &node.id;
    let action = op.label();
    let names = tasks
        .iter()
        .map(|w| {
            let name = w.title.trim();
            if name.is_empty() { w.id.as_str() } else { name }
        })
        .collect::<Vec<_>>()
        .join("、");
    let key = format!(
        "{scope}/linked-{}",
        match op {
            Operation::Edit => "edit",
            Operation::Revert => "revert",
        }
    );
    let mut body = col().key(&key).w_full().min_w(0.0).gap(4.0).child(
        text(format!("关联的未结束任务（{}）  {names}", tasks.len()))
            .font(tokens::caption())
            .color(t.text_secondary)
            .wrap_anywhere(),
    );
    if !supported(root) {
        return Some(
            body.child(
                widgets::caption(
                    "当前服务不支持按任务取消。普通操作会保留任务，需要取消时请前往任务面板。",
                )
                .wrap(),
            ),
        );
    }
    let note = match op {
        Operation::Edit => {
            "普通保存会保留任务。「保存并取消」会重新生成回复并取消列出的任务，取消无法撤销。"
        }
        Operation::Revert => {
            "普通撤回会保留任务。「撤回并取消」只取消列出的任务。撤销撤回只能恢复消息。"
        }
    };
    let label = format!("{action}并取消 {} 个任务", tasks.len());
    let action = op.action(root, node).with_tasks(&tasks);
    let disabled = matches!(op, Operation::Edit) && !can_save(root);
    body = body.child(widgets::caption(note).wrap());
    Some(
        body.child(
            widgets::button(&label, widgets::Tone::Ghost, move |root| {
                action.submit(root)
            })
            .key(format!("{key}/cancel"))
            .disabled(disabled)
            .help(format!("{names}。{note}"))
            .self_end()
            .border(1.0, t.separator),
        ),
    )
}

#[cfg(test)]
mod mutation_tests {
    use super::super::node_row;
    use super::*;
    use crate::app::window::fixture_node;
    use rune::{Env, Runtime};

    fn editing() -> Root {
        let mut root = Root::new();
        crate::ui::scenes::shell(&mut root);
        root.app.health = Some(crate::api::dto::HealthResponse {
            chat_cancel_work_ids: true,
            ..Default::default()
        });
        let mut work = root.app.preview.take().unwrap().works.remove(0);
        work.parent_chat_id = Some("a".into());
        work.parent_node_id = Some("n1".into());
        work.title = "核对行程".into();
        work.id = "work-a".into();
        root.app.works.list = vec![work];
        root.app.chat.select(Some("a".into()), Some("main".into()));
        root.app.chat.nodes = (0..3).map(fixture_node).collect();
        root.app.chat.nodes[0].content_text = "行程".into();
        adapter::begin_edit(&mut root, "n0");
        root
    }

    fn scoped(root: &Root, op: Operation, index: usize) -> Action {
        let node = &root.app.chat.nodes[index];
        op.action(root, node).with_tasks(&linked(root, node, op))
    }

    fn request(command: Command) -> serde_json::Value {
        match command {
            Command::EditNode { req, .. } => serde_json::to_value(req).unwrap(),
            Command::RevertNode { req, .. } => serde_json::to_value(req).unwrap(),
            _ => unreachable!(),
        }
    }

    #[test]
    fn ordinary_and_scoped_requests_never_enable_legacy_cancel_all() {
        for (op, index) in [(Operation::Edit, 0), (Operation::Revert, 1)] {
            let mut root = editing();
            let ordinary = op.action(&root, &root.app.chat.nodes[index]);
            let explicit = scoped(&root, op, index);
            root.ui.node_menu_open = Some("n1".into());
            let req = request(explicit.command(&mut root).unwrap());
            assert_eq!(req["cancel_running_works"], false);
            assert_eq!(req["cancel_work_ids"], serde_json::json!(["work-a"]));
            if matches!(op, Operation::Revert) {
                assert!(root.ui.node_menu_open.is_none());
                assert!(explicit.command(&mut root).is_none());
                root.ui.node_menu_open = Some("n1".into());
            }
            let req = request(ordinary.command(&mut root).unwrap());
            assert_eq!(req["cancel_running_works"], false);
            assert!(req.get("cancel_work_ids").is_none());
        }
    }

    #[test]
    fn linked_tasks_follow_branch_visibility_and_skip_other_chats() {
        use crate::api::dto::{BranchRole, ChatTreeNodeSummary, ChatTreeView};

        let mut root = editing();
        let selected = &root.app.chat.nodes[1];
        let mut work = root.app.works.list[0].clone();
        for (id, chat, status) in [
            ("sibling", "a", WorkStatus::Queued),
            ("fork", "a", WorkStatus::WaitingApproval),
            ("hidden", "a", WorkStatus::Paused),
            ("other", "b", WorkStatus::Running),
            ("done", "a", WorkStatus::Completed),
        ] {
            work.id = id.into();
            work.status = status;
            work.parent_chat_id = Some(chat.into());
            work.parent_node_id = Some(
                if matches!(id, "other" | "done") {
                    "n1"
                } else {
                    id
                }
                .into(),
            );
            root.app.works.list.push(work.clone());
        }
        root.app.chat.tree = Some(ChatTreeView {
            chat_id: "a".into(),
            active_branch_id: "main".into(),
            streaming_turn_id: None,
            streaming_turn_start_seq: None,
            branch_usage: None,
            context_stats: None,
            active_leaf_node_id: None,
            branches: vec![],
            nodes: [
                ("sibling", "n0", 1),
                ("fork", "n1", 2),
                ("hidden", "fork", 3),
            ]
            .into_iter()
            .map(|(id, parent, depth)| ChatTreeNodeSummary {
                id: id.into(),
                parent_id: Some(parent.into()),
                branch_id: "other".into(),
                branch_role: BranchRole::Active,
                visibility: if id == "hidden" {
                    NodeVisibility::Reverted
                } else {
                    NodeVisibility::Visible
                },
                depth,
                seq: depth.into(),
                role: ChatRole::User,
                preview_text: String::new(),
                created_at_ms: 0,
            })
            .collect(),
        });
        let ids = |op| {
            linked(&root, selected, op)
                .into_iter()
                .map(|w| w.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Operation::Revert), ["work-a", "fork"]);
        assert_eq!(ids(Operation::Edit), ["work-a", "fork", "hidden"]);
    }

    #[test]
    fn old_actions_cannot_follow_a_task_change_or_a_parked_editor() {
        let mut root = editing();
        let old = scoped(&root, Operation::Edit, 0);
        root.app.works.list[0].status = WorkStatus::Completed;
        assert!(old.command(&mut root).is_none());
        root.app.works.list[0].status = WorkStatus::WaitingApproval;
        root.app.health.as_mut().unwrap().chat_cancel_work_ids = false;
        assert!(old.command(&mut root).is_none());
        root.app.health.as_mut().unwrap().chat_cancel_work_ids = true;
        root.app.works.list[0].id = "work-b".into();
        assert!(old.command(&mut root).is_none());
        root.app.works.list[0].id = "work-a".into();
        root.app.chat.nodes[1].content_text = "下一条".into();
        adapter::begin_edit(&mut root, "n1");
        assert!(old.command(&mut root).is_none());
        adapter::begin_edit(&mut root, "n0");
        assert!(old.command(&mut root).is_none());
        let old = scoped(&root, Operation::Edit, 0);
        let tasks = root.app.works.list.clone();
        let nodes = root.app.chat.nodes.clone();
        for (chat, branch) in [("a", "other"), ("b", "main"), ("a", "main")] {
            root.ui.node_menu_open = Some("n1".into());
            root.app.chat.select(Some(chat.into()), Some(branch.into()));
            adapter::sync_selection(&mut root);
            assert!(root.ui.editing_node.is_none() && root.ui.node_menu_open.is_none());
        }
        root.app.works.list = tasks;
        root.app.chat.nodes = nodes;
        adapter::begin_edit(&mut root, "n0");
        assert_eq!(root.ui.edit_draft.text, "行程");
        assert!(old.command(&mut root).is_none());
        let save = Operation::Edit.action(&root, &root.app.chat.nodes[0]);
        assert!(
            request(save.command(&mut root).unwrap())
                .get("cancel_work_ids")
                .is_none()
        );
    }

    #[test]
    fn escape_closes_the_editor_and_an_older_daemon_only_allows_ordinary_revert() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut root = editing();
                let edit = scoped(&root, Operation::Edit, 0);
                root.app.prefs.right_collapsed = true;
                let mut rt = Runtime::new(
                    root,
                    crate::ui::shell::view,
                    (1280., 820.),
                    Env::new(false, 1.0),
                );
                rt.frame(1.0 / 60.0);
                rt.key(rune::KeyEvent {
                    key: rune::Key::Escape,
                    mods: Default::default(),
                });
                rt.frame(1.0 / 60.0);
                assert!(
                    rt.state.ui.editing_node.is_none() && rt.state.ui.edit_draft.text.is_empty()
                );
                assert!(edit.command(&mut rt.state).is_none());
                rt.state.app.health = Some(Default::default());
                rt.state.ui.node_menu_open = Some("n1".into());
                let mut menu = Runtime::new(
                    rt.state,
                    |root, _| node_row(root, &root.app.chat.nodes[1], 640.),
                    (640., 480.),
                    Env::new(false, 1.0),
                );
                menu.frame(1.0 / 60.0);
                assert!(menu.find_by_role("button", "撤回").is_ok());
                assert!(menu.find_by_role("button", "撤回并取消 1 个任务").is_err());
                assert!(menu.elements().iter().any(|e| {
                    e.text
                        .as_deref()
                        .is_some_and(|s| s.contains("当前服务不支持按任务取消"))
                }));
            })
            .unwrap()
            .join()
            .unwrap_or_else(|err| std::panic::resume_unwind(err));
    }

    #[test]
    fn cancelling_edit_then_opening_another_menu_needs_a_fresh_work_action() {
        let mut rt = Runtime::new(
            editing(),
            |root, _| {
                let nodes = &root.app.chat.nodes;
                col()
                    .w_full()
                    .child(node_row(root, &nodes[0], 640.0))
                    .child(node_row(root, &nodes[1], 640.0))
            },
            (640.0, 560.0),
            Env::new(false, 1.0),
        );
        rt.frame(1.0 / 60.0);
        assert!(rt.find_by_role("button", "保存并取消 1 个任务").is_ok());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|s| s.contains("核对行程")))
        );
        rt.click_by_role("button", "取消");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.ui.editing_node.is_none());
        rt.click("n1/menu-toggle");
        rt.frame(1.0 / 60.0);
        let old = scoped(&rt.state, Operation::Revert, 1);
        rt.click("n1/menu-toggle");
        rt.frame(1.0 / 60.0);
        rt.click("n1/menu-toggle");
        rt.frame(1.0 / 60.0);
        assert!(old.command(&mut rt.state).is_none());
        assert!(rt.find_by_role("button", "撤回").is_ok());
        assert!(rt.find_by_role("button", "撤回并取消 1 个任务").is_ok());
        assert!(rt.key_warnings().is_none_or(|warnings| warnings.is_empty()));
    }
}
