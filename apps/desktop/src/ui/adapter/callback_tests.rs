//! Callback ordering tests run without a worker, network or Rune event loop.

use super::{ChatRead, finish_recovery, finish_window, sync_selection};
use crate::api::ApiError;
use crate::api::dto::{ChatNodeWindow, ChatTreeView};
use crate::app::recovery::Recovery;
use crate::app::state::RevertGroup;
use crate::app::window::{WindowRequest, fixture_node};
use crate::app::{ConnPhase, UiHint};
use crate::ui::Root;

fn selected() -> Root {
    let mut root = Root::new();
    root.app.chat.select(Some("a".into()), Some("main".into()));
    sync_selection(&mut root);
    root.app.works.select("w".into());
    root.ui.composer = rune::TextEdit::new("未发的草稿");
    root.app.conn.phase = ConnPhase::Ready;
    root
}

fn unauthorized() -> ApiError {
    ApiError::Http {
        status: 401,
        body: String::new(),
    }
}

fn missing(entity: &str, id: &str) -> ApiError {
    ApiError::Api {
        status: 404,
        code: "not_found".into(),
        message: "不存在".into(),
        details: serde_json::json!({ "entity": entity, "id": id }),
    }
}

fn jump(root: &mut Root, depth: u32) -> (ChatRead, u64, WindowRequest) {
    let guard = ChatRead::new(root);
    let chat = &mut root.app.chat;
    chat.invalidate_window();
    chat.loading = true;
    (
        guard,
        chat.window_generation,
        WindowRequest::Around {
            node_id: format!("n{depth}"),
            depth,
        },
    )
}

fn page(depth: u32) -> ChatNodeWindow {
    ChatNodeWindow {
        chat_id: "a".into(),
        branch_id: "main".into(),
        nodes: vec![fixture_node(depth)],
        total_in_lineage: 100,
        has_more_before: depth > 0,
        has_more_after: depth < 99,
    }
}

#[test]
fn consecutive_jumps_keep_the_new_loading_state_then_the_new_scroll_target() {
    for first_finishes_last in [false, true] {
        for stale in [Ok(page(10)), Err(unauthorized())] {
            let mut root = selected();
            let (old, old_id, first) = jump(&mut root, 10);
            let (current, current_id, second) = jump(&mut root, 80);
            let app = &mut root.app;
            if !first_finishes_last {
                assert_eq!(
                    finish_window(app, old, old_id, &first, stale.clone()),
                    UiHint::None
                );
                assert!(app.chat.loading && app.chat.nodes.is_empty());
            }
            // An SSE invalidation that arrives during a GET must survive its callback.
            app.chat.stale = true;
            assert_eq!(
                finish_window(app, current, current_id, &second, Ok(page(80))),
                UiHint::Instant
            );
            if first_finishes_last {
                assert_eq!(finish_window(app, old, old_id, &first, stale), UiHint::None);
            }
            assert!(!app.chat.loading && app.chat.stale);
            assert_eq!(app.chat.scroll_to_node.as_deref(), Some("n80"));
            assert_eq!(app.chat.nodes, [fixture_node(80)]);
            assert_eq!(app.conn.phase, ConnPhase::Ready);
            assert!(app.chat.error.is_none() && app.toasts.is_empty());
        }
    }
}

#[test]
fn window_generation_alone_cannot_authorize_a_reply_after_reselection_or_reconnection() {
    for change in ["a-b-a", "stream", "resync", "pending", "context"] {
        let mut root = selected();
        let (guard, generation, request) = jump(&mut root, 10);
        let app = &mut root.app;
        match change {
            "a-b-a" => {
                app.chat.select(Some("b".into()), None);
                app.chat.select(Some("a".into()), Some("main".into()));
                app.chat.invalidate_window();
                app.chat.loading = true;
            }
            "stream" => app.conn.stream_generation += 1,
            "resync" => app.conn.resync_generation += 1,
            "pending" => app.conn.resync_pending = Some(0),
            _ => app.chat.context_generation += 1,
        }
        // Reselecting a Chat resets its local counter. Both GETs can have the same number.
        assert_eq!(app.chat.window_generation, generation);
        for reply in [Ok(page(10)), Err(unauthorized()), Err(missing("chat", "a"))] {
            assert_eq!(
                finish_window(app, guard, generation, &request, reply),
                UiHint::None,
                "{change}"
            );
            assert!(app.chat.loading && app.chat.nodes.is_empty() && app.chat.error.is_none());
            assert!(app.chat.scroll_to_node.is_none() && app.toasts.is_empty());
            assert_eq!(app.conn.phase, ConnPhase::Ready);
        }
    }
}

#[test]
fn ordinary_window_errors_finish_loading_without_retiring_the_chat() {
    for (error, phase) in [
        (unauthorized(), ConnPhase::Unauthorized),
        (missing("chat", "a"), ConnPhase::Ready),
    ] {
        let mut root = selected();
        let (guard, generation, request) = jump(&mut root, 10);
        let app = &mut root.app;
        assert_eq!(
            finish_window(app, guard, generation, &request, Err(error)),
            UiHint::None
        );
        assert_eq!(app.conn.phase, phase);
        assert!(!app.chat.loading && app.chat.error.is_some());
        assert_eq!(app.chat.chat_id.as_deref(), Some("a"));
        assert_eq!(app.works.selected.as_deref(), Some("w"));
        assert_eq!(root.ui.composer.text, "未发的草稿");
    }
}

#[test]
fn newer_tree_switches_branches_without_installing_the_old_page() {
    let mut root = selected();
    let (guard, generation, request) = jump(&mut root, 10);
    let app = &mut root.app;
    app.chat.tree = Some(ChatTreeView {
        chat_id: "a".into(),
        active_branch_id: "new".into(),
        active_leaf_node_id: None,
        streaming_turn_id: None,
        streaming_turn_start_seq: None,
        branches: vec![],
        nodes: vec![],
    });
    assert_eq!(
        finish_window(app, guard, generation, &request, Ok(page(10))),
        UiHint::Instant
    );
    assert_eq!(app.chat.branch_id.as_deref(), Some("new"));
    assert!(!app.chat.loading && app.chat.stale && app.chat.nodes.is_empty());
    assert!(app.chat.scroll_to_node.is_none());
}

fn recovering() -> (Root, Recovery) {
    let mut root = selected();
    let conn = &mut root.app.conn;
    conn.phase = ConnPhase::Connecting;
    conn.has_applied_cursor = true;
    conn.applied_seq = 91;
    conn.applied_epoch = Some("previous".into());
    conn.stream_epoch = Some("next".into());
    conn.resync_pending = Some(0);
    let ticket = Recovery::begin(&mut root.app, 0..0).unwrap();
    (root, ticket)
}

fn assert_uncommitted(root: &Root) {
    let conn = &root.app.conn;
    assert!(conn.has_applied_cursor);
    assert_eq!(conn.applied_seq, 91);
    assert_eq!(conn.applied_epoch.as_deref(), Some("previous"));
    assert_eq!(conn.resync_pending, Some(0));
}

#[test]
fn retired_recovery_cannot_release_a_replacement_with_the_same_target() {
    for error in [unauthorized(), missing("chat", "a"), missing("work", "w")] {
        let (mut root, old) = recovering();
        root.app.conn.resync_in_flight = false;
        let replacement = Recovery::begin(&mut root.app, 0..0).unwrap();
        assert!(!finish_recovery(&mut root, old, Err(error)));
        assert!(root.app.conn.resync_in_flight && !root.app.conn.resync_rediscover);
        assert!(root.app.toasts.is_empty());
        assert_eq!(replacement.status(&root.app), super::Status::Current);
        assert_uncommitted(&root);
    }
}

#[test]
fn superseded_recovery_restarts_immediately_without_applying_an_old_failure() {
    for change in ["chat", "work", "window", "approval", "lease"] {
        for error in [unauthorized(), missing("chat", "a"), missing("work", "w")] {
            let (mut root, ticket) = recovering();
            root.app.conn.resync_attempts = 3;
            match change {
                "chat" => {
                    root.app.chat.select(Some("b".into()), None);
                    root.app.chat.select(Some("a".into()), Some("main".into()));
                }
                "work" => {
                    root.app.works.select("other".into());
                    root.app.works.select("w".into());
                }
                "window" => root.app.chat.invalidate_window(),
                "approval" => root.app.approvals_generation += 1,
                _ => root.app.lease_generation += 1,
            }
            assert!(finish_recovery(&mut root, ticket, Err(error)), "{change}");
            let app = &root.app;
            assert_eq!(app.chat.chat_id.as_deref(), Some("a"));
            assert_eq!(app.works.selected.as_deref(), Some("w"));
            assert_eq!(app.conn.phase, ConnPhase::Connecting);
            assert!(!app.conn.resync_in_flight && !app.conn.resync_rediscover);
            assert_eq!((app.conn.resync_retry_at_ms, app.conn.resync_attempts), (0, 0));
            assert!(app.toasts.is_empty() && app.conn.last_error.is_none());
            assert_uncommitted(&root);
            assert!(Recovery::begin(&mut root.app, 0..0).is_some());
        }
    }
}

#[test]
fn current_recovery_retries_401_and_unrelated_404_without_dropping_the_selection() {
    let mut missing_route = missing("chat", "a");
    if let ApiError::Api { code, .. } = &mut missing_route {
        *code = "route_not_found".into();
    }
    for (error, rediscover) in [
        (unauthorized(), true),
        (
            ApiError::Http {
                status: 404,
                body: String::new(),
            },
            false,
        ),
        (missing_route, false),
        (missing("chat", "b"), false),
        (missing("work", "other"), false),
        (missing("chat_branch", "a"), false),
        (missing("checkpoint", "w"), false),
    ] {
        let (mut root, ticket) = recovering();
        assert!(finish_recovery(&mut root, ticket, Err(error)));
        let app = &root.app;
        assert_eq!(app.chat.chat_id.as_deref(), Some("a"));
        assert_eq!(app.works.selected.as_deref(), Some("w"));
        assert_eq!(app.conn.phase, ConnPhase::Offline);
        assert_eq!(app.conn.resync_rediscover, rediscover);
        assert_eq!(app.conn.resync_attempts, 1);
        assert!(!app.conn.resync_in_flight && app.conn.resync_retry_at_ms > 0);
        assert!(app.conn.last_error.is_some());
        assert_eq!(root.ui.composer.text, "未发的草稿");
        assert_uncommitted(&root);
    }
}

#[test]
fn exact_404_retires_only_the_missing_selection_and_parks_chat_input_for_recovery() {
    for (entity, id) in [("chat", "a"), ("work", "w")] {
        let (mut root, ticket) = recovering();
        root.app.revert_groups.insert(
            "a".into(),
            vec![RevertGroup {
                id: "r".into(),
                count: 2,
            }],
        );
        assert!(finish_recovery(&mut root, ticket, Err(missing(entity, id))));
        let app = &root.app;
        assert!(app.works.selected.is_none());
        if entity == "chat" {
            assert!(app.chat.chat_id.is_none() && app.draft_owner.is_none());
            assert!(root.ui.bound_chat_id.is_none() && root.ui.composer.text.is_empty());
            assert_eq!(
                app.saved_drafts[&("a".into(), "main".into())].content,
                "未发的草稿"
            );
            assert!(!app.revert_groups.contains_key("a"));
        } else {
            assert_eq!(app.chat.chat_id.as_deref(), Some("a"));
            assert_eq!(app.chat.branch_id.as_deref(), Some("main"));
            assert_eq!(root.ui.composer.text, "未发的草稿");
            assert_eq!(app.revert_groups["a"][0].id, "r");
        }
        assert!(!app.conn.resync_in_flight && !app.conn.resync_rediscover);
        assert_eq!((app.conn.resync_retry_at_ms, app.conn.resync_attempts), (0, 0));
        assert_uncommitted(&root);
        assert!(Recovery::begin(&mut root.app, 0..0).is_some());
    }
}
