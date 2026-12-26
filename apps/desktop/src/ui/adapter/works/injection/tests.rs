use super::*;
use crate::api::dto::WorkStatus;
use crate::app::work::writes::Change;
use crate::app::{AttachmentDraft, ToastKind};
use rune::TextEdit;
use serde_json::json;

fn select(root: &mut Root, chat: Option<&str>, work: &str) -> u64 {
    if root.app.chat.chat_id.as_deref() != chat {
        root.app.chat.chat_id = chat.map(str::to_owned);
        root.app.works.clear_for_chat();
        root.bind_injection();
    }
    root.app.works.select(work.into());
    root.app.upsert_work(
        serde_json::from_value(json!({
            "id": work, "project_id": root.app.nav.work_project(), "parent_chat_id": chat,
            "title": work, "prompt": "",
            "execution_tier": "standard", "budget_mode": {"mode":"unlimited"},
            "status": "running", "phase": "active", "callback_policy": "report_on_complete",
            "checkpoint_seq": 0, "usage": {}, "pinned": false, "archived": false,
            "created_at_ms": 1, "updated_at_ms": 2
        }))
        .unwrap(),
    );
    root.bind_injection();
    root.app.works.selection_generation()
}

fn setup() -> (Root, u64) {
    let mut root = Root::new();
    root.app.conn.phase = ConnPhase::Ready;
    let selection = select(&mut root, Some("chat"), "A");
    root.app.chat.branch_id = Some("main".into());
    root.app.draft_owner = Some(("chat".into(), "main".into()));
    root.ui.composer = TextEdit::new("聊天正文");
    root.app.composer.attachments = ["first", "second", "first", "loading", "failed", " ", ""]
        .into_iter()
        .enumerate()
        .map(|(i, id)| AttachmentDraft {
            draft_id: i as u64,
            artifact_id: (!id.is_empty()).then(|| id.into()),
            inline_text: None,
            name: "同名.png".into(),
            byte_len: 8,
            mime: "image/png".into(),
            width: None,
            height: None,
            uploading: id == "loading",
            error: (id == "failed").then(|| "上传失败".into()),
        })
        .collect();
    (root, selection)
}

fn submit(root: &mut Root) -> Option<Pending> {
    let work = root.app.works.selected.clone()?;
    let req = root
        .app
        .works
        .injections
        .active
        .request(&root.ui.inject_message.text)?;
    prepare(root, work, req)
}

fn review_and_submit(root: &mut Root) -> Pending {
    assert!(submit(root).is_none());
    let text = &root.ui.inject_message.text;
    let shown = root.app.injection_review(text).unwrap();
    root.app.acknowledge_injection(text, &shown);
    assert!(!root.app.injection_sending());
    submit(root).unwrap()
}

fn accepted() -> Result<WorkInjectResponse, ApiError> {
    Ok(WorkInjectResponse {
        work_id: "A".into(),
        accepted: true,
    })
}

fn unauthorized() -> Result<WorkInjectResponse, ApiError> {
    Err(ApiError::Http {
        status: 401,
        body: String::new(),
    })
}

#[test]
fn temporary_close_preserves_project_steering_and_in_flight_change() {
    for project_only in [false, true] {
        let mut root = Root::new();
        root.app.conn.phase = ConnPhase::Ready;
        root.app.nav.work_scope_project_only = project_only;
        root.app.nav.work_project_id = Some("p".into());
        root.app.nav.temporary = true;
        crate::ui::adapter::sync_selection(&mut root);
        select(&mut root, None, "A");
        root.app.chat.select(Some("private".into()), Some("main".into()));
        crate::ui::adapter::sync_selection(&mut root);
        root.ui.inject_message = TextEdit::new("继续整理");
        let steering = submit(&mut root).unwrap();
        let change = root.app.begin_change("A", &Change::Cancel).unwrap();
        crate::ui::adapter::end_temporary(&mut root);
        assert!(root.app.injection_sending() && root.app.work_busy("A"));
        assert!(root.app.settle_work_write(&change));
        assert!(!root.app.work_busy("A"));
        settle(&mut root, &steering, accepted());
        assert!(!root.app.injection_sending());
        assert!(root.ui.inject_message.text.is_empty());
        assert_eq!(root.app.works.selected.as_deref(), Some("A"));
    }
}

#[test]
fn work_project_sources_and_receipts_are_independent_of_chat_project() {
    let (mut root, _) = setup();
    root.app.nav.project_id = Some("chat_project".into());
    root.app.nav.work_project_id = Some("work_project".into());
    root.app.nav.work_scope_project_only = true;
    root.app.works.clear_for_chat();
    let selection = select(&mut root, Some("chat"), "A");
    assert_eq!(root.app.injection_uploads().count(), 0);
    let mut uploaded = root.app.composer.attachments[0].clone();
    uploaded.artifact_id = Some("work_file".into());
    uploaded.draft_id = 100;
    let owner = root.app.work_draft_owner();
    root.app.work_attachments.insert(owner, vec![uploaded]);
    root.app.add_injection_file(selection, 100, "work_file");
    let request = submit(&mut root).unwrap();
    assert_eq!(request.attempt.request.artifact_ids, ["work_file"]);
    settle(&mut root, &request, accepted());
    assert!(root.app.works.injections.active.files.is_empty());
    assert_eq!(root.app.injection_uploads().count(), 1);
    assert_eq!(root.app.composer.attachments.len(), 7);
}

#[test]
fn only_explicit_uploaded_attachments_are_sent_and_chat_is_untouched() {
    let (mut root, s) = setup();
    assert!(submit(&mut root).is_none());
    root.ui.inject_message = TextEdit::new("  先做检查  ");
    let text = submit(&mut root).unwrap();
    assert!(text.attempt.request.artifact_ids.is_empty());
    assert_eq!(text.attempt.request.message, "先做检查");
    assert_eq!(root.ui.inject_message.text, "  先做检查  ");
    settle(&mut root, &text, accepted());
    assert!(root.ui.inject_message.text.is_empty());
    for (id, artifact) in [
        (3, "loading"),
        (4, "failed"),
        (5, " "),
        (6, ""),
        (0, "second"),
    ] {
        root.app.add_injection_file(s, id, artifact);
    }
    assert!(root.app.works.injections.active.files.is_empty());
    root.app.add_injection_file(s, 0, "first");
    root.app.add_injection_file(s, 2, "first");
    root.app.add_injection_file(s, 1, "second");
    let id = root.app.works.injections.active.files[0].selection_id;
    root.app.remove_injection_file(s, id);
    let file = submit(&mut root).unwrap();
    assert_eq!(file.attempt.request.artifact_ids, ["second"]);
    assert!(file.attempt.request.message.is_empty());
    assert!(submit(&mut root).is_none());
    settle(&mut root, &file, accepted());
    assert!(root.app.works.injections.active.files.is_empty());
    assert_eq!(root.ui.composer.text, "聊天正文");
    assert_eq!(root.app.composer.attachments.len(), 7);
}

#[test]
fn source_branch_and_selection_are_revalidated_before_adding_or_sending() {
    let (mut root, s) = setup();
    root.app.chat.branch_id = Some("other".into());
    root.app.add_injection_file(s, 0, "first");
    assert!(root.app.works.injections.active.files.is_empty());
    root.app.chat.branch_id = Some("main".into());
    root.app.add_injection_file(s, 0, "first");
    // A Work selection is independent of removal from the Chat composer.
    root.app.composer.attachments.clear();
    let req = root.app.works.injections.active.request("").unwrap();
    let mut forged = req.clone();
    forged.artifact_ids.push("not-selected".into());
    assert!(prepare(&mut root, "A".into(), forged).is_none());
    assert!(prepare(&mut root, "B".into(), req.clone()).is_none());
    root.app.works.detail.as_mut().unwrap().status = WorkStatus::Paused;
    assert!(submit(&mut root).is_none());
    root.app.works.detail.as_mut().unwrap().status = WorkStatus::Running;
    root.app.works.detail.as_mut().unwrap().parent_chat_id = Some("foreign".into());
    assert!(submit(&mut root).is_none());
    root.app.works.detail.as_mut().unwrap().parent_chat_id = Some("chat".into());
    assert!(prepare(&mut root, "A".into(), req).is_some());
}

#[test]
fn changing_work_chat_and_global_view_parks_preedit_and_ignores_old_controls() {
    let (mut root, old) = setup();
    root.ui.inject_message = TextEdit::new("甲");
    let _ = root
        .ui
        .inject_message
        .ime(&rune::Ime::Preedit("乙".into(), None, Vec::new()));
    root.app.add_injection_file(old, 0, "first");
    assert!(submit(&mut root).is_none());
    select(&mut root, Some("chat"), "B");
    assert!(root.ui.inject_message.text.is_empty());
    root.app.add_injection_file(old, 1, "second");
    assert!(root.app.works.injections.active.files.is_empty());
    root.ui.inject_message = TextEdit::new("另一个 Work");
    select(&mut root, Some("other"), "A");
    assert!(root.ui.inject_message.text.is_empty());
    assert_eq!(root.app.injection_uploads().count(), 0);
    root.ui.inject_message = TextEdit::new("另一个 Chat");
    select(&mut root, None, "A");
    assert!(root.ui.inject_message.text.is_empty());
    assert_eq!(root.app.injection_uploads().count(), 0);
    select(&mut root, Some("chat"), "A");
    assert_eq!(root.ui.inject_message.text, "甲乙");
    assert!(!root.ui.inject_message.is_composing());
    assert!(root.app.works.injections.active.contains("first"));
    select(&mut root, Some("chat"), "B");
    assert_eq!(root.ui.inject_message.text, "另一个 Work");
    select(&mut root, Some("other"), "A");
    assert_eq!(root.ui.inject_message.text, "另一个 Chat");
}

#[test]
fn accepted_only_consumes_unchanged_text_and_original_selection_instances() {
    let (mut root, s) = setup();
    root.ui.inject_message = TextEdit::new("初稿");
    root.app.add_injection_file(s, 0, "first");
    let submitted = submit(&mut root).unwrap();
    let old = root.app.works.injections.active.files[0].selection_id;
    root.app.remove_injection_file(s, old);
    root.app.add_injection_file(s, 0, "first");
    root.app.add_injection_file(s, 1, "second");
    root.app.remove_injection_file(s, old);
    root.ui.inject_message = TextEdit::new("初稿 ");
    settle(&mut root, &submitted, accepted());
    assert_eq!(root.ui.inject_message.text, "初稿 ");
    assert_eq!(root.app.works.injections.active.files.len(), 2);
    let second = submit(&mut root).unwrap();
    let _ = root
        .ui
        .inject_message
        .ime(&rune::Ime::Preedit("新".into(), None, Vec::new()));
    settle(&mut root, &second, accepted());
    assert!(root.ui.inject_message.is_composing());
    assert_eq!(root.ui.inject_message.text, "初稿 ");
    assert!(root.app.works.injections.active.files.is_empty());
}

#[test]
fn only_uncertain_injections_require_local_review_and_reuse_the_original_key() {
    let (mut root, s) = setup();
    root.app.add_injection_file(s, 0, "first");
    root.ui.inject_message = TextEdit::new("指令");
    let first = submit(&mut root).unwrap();
    let mut current = first;
    for response in [
        Ok(WorkInjectResponse {
            work_id: "A".into(),
            accepted: false,
        }),
        Ok(WorkInjectResponse {
            work_id: "B".into(),
            accepted: true,
        }),
        Err(ApiError::Http {
            status: 429,
            body: String::new(),
        }),
        Err(ApiError::Http {
            status: 503,
            body: String::new(),
        }),
        Err(ApiError::Transport("timeout".into())),
        Err(ApiError::Decode("bad json".into())),
    ] {
        let unknown = !matches!(
            &response,
            Ok(WorkInjectResponse {
                accepted: false,
                ..
            })
        );
        settle(&mut root, &current, response);
        assert_eq!(root.ui.inject_message.text, "指令");
        assert!(root.app.works.injections.active.contains("first"));
        assert!(root.app.works.injections.active.pending.is_none());
        assert_eq!(root.app.toasts.last().unwrap().kind, ToastKind::Error);
        let next = if unknown {
            review_and_submit(&mut root)
        } else {
            assert!(root.app.works.injections.retries.is_empty());
            let error = root.app.works.injections.active.error.as_deref().unwrap();
            assert!(error.contains("守护进程未接受"));
            assert_eq!(root.app.toasts.last().unwrap().message, error);
            submit(&mut root).unwrap()
        };
        assert_eq!(next.attempt.key == current.attempt.key, unknown);
        assert_ne!(next.operation, current.operation);
        current = next;
    }
    settle(
        &mut root,
        &current,
        Err(ApiError::Transport("timeout".into())),
    );
    root.ui.inject_message = TextEdit::new("新指令");
    let changed = submit(&mut root).unwrap();
    assert_ne!(changed.attempt.key, current.attempt.key);
    settle(
        &mut root,
        &changed,
        Err(ApiError::Transport("timeout".into())),
    );
    root.app.add_injection_file(s, 1, "second");
    let another = submit(&mut root).unwrap();
    assert_ne!(another.attempt.key, changed.attempt.key);
    settle(&mut root, &another, accepted());
    assert!(root.app.works.injections.retries.is_empty());
}

#[test]
fn an_unknown_injection_requires_fresh_review_across_views_of_the_same_work() {
    let (mut root, _) = setup();
    root.ui.inject_message = TextEdit::new("原指令");
    let work = root.app.selected_work().unwrap().clone();
    let first = submit(&mut root).unwrap();
    settle(&mut root, &first, Err(ApiError::Transport("中断".into())));
    let shown = root.app.injection_review("原指令").unwrap();
    root.app.acknowledge_injection("原指令", &shown);

    // The global list returns the original row with its actual parent Chat.
    root.app.chat.select(None, None);
    root.app.works.clear_for_chat();
    root.app.works.select(work.id.clone());
    root.app.upsert_work(work);
    root.bind_injection();
    assert!(root.ui.inject_message.text.is_empty());
    root.ui.inject_message = TextEdit::new("原指令");
    root.app.acknowledge_injection("原指令", &shown);
    let retry = review_and_submit(&mut root);
    assert_eq!(retry.attempt.key, first.attempt.key);
    settle(&mut root, &retry, accepted());
    select(&mut root, Some("chat"), "A");
    assert_eq!(root.ui.inject_message.text, "原指令");
    assert!(root.app.injection_review("原指令").is_none());
}

#[test]
fn unsent_injection_restores_only_an_earlier_unknown_attempt() {
    let (mut root, _) = setup();
    root.ui.inject_message = TextEdit::new("原指令");
    let unsent = submit(&mut root).unwrap();
    settle(&mut root, &unsent, Err(ApiError::Invalid("未启动".into())));
    assert!(!root.app.injection_sending());
    assert!(root.app.works.injections.retries.is_empty());
    let first = submit(&mut root).unwrap();
    settle(&mut root, &first, Err(ApiError::Transport("中断".into())));
    let retry = review_and_submit(&mut root);
    settle(&mut root, &retry, Err(ApiError::Invalid("未启动".into())));
    assert!(root.app.injection_review("原指令").is_some());
    root.ui.inject_message = TextEdit::new("新指令");
    let next = submit(&mut root).unwrap();
    settle(&mut root, &next, Err(ApiError::Invalid("未启动".into())));
    root.ui.inject_message = TextEdit::new("原指令");
    let confirmed = review_and_submit(&mut root);
    assert_eq!(confirmed.attempt.key, first.attempt.key);
    settle(
        &mut root,
        &confirmed,
        Ok(WorkInjectResponse {
            work_id: "A".into(),
            accepted: false,
        }),
    );
    assert!(root.app.works.injections.retries.is_empty());
}

#[test]
fn approval_of_an_injection_cannot_survive_reconnection_or_expiry() {
    for change in ["same", "replaced", "expired"] {
        let (mut root, selection) = setup();
        root.app.conn.stream_epoch = Some("daemon".into());
        root.app.conn.commit_epoch();
        root.ui.inject_message = TextEdit::new("指令");
        root.app.add_injection_file(selection, 0, "first");
        let sent = submit(&mut root).unwrap();
        settle(
            &mut root,
            &sent,
            Err(ApiError::Http {
                status: 408,
                body: String::new(),
            }),
        );
        let shown = root.app.injection_review("指令").unwrap();
        root.app.acknowledge_injection("其他", &shown);
        assert!(submit(&mut root).is_none());
        root.app.acknowledge_injection("指令", &shown);
        match change {
            "same" => root.app.conn.stream_generation += 1,
            "replaced" => {
                root.app.conn.stream_epoch = Some("new".into());
                root.app.conn.commit_epoch();
            }
            _ => Arc::make_mut(root.app.works.injections.retries.get_mut("A").unwrap())
                .replay
                .expire(),
        }
        let next = review_and_submit(&mut root);
        assert_eq!(next.attempt.key == sent.attempt.key, change == "same");
        assert_eq!(root.ui.inject_message.text, "指令");
        assert!(root.app.works.injections.active.contains("first"));
    }
}

#[test]
fn stale_results_cannot_clear_a_reselected_draft_or_supersede_manual_retry() {
    let (mut root, s) = setup();
    root.app.add_injection_file(s, 0, "first");
    root.ui.inject_message = TextEdit::new("保留");
    let original = submit(&mut root).unwrap();
    select(&mut root, Some("chat"), "B");
    root.ui.inject_message = TextEdit::new("另一个 Work");
    let other = submit(&mut root).unwrap();
    settle(&mut root, &original, accepted());
    assert_eq!(root.ui.inject_message.text, "另一个 Work");
    assert_eq!(
        root.app.works.injections.active.pending,
        Some(other.operation)
    );
    select(&mut root, Some("chat"), "A");
    settle(&mut root, &other, unauthorized());
    assert_eq!(root.ui.inject_message.text, "保留");
    let retry = review_and_submit(&mut root);
    assert_eq!(retry.attempt.key, original.attempt.key);
    root.app.conn.stream_generation += 1;
    assert!(root.app.injection_sending());
    assert!(root.app.injection_review("保留").is_none());
    assert!(submit(&mut root).is_none());
    settle(&mut root, &retry, unauthorized());
    assert!(!root.app.injection_sending());
    let reconnect = review_and_submit(&mut root);
    assert_ne!(retry.attempt.key, reconnect.attempt.key);
    settle(&mut root, &retry, unauthorized());
    assert!(root.app.injection_sending());
    assert_eq!(root.app.conn.phase, ConnPhase::Ready);
    assert!(root.app.toasts.is_empty());
    assert_eq!(
        root.app.works.injections.active.pending,
        Some(reconnect.operation)
    );
    root.app.conn.resync_pending = Some(3);
    assert!(submit(&mut root).is_none());
    settle(&mut root, &reconnect, accepted());
    assert!(root.app.works.injections.active.pending.is_none());
    assert_eq!(root.ui.inject_message.text, "保留");
    root.app.conn.resync_pending = None;
    root.app.conn.resync_generation += 1;
    let recovered = review_and_submit(&mut root);
    root.app.works.invalidate_requests();
    assert!(root.app.injection_sending());
    assert!(submit(&mut root).is_none());
    settle(&mut root, &recovered, accepted());
    assert_eq!(root.ui.inject_message.text, "保留");
    assert!(root.app.works.injections.active.contains("first"));
    let final_try = review_and_submit(&mut root);
    assert_eq!(final_try.attempt.key, recovered.attempt.key);
    assert_ne!(final_try.attempt.key, original.attempt.key);
    settle(&mut root, &final_try, accepted());
    assert!(root.ui.inject_message.text.is_empty());
    assert_eq!(root.app.toasts.len(), 1);
}

#[test]
fn a_live_post_blocks_the_same_work_across_views_but_never_blocks_cancel() {
    let (mut root, s) = setup();
    root.app.add_injection_file(s, 0, "first");
    root.ui.inject_message = TextEdit::new("甲");
    let sent = submit(&mut root).unwrap();
    select(&mut root, Some("chat"), "B");
    assert!(!root.app.injection_sending());
    select(&mut root, Some("chat"), "A");
    assert!(root.app.injection_sending());
    assert!(root.app.injection_review("甲").is_none());
    assert!(submit(&mut root).is_none());
    assert!(root.app.can_change_work("A", &Change::Cancel));
    for (project, chat) in [
        (None, Some("other")),
        (Some("project"), Some("chat")),
        (None, None),
    ] {
        root.app.nav.work_project_id = project.map(str::to_owned);
        root.app.nav.work_scope_project_only = project.is_some();
        select(&mut root, chat, "A");
        assert!(root.app.selected_work().is_some());
        assert!(root.app.injection_sending());
        root.ui.inject_message = TextEdit::new("不同指令");
        assert!(submit(&mut root).is_none());
    }
    select(&mut root, Some("chat"), "A");
    assert_eq!(root.ui.inject_message.text, "甲");
    assert!(root.app.works.injections.active.contains("first"));
    assert!(root.app.begin_change("A", &Change::Cancel).is_some());
    assert!(root.app.injection_sending());
    settle(&mut root, &sent, accepted());
    assert!(!root.app.injection_sending());
    assert!(root.app.work_busy("A"));
    assert_eq!(root.ui.inject_message.text, "甲");
    assert!(root.app.works.injections.active.contains("first"));
    assert!(root.app.toasts.is_empty());
}

#[test]
fn resync_keeps_the_live_post_and_late_success_preserves_the_new_input() {
    let (mut root, s) = setup();
    root.app.client = Some(Client::new("http://localhost".into(), "same".into()));
    root.app.conn.stream_epoch = Some("same".into());
    root.app.conn.commit_epoch();
    root.app.add_injection_file(s, 0, "first");
    root.ui.inject_message = TextEdit::new("第一条");
    let sent = submit(&mut root).unwrap();
    root.app.works.invalidate_requests();
    root.app.conn.resync_generation += 1;
    root.app.conn.stream_generation += 1;
    root.app.conn.stream_epoch = None;
    root.app.client = Some(Client::new("http://localhost".into(), "same".into()));
    root.ui.inject_message = TextEdit::new("新指令");
    let current = root.app.works.selection_generation();
    root.app.add_injection_file(current, 1, "second");
    assert!(root.app.injection_sending());
    assert!(submit(&mut root).is_none());
    root.app.conn.stream_epoch = Some("same".into());
    assert!(submit(&mut root).is_none());
    settle(&mut root, &sent, accepted());
    assert!(root.app.works.refresh.deadline().is_some());
    assert!(root.app.toasts.is_empty());
    assert_eq!(root.ui.inject_message.text, "新指令");
    assert!(root.app.works.injections.active.contains("first"));
    assert!(root.app.works.injections.active.contains("second"));
    let new = submit(&mut root).unwrap();
    assert_ne!(sent.attempt.key, new.attempt.key);
}

#[test]
fn a_replaced_daemon_can_send_and_an_old_401_cannot_unlock_its_post() {
    for (change_client, send_again) in [(true, true), (false, true), (true, false), (false, false)]
    {
        let (mut root, _) = setup();
        root.app.client = Some(Client::new("http://localhost".into(), "old".into()));
        root.app.conn.stream_epoch = Some("first".into());
        root.app.conn.commit_epoch();
        root.ui.inject_message = TextEdit::new("旧指令");
        let old = submit(&mut root).unwrap();
        if change_client {
            root.app.client = Some(Client::new("http://localhost".into(), "new".into()));
        } else {
            root.app.conn.stream_epoch = Some("second".into());
            root.app.conn.commit_epoch();
        }
        assert!(!root.app.injection_sending());
        if !send_again {
            settle(&mut root, &old, unauthorized());
            assert_eq!(root.app.conn.phase, ConnPhase::Ready);
            assert!(root.app.toasts.is_empty());
            assert!(root.app.works.refresh.deadline().is_none());
            assert_eq!(root.ui.inject_message.text, "旧指令");
            assert!(root.app.injection_review("旧指令").is_some());
            continue;
        }
        root.ui.inject_message = TextEdit::new("新指令");
        let new = submit(&mut root).unwrap();
        settle(&mut root, &old, unauthorized());
        assert_eq!(root.app.conn.phase, ConnPhase::Ready);
        assert!(root.app.works.refresh.deadline().is_none());
        assert!(root.app.toasts.is_empty());
        assert!(root.app.injection_sending());
        assert_eq!(
            root.app.works.injections.active.pending,
            Some(new.operation)
        );
        assert!(submit(&mut root).is_none());
        assert_eq!(root.ui.inject_message.text, "新指令");
        settle(&mut root, &new, accepted());
        assert!(!root.app.injection_sending());
        assert!(root.ui.inject_message.text.is_empty());
    }
}

#[test]
fn confirmed_chat_deletion_drops_active_and_parked_drafts_without_resaving_the_editor() {
    let (mut root, _) = setup();
    root.ui.inject_message = TextEdit::new("原会话另一个草稿");
    select(&mut root, Some("other"), "A");
    root.ui.inject_message = TextEdit::new("保留其他会话");
    let s = select(&mut root, Some("chat"), "B");
    root.ui.inject_message = TextEdit::new("被删除的正文");
    root.app.add_injection_file(s, 0, "first");
    let pending = submit(&mut root).unwrap();
    let _ = root
        .ui
        .inject_message
        .ime(&rune::Ime::Preedit("未确认".into(), None, Vec::new()));
    root.app.works.injections.forget_chat("chat");
    root.app.chat.select(None, None);
    root.app.works.clear_for_chat();
    assert!(root.bind_injection());
    assert!(root.ui.inject_message.text.is_empty());
    assert!(!root.ui.inject_message.is_composing());
    select(&mut root, None, "B");
    assert!(root.app.injection_sending());
    settle(&mut root, &pending, unauthorized());
    assert!(!root.app.injection_sending());
    assert_eq!(root.app.conn.phase, ConnPhase::Ready);
    for work in ["A", "B"] {
        select(&mut root, Some("chat"), work);
        assert!(root.ui.inject_message.text.is_empty());
        assert!(root.app.works.injections.active.files.is_empty());
        assert!(root.app.works.injections.retries.is_empty());
    }
    select(&mut root, Some("other"), "A");
    assert_eq!(root.ui.inject_message.text, "保留其他会话");
}

#[test]
fn confirmed_work_deletion_clears_all_views_of_only_that_work() {
    let (mut root, _) = setup();
    root.ui.inject_message = TextEdit::new("会话中的 A");
    select(&mut root, Some("chat"), "B");
    root.ui.inject_message = TextEdit::new("保留 B");
    select(&mut root, None, "A");
    root.ui.inject_message = TextEdit::new("全局视图中的 A");
    root.app.works.injections.forget_work("A");
    root.app.works.clear_for_chat();
    assert!(root.bind_injection());
    assert!(root.ui.inject_message.text.is_empty());
    for chat in [None, Some("chat")] {
        select(&mut root, chat, "A");
        assert!(root.ui.inject_message.text.is_empty());
    }
    select(&mut root, Some("chat"), "B");
    assert_eq!(root.ui.inject_message.text, "保留 B");
}
