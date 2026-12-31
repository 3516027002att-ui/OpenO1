//! Exercise the actual reducers and request tickets without a worker or event loop.
use super::*;
use crate::api::dto::{
    DaemonEventEnvelope, DreamRun, DreamTriggerKind, EventMsg, MemoryLayer, MemoryTrack,
    ModelBinding, ModelBindingDeleteResponse, ThinkingThread, UpsertModelBinding,
};
use crate::app::events::apply_event;

fn ready() -> Root {
    let mut root = Root::new();
    root.app.conn.phase = ConnPhase::Ready;
    root
}

#[test]
fn late_read_never_clears_a_newer_spinner_or_an_unrelated_provider_test() {
    let mut root = ready();
    let old = root.app.begin_panel_read(Read::Providers);
    let current = root.app.begin_panel_read(Read::Providers);
    assert!(!root.app.finish_panel_read(&Read::Providers, old));
    assert!(root.app.models.loading);

    let first = Read::ProviderTest("one".into());
    let second = Read::ProviderTest("two".into());
    let old_test = root.app.begin_panel_read(first.clone());
    let other_test = root.app.begin_panel_read(second.clone());
    provider_changed(&mut root, "one");
    assert!(!root.app.models.loading);
    assert!(!root.app.finish_panel_read(&Read::Providers, current));
    assert!(!root.app.finish_panel_read(&first, old_test));
    assert!(root.app.finish_panel_read(&second, other_test));
}

#[test]
fn disconnect_discards_daemon_data_and_rejects_late_callbacks_after_reconnect() {
    let mut root = ready();
    root.app.client = Some(Client::new("http://localhost".into(), "old".into()));
    root.app.models.error = Some("old error".into());
    root.app.models.settings.insert("old".into(), true.into());
    root.app.models.bindings_ready = true;
    root.app.memory.error = Some("old error".into());
    root.app.memory.selected_thread = Some("old thread".into());
    root.app.memory.layer = Some(MemoryLayer::LA2);
    root.app.memory.status = Some(MemoryStatus::Deleted);
    let read = root.app.begin_panel_read(Read::Memories);
    let write = root.app.begin_panel_write(Write::Provider).unwrap();
    super::super::mark_stream_interruption(&mut root);
    root.app.client = Some(Client::new("http://localhost".into(), "new".into()));
    root.app.conn.phase = ConnPhase::Ready;
    let app = &mut root.app;
    assert!(app.models.settings.is_empty() && app.models.error.is_none());
    assert!(!app.models.bindings_ready && !app.models.provider_write_pending);
    assert!(app.memory.error.is_none() && app.memory.selected_thread.is_none());
    assert_eq!(app.memory.layer, Some(MemoryLayer::LA2));
    assert_eq!(app.memory.status, Some(MemoryStatus::Deleted));

    let current_read = app.begin_panel_read(Read::Memories);
    let current_write = app.begin_panel_write(Write::Provider).unwrap();
    assert!(!app.finish_panel_read(&Read::Memories, read));
    assert!(!app.finish_panel_write(&Write::Provider, write));
    assert!(app.memory.loading && app.models.provider_write_pending);
    assert!(app.finish_panel_read(&Read::Memories, current_read));
    assert!(app.finish_panel_write(&Write::Provider, current_write));
}

#[test]
fn callbacks_cannot_cross_recovery_or_release_newer_write_tickets() {
    let mut root = ready();
    let app = &mut root.app;
    let read = app.begin_panel_read(Read::Bindings);
    let write = app.begin_panel_write(Write::Binding).unwrap();
    app.conn.resync_pending = Some(0);
    assert!(!app.finish_panel_read(&Read::Bindings, read));
    assert!(!app.finish_panel_write(&Write::Binding, write));
    app.conn.resync_pending = None;
    let old = app.begin_panel_write(Write::Binding).unwrap();
    app.conn.resync_generation += 1;
    let new = app.begin_panel_write(Write::Binding).unwrap();
    assert!(!app.finish_panel_write(&Write::Binding, old));
    assert!(app.begin_panel_write(Write::Binding).is_none());
    assert!(app.finish_panel_write(&Write::Binding, new));
}

fn binding(role: &str, model_id: &str) -> ModelBinding {
    ModelBinding {
        role: role.into(),
        provider_id: "provider".into(),
        model_id: model_id.into(),
        reasoning_effort: None,
        temperature_bps: Some(7000),
        max_output_tokens: Some(2048),
        updated_at_ms: 1,
    }
}

fn binding_request(saved: &ModelBindingsResponse) -> PutModelBindingsRequest {
    PutModelBindingsRequest {
        bindings: saved
            .bindings
            .iter()
            .map(|b| UpsertModelBinding {
                role: format!(" {} ", b.role),
                provider_id: b.provider_id.clone(),
                model_id: b.model_id.clone(),
                reasoning_effort: b.reasoning_effort,
                temperature_bps: b.temperature_bps,
                max_output_tokens: b.max_output_tokens,
            })
            .collect(),
    }
}

#[test]
fn binding_put_merges_only_written_roles_and_delete_retires_older_get() {
    let mut root = ready();
    let initial = ModelBindingsResponse {
        bindings: vec![binding("a", "old"), binding("b", "keep")],
        resolved: Vec::new(),
    };
    assert!(refresh_bindings_if_needed(&mut root));
    apply::bindings(&mut root.app, Ok(initial));
    assert!(!refresh_bindings_if_needed(&mut root));
    let saved = ModelBindingsResponse {
        bindings: vec![binding("a", "first"), binding("a", "last")],
        resolved: Vec::new(),
    };
    verify_bindings(&binding_request(&saved), &saved).unwrap();
    let old = root.app.begin_panel_read(Read::Bindings);
    finish_binding_change(&mut root, Ok(saved), apply::bindings_saved);
    assert!(!root.app.finish_panel_read(&Read::Bindings, old));
    assert_eq!(
        root.app.models.bindings,
        [binding("a", "last"), binding("b", "keep")]
    );
    assert!(!root.app.models.bindings_ready);
    let old = root.app.begin_panel_read(Read::Bindings);
    finish_binding_change(
        &mut root,
        Ok(ModelBindingDeleteResponse {
            deleted: true,
            role: "a".into(),
            resolved: Vec::new(),
        }),
        apply::binding_deleted,
    );
    assert!(!root.app.finish_panel_read(&Read::Bindings, old));
    assert_eq!(root.app.models.bindings, [binding("b", "keep")]);
}

#[test]
fn malformed_binding_receipts_do_not_invalidate_a_valid_snapshot_request() {
    let mut root = ready();
    let saved = ModelBindingsResponse {
        bindings: vec![binding("a", "one"), binding("b", "two")],
        resolved: Vec::new(),
    };
    let req = binding_request(&saved);
    let old = root.app.begin_panel_read(Read::Bindings);
    for change in 0..4 {
        let mut bad = saved.clone();
        match change {
            0 => bad.bindings.truncate(1),
            1 => bad.bindings.swap(0, 1),
            2 => bad.bindings[0].temperature_bps = None,
            _ => bad.bindings[1].provider_id = "wrong".into(),
        }
        let error = verify_bindings(&req, &bad).unwrap_err();
        finish_binding_change(&mut root, Err(error), apply::bindings_saved);
        assert!(root.app.models.bindings.is_empty());
    }
    assert!(root.app.finish_panel_read(&Read::Bindings, old));
}

fn entry(id: &str, chain: &str, version: u64) -> MemoryEntry {
    MemoryEntry {
        id: id.into(),
        chain_id: chain.into(),
        previous_version_id: None,
        track: MemoryTrack::Active,
        layer: MemoryLayer::LA2,
        status: MemoryStatus::Active,
        version,
        user_locked: false,
        anchor_handle: String::new(),
        title: String::new(),
        summary_text: String::new(),
        detail_text: String::new(),
        tags: vec![],
        source_chat_id: None,
        source_node_range: None,
        confidence_bps: 10_000,
        salience_bps: 10_000,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_confirmed_at_ms: 0,
    }
}

#[test]
fn memory_writes_share_a_lock_per_chain_and_reject_an_unrelated_receipt() {
    let mut root = ready();
    let app = &mut root.app;
    app.memory.entries = vec![
        entry("a1", "a1", 1),
        entry("a2", "a1", 2),
        entry("b", "b", 1),
    ];
    let (first, chain) = memory_target(app, "a1");
    let (second, _) = memory_target(app, "a2");
    let (unrelated, _) = memory_target(app, "b");
    let pending = app.begin_panel_write(first.clone()).unwrap();
    assert!(app.begin_panel_write(second).is_none());
    assert!(app.begin_panel_write(unrelated).is_some());
    assert!(app.finish_panel_write(&first, pending));
    assert!(verify_active_memory(&entry("b", "b", 1), chain.as_deref()).is_err());
    assert!(verify_active_memory(&entry("a1", "a1", 1), chain.as_deref()).is_ok());
    assert_eq!(
        memory_target(app, "missing"),
        (Write::Memory(Some("missing".into())), None)
    );
}

#[test]
fn restoring_history_replaces_the_active_head_and_late_older_data_cannot_revert_it() {
    let mut root = ready();
    let current = entry("a3", "a1", 3);
    let unchanged = entry("b", "b", 1);
    root.app.memory.entries = vec![current.clone(), unchanged.clone()];
    let old = root.app.begin_panel_read(Read::Memories);
    let recall = root.app.begin_panel_read(Read::Recall);
    let mut restored = entry("a4", "a1", 4);
    restored.previous_version_id = Some("a3".into());
    verify_active_memory(&restored, Some("a1")).unwrap();
    save_memory(
        &mut root,
        Ok(MemoryResponse {
            memory: restored.clone(),
        }),
    );
    assert!(!root.app.finish_panel_read(&Read::Memories, old));
    assert!(!root.app.finish_panel_read(&Read::Recall, recall));
    save_memory(&mut root, Ok(MemoryResponse { memory: current }));
    assert_eq!(root.app.memory.entries, [restored, unchanged]);
}

#[test]
fn memory_saved_after_switching_filters_does_not_insert_into_the_new_list() {
    let mut root = ready();
    for (layer, status) in [
        (Some(MemoryLayer::LP1), None),
        (None, Some(MemoryStatus::Superseded)),
        (None, Some(MemoryStatus::Deleted)),
    ] {
        root.app.memory.layer = layer;
        root.app.memory.status = status;
        save_memory(
            &mut root,
            Ok(MemoryResponse {
                memory: entry("a", "a", 1),
            }),
        );
        assert!(root.app.memory.entries.is_empty());
    }
}

#[test]
fn merged_or_missing_thread_retires_its_entries_but_a_failed_list_keeps_selection() {
    for missing in [true, false] {
        let mut root = ready();
        let app = &mut root.app;
        app.memory.selected_thread = Some("source".into());
        app.memory.thread_entries.insert("source".into(), vec![]);
        let old = app.begin_panel_read(Read::Entries);
        finish_threads(app, Err(ApiError::Invalid("test".into())));
        assert!(app.panel_read_pending(&Read::Entries));
        assert_eq!(app.memory.selected_thread.as_deref(), Some("source"));
        let mut threads = vec![];
        if !missing {
            threads.push(ThinkingThread {
                id: "source".into(),
                topic: String::new(),
                slug: String::new(),
                summary_line: String::new(),
                status: ThinkingThreadStatus::Merged,
                merged_into_thread_id: Some("target".into()),
                version: 2,
                user_locked: false,
                created_at_ms: 0,
                updated_at_ms: 1,
            });
        }
        finish_threads(app, Ok(ThinkingThreadsResponse { threads }));
        assert!(!app.finish_panel_read(&Read::Entries, old));
        assert!(app.memory.thread_entries.is_empty());
        assert!(app.memory.selected_thread.is_none());
    }
}

fn run(status: DreamRunStatus) -> DreamRun {
    let finished = status != DreamRunStatus::Running;
    DreamRun {
        id: "manual".into(),
        trigger_kind: DreamTriggerKind::Manual,
        status,
        started_at_ms: 1,
        finished_at_ms: finished.then_some(2),
        nodes_digested: 0,
        memories_created: u64::from(finished),
        memories_updated: 0,
        edges_created: 0,
        threads_updated: 0,
        titles_updated: 0,
        images_captioned: 0,
        tokens_used: if finished { 42 } else { 0 },
        changes: vec![],
        error_message: None,
    }
}

fn lifecycle(app: &mut AppState, seq: u64, status: &str) {
    let event = DaemonEventEnvelope {
        seq,
        ts_ms: seq,
        scope: Default::default(),
        event: EventMsg::DreamLifecycle {
            run_id: "manual".into(),
            status: status.into(),
            summary: None,
        },
    };
    assert!(apply_event(app, event).applied);
}

#[test]
fn dream_cancel_is_independent_and_cannot_invent_a_terminal_state() {
    for cancelled in [true, false] {
        let mut root = ready();
        root.app
            .memory
            .dream_runs
            .push(run(DreamRunStatus::Running));
        let old = root.app.begin_panel_read(Read::DreamRuns);
        let trigger = root.app.begin_panel_write(Write::DreamRun).unwrap();
        let cancel = root.app.begin_panel_write(Write::DreamCancel).unwrap();
        assert!(root.app.begin_panel_write(Write::DreamRun).is_none());
        assert!(root.app.begin_panel_write(Write::DreamCancel).is_none());
        assert!(root.app.finish_panel_write(&Write::DreamCancel, cancel));
        finish_dream_cancel(&mut root, Ok(DreamCancelResponse { cancelled }));
        assert!(!root.app.finish_panel_read(&Read::DreamRuns, old));
        assert!(root.app.memory.dream_runs_stale);
        assert!(!root.app.memory.dream_data_stale);
        assert_eq!(root.app.memory.dream_runs, [run(DreamRunStatus::Running)]);
        assert!(root.app.finish_panel_write(&Write::DreamRun, trigger));
    }
}

#[test]
fn dream_final_receipt_refreshes_data_without_sse_and_keeps_counters_in_both_orders() {
    for http_first in [true, false] {
        let mut root = ready();
        root.app
            .memory
            .dream_runs
            .push(run(DreamRunStatus::Running));
        let old = root.app.begin_panel_read(Read::Memories);
        let completed = run(DreamRunStatus::Completed);
        if !http_first {
            lifecycle(&mut root.app, 1, "completed");
            assert_eq!(
                root.app.memory.dream_runs[0].status,
                DreamRunStatus::Completed
            );
        }
        finish_dream_trigger(
            &mut root,
            Ok(DreamTriggerResponse {
                run: completed.clone(),
            }),
        );
        assert!(!root.app.finish_panel_read(&Read::Memories, old));
        assert!(root.app.memory.dream_data_stale && root.app.memory.dream_runs_stale);
        if http_first {
            lifecycle(&mut root.app, 1, "running");
            assert_eq!(root.app.memory.dream_runs[0], completed);
            lifecycle(&mut root.app, 2, "completed");
        }
        let toasts = root.app.toasts.len();
        finish_dream_trigger(
            &mut root,
            Ok(DreamTriggerResponse {
                run: run(DreamRunStatus::Running),
            }),
        );
        assert_eq!(root.app.toasts.len(), toasts);
        assert_eq!(root.app.memory.dream_runs, [completed]);
    }
}

#[test]
fn hidden_dream_completion_retires_all_old_gets_and_reuses_new_page_reads_once() {
    let mut root = ready();
    let app = &mut root.app;
    app.memory.layer = Some(MemoryLayer::LP2);
    app.memory.selected_thread = Some("selected".into());
    let pending = [
        Read::Memories,
        Read::Recall,
        Read::Mesh,
        Read::Threads,
        Read::Entries,
        Read::DreamConfig,
        Read::DreamRuns,
    ]
    .map(|key| (key.clone(), app.begin_panel_read(key)));
    let unrelated = app.begin_panel_read(Read::Bindings);
    lifecycle(app, 1, "running");
    assert!(app.panel_read_pending(&Read::Memories));
    assert!(!app.memory.dream_data_stale);
    lifecycle(app, 2, "budget_capped");
    for (key, stamp) in pending {
        assert!(!app.finish_panel_read(&key, stamp));
    }
    assert!(app.finish_panel_read(&Read::Bindings, unrelated));
    assert!(!app.memory.loading);
    app.client = Some(Client::new("http://localhost".into(), "fake".into()));
    assert!(take_dream_refresh(app).is_empty());
    app.nav.screen = Screen::Settings;
    app.nav.settings_tab = crate::app::state::SettingsTab::Memory;
    app.conn.resync_pending = Some(0);
    assert!(take_dream_refresh(app).is_empty());
    app.conn.resync_pending = None;
    let mesh = app.begin_panel_read(Read::Mesh);
    let recall = app.begin_panel_read(Read::Recall);
    let commands = take_dream_refresh(app);
    assert!(matches!(
        commands.as_slice(),
        [
            Command::LoadDreamRuns,
            Command::LoadMemories { layer: Some(MemoryLayer::LP2), status: None },
            Command::LoadThreads,
            Command::LoadDreamConfig,
            Command::LoadThreadEntries { thread_id },
        ] if thread_id == "selected"
    ));
    assert!(app.finish_panel_read(&Read::Mesh, mesh));
    assert!(app.finish_panel_read(&Read::Recall, recall));
    assert!(take_dream_refresh(app).is_empty());
    assert!(!app.memory.dream_runs_stale && !app.memory.dream_data_stale);
}
