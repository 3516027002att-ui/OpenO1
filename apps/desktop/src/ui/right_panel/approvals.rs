//! All approvals come from the daemon queue, independent of Work selection.
use crate::api::dto::{ResolveApprovalRequest, ReviewDecision};
use crate::app::Command;
use crate::ui::{Root, adapter, icons, motion, tokens, widgets, workdesk};
use rune::{El, col, el, row, text};
pub(super) fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let app = &root.app;
    let online = workdesk::online(root);
    let ready = online && app.approval_queue_ready();
    let mut list = super::scroll("approvals-tab").child(
        row()
            .w_full()
            .items_center()
            .child(text("所有待审批操作").font(tokens::section()).color(t.text))
            .child(el().grow(1.0))
            .child(
                icons::button("refresh-cw", "刷新审批队列", |root| {
                    if workdesk::online(root) && !root.app.approval_list_in_flight {
                        adapter::dispatch(root, Command::LoadApprovals);
                    }
                })
                .key("refresh-approvals")
                .disabled(!online || app.approval_list_in_flight),
            ),
    );
    if !ready {
        if !online {
            list = list.child(workdesk::connection(root));
        } else if app.approval_list_failed && !app.approval_list_in_flight && !app.approvals_stale {
            list = list.child(widgets::banner(
                "暂时无法核对审批队列，可手动刷新。",
                widgets::Tone::Danger,
            ));
        } else {
            list = list.child(motion::status_text(widgets::caption("正在核对待审批项…")));
        }
        if app.visible_approvals().is_empty() {
            return list;
        }
    }
    if root.app.visible_approvals().is_empty() {
        return list.child(col().w_full().items_center().pt(32.0).gap(10.0)
            .child(icons::icon("verify", 28.0, t.accent))
            .child(text("没有待审批的操作").font(tokens::body()).color(t.text_secondary)));
    }

    for approval in root.app.visible_approvals() {
        let id = approval.approval_id.clone();
        let sending = app.approval_busy(&id);
        let enabled = ready && !sending;
        let mut card = col()
            .key(format!("approval-{id}"))
            .w_full()
            .gap(10.0)
            .padding(16.0)
            .radius(12.0)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                text(match approval.tool_name.as_str() {
                    "exec_command" => "运行命令",
                    "apply_patch" => "应用文件修改",
                    "write_file" => "写入文件",
                    name => name,
                })
                    .help(approval.tool_name.clone())
                    .font(tokens::body())
                    .wrap_anywhere()
                    .color(t.text),
            )
            .child(
                text(approval.summary.clone())
                    .font(if crate::app::work::is_shell(&approval.tool_name) {
                        tokens::mono()
                    } else {
                        tokens::caption()
                    })
                    .selectable(true)
                    .color(t.text_secondary)
                    .wrap_anywhere(),
            )
            .child(
                text(match approval.reason.as_str() {
                    "Shell command may modify workspace state" => "命令可能修改工作区，请核对后再决定。",
                    reason => reason,
                })
                    .font(tokens::caption())
                    .color(t.text_tertiary)
                    .wrap_anywhere(),
            );
        // The approval queue spans all projects. Never infer ownership from
        // the selected row or a worker-local call ID.
        if let Some(chat_id) = approval.chat_id.as_deref().filter(|id| !id.is_empty()) {
            let title = app.visible_chats().iter().find(|c| c.id == chat_id)
                .map(|c| c.display_title()).unwrap_or(chat_id);
            card = card.child(widgets::caption(&format!("会话 · {title}"))
                .help(chat_id).wrap_anywhere());
        }
        if let Some(work_id) = approval.work_id.as_deref().filter(|id| !id.is_empty()) {
            let title = app.visible_works().iter().chain(app.works.detail.iter())
                .find(|w| w.id == work_id && approval.chat_id.as_ref().is_none_or(|cid|
                    w.parent_chat_id.as_ref() == Some(cid)))
                .map(|w| w.title.trim()).filter(|t| !t.is_empty()).unwrap_or(work_id);
            card = card.child(widgets::caption(&format!("任务 · {title}"))
                .help(work_id).wrap_anywhere());
        }
        if approval.chat_id.as_deref().is_none_or(str::is_empty)
            && approval.work_id.as_deref().is_none_or(str::is_empty)
        {
            card = card.child(widgets::caption("未提供关联会话或任务").wrap_anywhere());
        }
        if sending {
            card = card.child(widgets::caption("正在提交审批…"));
        }
        card = card.child(
            row()
                .key("approval-actions")
                .gap(tokens::S1)
                .flex_wrap()
                .child(
                    decision_button(&id, ReviewDecision::Approved, "允许一次").disabled(!enabled),
                )
                .child(
                    decision_button(&id, ReviewDecision::ApprovedForSession, "本会话允许")
                        .disabled(!enabled),
                )
                .child(decision_button(&id, ReviewDecision::Denied, "拒绝").disabled(!enabled))
                .child(decision_button(&id, ReviewDecision::Abort, "中止").disabled(!enabled)),
        );
        list = list.child(card);
    }
    list
}

fn decision_button(approval_id: &str, decision: ReviewDecision, label: &str) -> El {
    let id = approval_id.to_string();
    let (action, tone) = match decision {
        ReviewDecision::Approved => ("approve", widgets::Tone::Primary),
        ReviewDecision::ApprovedForSession => ("approve-session", widgets::Tone::Secondary),
        ReviewDecision::Denied => ("deny", widgets::Tone::Ghost),
        ReviewDecision::Abort => ("abort", widgets::Tone::Ghost),
    };
    widgets::button(label, tone, move |root: &mut Root| {
        if !workdesk::online(root)
            || !root.app.approval_queue_ready()
            || root.app.approval_busy(&id)
            || !root
                .app
                .visible_approvals()
                .iter()
                .any(|item| item.approval_id == id)
        {
            return;
        }
        let idem = root.app.next_idempotency_key();
        adapter::dispatch(
            root,
            Command::ResolveApproval {
                approval_id: id.clone(),
                req: ResolveApprovalRequest {
                    decision,
                    resolved_by: Some("desktop".into()),
                },
                idem,
            },
        );
    })
    .key(format!("approval-{approval_id}-{action}"))
}
