//! A panel owns one visible result per read key. Accept callbacks only while
//! their operation and connection still own that key, including on error.
use crate::api::dto::{
    DreamCancelResponse, DreamRunStatus, DreamTriggerResponse, MemoryEntry, MemoryResponse,
    MemoryStatus, ModelBindingsResponse, PutModelBindingsRequest, ThinkingThreadStatus,
    ThinkingThreadsResponse,
};
use crate::api::{ApiError, Client};
use crate::app::panels::{PanelRead as Read, PanelWrite as Write};
use crate::app::{AppState, Command, ConnPhase, Screen, ToastKind, UiHint, apply};
use crate::features::{memory, models, projects};
use crate::ui::{Root, models_view};

fn read<T, W, A>(root: &mut Root, client: Client, key: Read, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut AppState, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    let stamp = root.app.begin_panel_read(key.clone());
    super::spawn_job(root, client, work, move |root, result| {
        if !root.app.finish_panel_read(&key, stamp) {
            return UiHint::None;
        }
        apply_fn(&mut root.app, result)
    });
}

fn write<T, W, A>(root: &mut Root, client: Client, key: Write, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut Root, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    let Some(stamp) = root.app.begin_panel_write(key.clone()) else {
        return;
    };
    super::spawn_job(root, client, work, move |root, result| {
        if !root.app.finish_panel_write(&key, stamp) {
            return UiHint::None;
        }
        apply_fn(root, result)
    });
}

fn verify(matches: bool) -> Result<(), ApiError> {
    matches
        .then_some(())
        .ok_or_else(|| ApiError::Decode("回执与请求不一致，请刷新后核对".into()))
}

fn verify_bindings(
    req: &PutModelBindingsRequest,
    saved: &ModelBindingsResponse,
) -> Result<(), ApiError> {
    // The storage batch preserves order, including repeated roles.
    verify(
        req.bindings.len() == saved.bindings.len()
            && req
                .bindings
                .iter()
                .zip(&saved.bindings)
                .all(|(input, got)| {
                    input.role.trim() == got.role
                        && input.provider_id == got.provider_id
                        && input.model_id == got.model_id
                        && input.reasoning_effort == got.reasoning_effort
                        && input.temperature_bps == got.temperature_bps
                        && input.max_output_tokens == got.max_output_tokens
                }),
    )
}

fn provider_changed(root: &mut Root, id: &str) {
    root.app.invalidate_panel_read(&Read::Providers);
    root.app
        .invalidate_panel_read(&Read::ProviderTest(id.to_owned()));
    root.app.models.test_results.remove(id);
}

fn finish_binding_change<T>(
    root: &mut Root,
    result: Result<T, ApiError>,
    apply_change: fn(&mut AppState, Result<T, ApiError>) -> UiHint,
) -> UiHint {
    let reload = result.is_ok() && root.app.panel_read_pending(&Read::Bindings);
    if reload {
        root.app.invalidate_panel_read(&Read::Bindings);
    }
    let hint = apply_change(&mut root.app, result);
    if reload {
        super::dispatch(root, Command::LoadBindings);
    }
    hint
}

// Historical rows have distinct IDs but share one mutable active head.
fn memory_target(app: &AppState, id: &str) -> (Write, Option<String>) {
    let chain = app
        .memory
        .entries
        .iter()
        .find(|m| m.id == id)
        .map(|m| m.chain_id.clone());
    let key = Write::Memory(Some(chain.as_deref().unwrap_or(id).to_owned()));
    (key, chain)
}

fn verify_active_memory(entry: &MemoryEntry, chain: Option<&str>) -> Result<(), ApiError> {
    verify(
        !entry.id.is_empty()
            && !entry.chain_id.is_empty()
            && chain.is_none_or(|id| id == entry.chain_id)
            && entry.status == MemoryStatus::Active
            && entry.version > 0,
    )
}

fn refresh_memories(root: &mut Root) {
    let layer = root.app.memory.layer;
    let status = root.app.memory.status;
    super::dispatch(root, Command::LoadMemories { layer, status });
}

fn memory_changed(root: &mut Root) {
    root.app.invalidate_panel_read(&Read::Memories);
    root.app.invalidate_panel_read(&Read::Recall);
    root.app.memory.recall_hits.clear();
    refresh_memories(root);
}

fn save_memory(root: &mut Root, result: Result<MemoryResponse, ApiError>) -> UiHint {
    let saved = result.is_ok();
    let hint = apply::memory_saved(&mut root.app, result);
    if saved {
        root.ui.memory_create_open = false;
        root.ui.memory_edit_id = None;
        memory_changed(root);
    }
    hint
}

fn finish_threads(app: &mut AppState, result: Result<ThinkingThreadsResponse, ApiError>) -> UiHint {
    if let Ok(r) = &result {
        if app.memory.selected_thread.as_ref().is_some_and(|id| {
            !r.threads
                .iter()
                .any(|t| &t.id == id && t.status != ThinkingThreadStatus::Merged)
        }) {
            app.memory.selected_thread = None;
            app.invalidate_panel_read(&Read::Entries);
        }
        app.memory
            .thread_entries
            .retain(|id, _| Some(id) == app.memory.selected_thread.as_ref());
    }
    apply::threads(app, result)
}

fn finish_dream_trigger(root: &mut Root, result: Result<DreamTriggerResponse, ApiError>) -> UiHint {
    if let Ok(response) = &result {
        if response.run.status != DreamRunStatus::Running {
            root.app.invalidate_dream_data();
        } else if root
            .app
            .memory
            .dream_runs
            .iter()
            .any(|run| run.id == response.run.id && run.status != DreamRunStatus::Running)
        {
            // Do not announce a late "running" response over a known final status.
            return UiHint::None;
        }
        root.app.invalidate_dream_runs();
    }
    apply::dream_triggered(&mut root.app, result)
}

fn finish_dream_cancel(root: &mut Root, result: Result<DreamCancelResponse, ApiError>) -> UiHint {
    if result.is_ok() {
        // Acknowledges the cancellation request. Only a final run can confirm it.
        root.app.invalidate_dream_runs();
    }
    apply::dream_cancelled(&mut root.app, result)
}

fn refresh_bindings_if_needed(root: &mut Root) -> bool {
    if root.app.models.bindings_ready {
        return false;
    }
    root.app
        .toast(ToastKind::Warning, "角色绑定尚未加载，请刷新完成后再提交");
    if !root.app.panel_read_pending(&Read::Bindings) {
        super::dispatch(root, Command::LoadBindings);
    }
    true
}

/// Coalesce lifecycle events from a single SSE batch. An idle frame never
/// starts a request. A completed Dream can have changed all memory views.
fn take_dream_refresh(app: &mut AppState) -> Vec<Command> {
    let mut commands = Vec::new();
    if !(app.memory.dream_runs_stale || app.memory.dream_data_stale)
        || app.conn.phase != ConnPhase::Ready
        || app.conn.resync_pending.is_some()
        || app.client.is_none()
        || app.is_preview()
        || app.nav.screen != Screen::Settings
        || app.nav.settings_tab != crate::app::state::SettingsTab::Memory
    {
        return commands;
    }
    if std::mem::take(&mut app.memory.dream_runs_stale) && !app.panel_read_pending(&Read::DreamRuns)
    {
        commands.push(Command::LoadDreamRuns);
    }
    if std::mem::take(&mut app.memory.dream_data_stale) {
        // Any pending read started *after* invalidation, e.g. on entering the page.
        for (key, cmd) in [
            (
                Read::Memories,
                Command::LoadMemories {
                    layer: app.memory.layer,
                    status: app.memory.status,
                },
            ),
            (Read::Mesh, Command::LoadMesh),
            (Read::Threads, Command::LoadThreads),
            (Read::DreamConfig, Command::LoadDreamConfig),
        ] {
            if !app.panel_read_pending(&key) {
                commands.push(cmd);
            }
        }
        if let Some(thread_id) = app.memory.selected_thread.clone()
            && !app.panel_read_pending(&Read::Entries)
        {
            commands.push(Command::LoadThreadEntries { thread_id });
        }
    }
    commands
}

pub(super) fn poll(root: &mut Root) -> bool {
    let commands = take_dream_refresh(&mut root.app);
    let changed = !commands.is_empty();
    for cmd in commands {
        super::dispatch(root, cmd);
    }
    changed
}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    if root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some() {
        root.app.toast(ToastKind::Warning, "连接恢复后再操作");
        return;
    }
    match cmd {
        C::LoadProviders => read(
            root,
            client,
            Read::Providers,
            |c| models::providers(c, None),
            apply::providers,
        ),
        C::UpsertProvider { req } => {
            let generation = root.ui.provider_form_generation;
            write(
                root,
                client,
                Write::Provider,
                move |c| {
                    let r = models::upsert_provider(c, &req)?;
                    let expected_url = if req.kind == crate::api::dto::ModelProviderKind::Llm {
                        openo1_protocol::normalize_provider_base_url(&req.base_url)
                    } else {
                        req.base_url.trim().to_owned()
                    };
                    verify(
                        !r.provider.id.is_empty()
                            && req.id.as_ref().is_none_or(|id| id == &r.provider.id)
                            && r.provider.name == req.name.trim()
                            && r.provider.kind == req.kind
                            && r.provider.dialect == req.dialect
                            && r.provider.base_url == expected_url,
                    )?;
                    Ok(r)
                },
                move |root, result| {
                    let reload = result.is_ok() && root.app.panel_read_pending(&Read::Providers);
                    if let Ok(r) = &result {
                        provider_changed(root, &r.provider.id);
                        models_view::provider_saved(root, generation);
                    }
                    let hint = apply::provider_upsert(&mut root.app, result);
                    if reload {
                        super::dispatch(root, C::LoadProviders);
                    }
                    hint
                },
            );
        }
        C::DeleteProvider { id } => write(
            root,
            client,
            Write::Provider,
            move |c| {
                let r = models::delete_provider(c, &id)?;
                verify(r.deleted && r.id == id)?;
                Ok(r)
            },
            |root, result| {
                let reload = result.is_ok() && root.app.panel_read_pending(&Read::Providers);
                if let Ok(r) = &result {
                    provider_changed(root, &r.id);
                    models_view::provider_deleted(root, &r.id);
                }
                let hint = apply::provider_deleted(&mut root.app, result);
                if reload {
                    super::dispatch(root, C::LoadProviders);
                }
                hint
            },
        ),
        C::UpsertModelProfile {
            provider_id,
            model_id,
            req,
        } => {
            let pid = provider_id.clone();
            let mid = model_id.clone();
            write(
                root,
                client,
                Write::ModelProfile,
                move |c| {
                    let r = models::upsert_model_profile(c, &pid, &mid, &req)?;
                    verify(r.profile.provider_id == pid && r.profile.model_id == mid)?;
                    Ok(r)
                },
                move |root, result| {
                    let reload = result.is_ok();
                    if result.is_ok() {
                        models_view::profile_saved(root, &provider_id, &model_id);
                    }
                    let hint = apply::model_profile_saved(&mut root.app, result);
                    if reload {
                        super::dispatch(root, C::LoadProviders);
                    }
                    hint
                },
            );
        }
        C::DeleteModelProfile {
            provider_id,
            model_id,
        } => {
            let pid = provider_id.clone();
            let mid = model_id.clone();
            write(
                root,
                client,
                Write::ModelProfile,
                move |c| {
                    let r = models::delete_model_profile(c, &pid, &mid)?;
                    verify(r.deleted && r.provider_id == pid && r.model_id == mid)?;
                    Ok(r)
                },
                move |root, result| {
                    if result.is_ok() {
                        models_view::profile_saved(root, &provider_id, &model_id);
                    }
                    apply::model_profile_deleted(&mut root.app, result)
                },
            );
        }
        C::LoadSettings => read(
            root,
            client,
            Read::Settings,
            models::settings,
            apply::settings,
        ),
        C::SetSearchPublicFallback { enabled } => write(
            root,
            client,
            Write::SearchFallback,
            move |c| {
                crate::features::system::put_setting(
                    c,
                    "search_allow_public_fallback",
                    serde_json::json!(enabled),
                )?;
                models::settings(c)
            },
            |root: &mut Root, res| apply::settings(&mut root.app, res),
        ),
        C::TestProvider { id } => {
            root.app.models.test_results.remove(&id);
            read(
                root,
                client,
                Read::ProviderTest(id.clone()),
                move |c| {
                    let r = models::test_provider(c, &id)?;
                    verify(r.provider_id == id)?;
                    Ok(r)
                },
                apply::provider_test,
            );
        }
        C::LoadBindings => read(
            root,
            client,
            Read::Bindings,
            models::bindings,
            apply::bindings,
        ),
        C::PutBindings { req } => {
            if refresh_bindings_if_needed(root) {
                return;
            }
            write(
                root,
                client,
                Write::Binding,
                move |c| {
                    let r = models::put_bindings(c, &req)?;
                    verify_bindings(&req, &r)?;
                    Ok(r)
                },
                |root, result| {
                    let ok = result.is_ok();
                    let hint = finish_binding_change(root, result, apply::bindings_saved);
                    if ok {
                        root.ui.binding_provider = rune::TextEdit::new("");
                        root.ui.binding_model = rune::TextEdit::new("");
                        root.ui.binding_effort = None;
                        root.ui.binding_temp_bps = rune::TextEdit::new("");
                        root.ui.binding_max_tokens = rune::TextEdit::new("");
                        root.ui.binding_params_explicit = None;
                    }
                    hint
                },
            );
        }
        C::DeleteBinding { role } => {
            if refresh_bindings_if_needed(root) {
                return;
            }
            write(
                root,
                client,
                Write::Binding,
                move |c| {
                    let r = models::delete_binding(c, &role)?;
                    verify(r.deleted && r.role == role)?;
                    Ok(r)
                },
                |root, result| finish_binding_change(root, result, apply::binding_deleted),
            );
        }
        C::LoadMemories { layer, status } => {
            let view = &mut root.app.memory;
            if view.layer != layer || view.status != status {
                view.layer = layer;
                view.status = status;
                view.error = None;
            }
            read(
                root,
                client,
                Read::Memories,
                move |c| {
                    let r = memory::memories(c, layer, status)?;
                    verify(r.memories.iter().all(|m| {
                        layer.is_none_or(|l| l == m.layer) && m.status == status.unwrap_or_default()
                    }))?;
                    Ok(r)
                },
                move |app, res| {
                    if app.memory.layer != layer || app.memory.status != status {
                        return UiHint::None;
                    }
                    apply::memories(app, res)
                },
            );
        }
        C::CreateMemory { req } => write(
            root,
            client,
            Write::Memory(None),
            move |c| {
                let r = memory::create(c, &req)?;
                verify_active_memory(&r.memory, Some(&r.memory.id))?;
                verify(
                    r.memory.version == 1
                        && r.memory.layer == req.layer
                        && r.memory.previous_version_id.is_none(),
                )?;
                Ok(r)
            },
            save_memory,
        ),
        C::UpdateMemory { id, patch } => {
            let (key, chain) = memory_target(&root.app, &id);
            write(
                root,
                client,
                key,
                move |c| {
                    let r = memory::update(c, &id, &patch)?;
                    verify_active_memory(&r.memory, chain.as_deref())?;
                    verify(
                        r.memory.previous_version_id.as_deref() == Some(id.as_str())
                            && r.memory.id != id
                            && r.memory.version == patch.expected_version.saturating_add(1),
                    )?;
                    Ok(r)
                },
                save_memory,
            );
        }
        C::DeleteMemory {
            id,
            expected_version,
        } => {
            let (key, _) = memory_target(&root.app, &id);
            write(
                root,
                client,
                key,
                move |c| {
                    let r = memory::delete(c, &id, expected_version)?;
                    verify(r.deleted && r.id == id)?;
                    Ok(r)
                },
                |root, res| {
                    let deleted = res.is_ok();
                    let hint = apply::memory_deleted(&mut root.app, res);
                    if deleted {
                        memory_changed(root);
                    }
                    hint
                },
            );
        }
        C::RestoreMemory { id } => {
            let (key, chain) = memory_target(&root.app, &id);
            write(
                root,
                client,
                key,
                move |c| {
                    let r = memory::restore(c, &id)?;
                    // A restore can supersede a different active head or be a no-op.
                    verify_active_memory(&r.memory, chain.as_deref())?;
                    Ok(r)
                },
                save_memory,
            );
        }
        C::Recall { req } => {
            root.app.memory.recall_hits.clear();
            root.app.memory.recall_searched = false;
            root.app.memory.recall_error = None;
            read(
                root,
                client,
                Read::Recall,
                move |c| memory::recall(c, &req),
                apply::recall,
            );
        }
        C::LoadProjectMemories {
            project_id,
            include_inactive,
        } => {
            let pid = project_id.clone();
            read(
                root,
                client,
                Read::ProjectMemories,
                move |c| projects::memories(c, &project_id, include_inactive),
                move |app, res| {
                    if app.nav.work_project().as_deref() != Some(pid.as_str()) {
                        return UiHint::None;
                    }
                    apply::project_memories(app, res)
                },
            );
        }
        C::CreateProjectMemory { project_id, req } => {
            let pid = project_id.clone();
            write(
                root,
                client,
                Write::ProjectMemory(None),
                move |c| projects::create_memory(c, &project_id, &req),
                move |root, res| {
                    let ok = res.is_ok();
                    let hint = apply::project_memory_saved(&mut root.app, res);
                    if ok {
                        root.ui.proj_mem_open = false;
                        root.ui.proj_mem_edit_id = None;
                        if root.app.nav.work_project().as_deref() == Some(pid.as_str()) {
                            super::dispatch(
                                root,
                                C::LoadProjectMemories {
                                    project_id: pid.clone(),
                                    include_inactive: false,
                                },
                            );
                        }
                    }
                    hint
                },
            );
        }
        C::UpdateProjectMemory {
            project_id,
            memory_id,
            req,
        } => {
            let pid = project_id.clone();
            write(
                root,
                client,
                Write::ProjectMemory(Some(memory_id.clone())),
                move |c| projects::update_memory(c, &project_id, &memory_id, &req),
                move |root, res| {
                    let ok = res.is_ok();
                    let hint = apply::project_memory_saved(&mut root.app, res);
                    if ok {
                        root.ui.proj_mem_open = false;
                        root.ui.proj_mem_edit_id = None;
                        if root.app.nav.work_project().as_deref() == Some(pid.as_str()) {
                            super::dispatch(
                                root,
                                C::LoadProjectMemories {
                                    project_id: pid.clone(),
                                    include_inactive: false,
                                },
                            );
                        }
                    }
                    hint
                },
            );
        }
        C::DeleteProjectMemory {
            project_id,
            memory_id,
            expected_version,
        } => {
            let pid = project_id.clone();
            write(
                root,
                client,
                Write::ProjectMemory(Some(memory_id.clone())),
                move |c| projects::delete_memory(c, &project_id, &memory_id, expected_version),
                move |root, res| {
                    let ok = res.is_ok();
                    let hint = apply::project_memory_deleted(&mut root.app, res);
                    if ok && root.app.nav.work_project().as_deref() == Some(pid.as_str()) {
                        super::dispatch(
                            root,
                            C::LoadProjectMemories {
                                project_id: pid.clone(),
                                include_inactive: false,
                            },
                        );
                    }
                    hint
                },
            );
        }
        C::LoadMesh => read(root, client, Read::Mesh, memory::mesh, apply::mesh),
        C::LoadThreads => read(root, client, Read::Threads, memory::threads, finish_threads),
        C::LoadThreadEntries { thread_id } => {
            root.app.memory.selected_thread = Some(thread_id.clone());
            // Only the selected thread can be rendered. Do not retain an unbounded
            // number of 200-entry responses when browsing a long list.
            root.app
                .memory
                .thread_entries
                .retain(|id, _| *id == thread_id);
            read(
                root,
                client,
                Read::Entries,
                move |c| {
                    let r = memory::thread_entries(c, &thread_id)?;
                    verify(
                        r.thread_id == thread_id
                            && r.entries.iter().all(|entry| entry.thread_id == thread_id),
                    )?;
                    Ok(r)
                },
                |app, result| {
                    if let Ok(r) = &result
                        && app.memory.selected_thread.as_ref() != Some(&r.thread_id)
                    {
                        return UiHint::None;
                    }
                    apply::thread_entries(app, result)
                },
            );
        }
        C::PatchThread { id, req } => write(
            root,
            client,
            Write::Thread(id.clone()),
            move |c| {
                let r = memory::patch_thread(c, &id, &req)?;
                verify(match &r {
                    memory::ThreadPatch::Updated(t) => {
                        t.id == id && req.merge_into_thread_id.is_none()
                    }
                    memory::ThreadPatch::Merged(m) => {
                        m.merged
                            && m.source_thread_id == id
                            && req.merge_into_thread_id.as_ref() == Some(&m.target_thread_id)
                    }
                })?;
                Ok(r)
            },
            |root, result| {
                let saved = result.is_ok();
                let mut refresh = None;
                if let Ok(memory::ThreadPatch::Merged(m)) = &result {
                    let view = &mut root.app.memory;
                    view.thread_entries.remove(&m.source_thread_id);
                    view.thread_entries.remove(&m.target_thread_id);
                    if view.selected_thread.as_ref() == Some(&m.source_thread_id) {
                        view.selected_thread = None;
                        root.app.invalidate_panel_read(&Read::Entries);
                    } else if view.selected_thread.as_ref() == Some(&m.target_thread_id) {
                        refresh = Some(m.target_thread_id.clone());
                    }
                }
                let hint = apply::thread_patched(&mut root.app, result);
                if saved {
                    root.ui.thread_edit_id = None;
                    super::dispatch(root, C::LoadThreads);
                    if let Some(thread_id) = refresh {
                        super::dispatch(root, C::LoadThreadEntries { thread_id });
                    }
                }
                hint
            },
        ),
        C::LoadDreamConfig => read(
            root,
            client,
            Read::DreamConfig,
            memory::dream_config,
            apply::dream_config,
        ),
        C::PutDreamConfig { config } => write(
            root,
            client,
            Write::DreamConfig,
            move |c| memory::put_dream_config(c, &config),
            |root, result| {
                let saved = result.is_ok();
                let hint = apply::dream_config_saved(&mut root.app, result);
                if saved {
                    root.ui.dream_edit_open = false;
                    super::dispatch(root, C::LoadDreamConfig);
                }
                hint
            },
        ),
        C::LoadDreamRuns => {
            root.app.memory.dream_runs_stale = false;
            read(
                root,
                client,
                Read::DreamRuns,
                |c| memory::dream_runs(c, 20),
                apply::dream_runs,
            );
        }
        // Trigger waits for a final run. Cancellation must remain independently writable.
        C::TriggerDream { idem } => write(
            root,
            client,
            Write::DreamRun,
            move |c| {
                let r = memory::trigger_dream(c, &idem)?;
                verify(
                    !r.run.id.is_empty()
                        && r.run.trigger_kind == crate::api::dto::DreamTriggerKind::Manual,
                )?;
                Ok(r)
            },
            finish_dream_trigger,
        ),
        C::CancelDream => write(
            root,
            client,
            Write::DreamCancel,
            memory::cancel_dream,
            finish_dream_cancel,
        ),
        _ => unreachable!("non-panel command"),
    }
}

#[cfg(test)]
mod tests;
