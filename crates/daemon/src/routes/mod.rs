pub mod artifacts;
pub mod chats;
pub mod memory;
pub mod openui;
pub mod projects;
pub mod system;
pub mod works;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::Uri;
use axum::middleware;
use axum::routing::delete;
use axum::routing::get;
use axum::routing::patch;
use axum::routing::post;
use axum::routing::put;

use crate::error::ApiError;
use crate::security::MAX_JSON_BODY_BYTES;
use crate::security::security_and_idempotency_middleware;
use crate::sse::events_sse_handler;
use crate::state::DaemonState;

pub(crate) const ROLLBACK_PATH: &str = "/v1/works/{id}/rollback";

async fn fallback_not_found(uri: Uri) -> ApiError {
    ApiError::route_not_found(uri.path())
}

/// Builds the complete `/v1/*` Axum router with Host, Origin/CORS, constant-time Bearer auth,
/// and `Idempotency-Key` middleware enforced across all routes.
pub fn build_router(state: DaemonState) -> Router {
    let security = state
        .security
        .clone()
        .with_upload_shutdown(state.shutdown.clone());

    // Artifact upload route disables Axum's default 2 MiB limit because `upload_artifact`
    // enforces its own 64 MiB streaming cap chunk-by-chunk in constant memory.
    let artifact_routes = Router::new()
        .route(
            "/v1/artifacts",
            get(artifacts::list_artifacts)
                .post(artifacts::upload_artifact)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/v1/artifacts/{id}",
            get(artifacts::download_artifact).patch(artifacts::patch_artifact),
        )
        .route("/v1/artifacts/{id}/meta", get(artifacts::get_artifact_meta))
        .route("/v1/library/entries", get(artifacts::list_library_entries))
        .route(
            "/v1/library/entries/{id}",
            patch(artifacts::patch_library_entry).delete(artifacts::delete_library_entry),
        )
        .route(
            "/v1/library/entries/{id}/pin",
            post(artifacts::pin_library_entry),
        )
        .route(
            "/v1/library/external-refs",
            post(artifacts::register_external_ref),
        )
        .route(
            "/v1/library/external-refs/{id}/verify",
            post(artifacts::verify_external_ref),
        )
        .route(
            "/v1/library/external-refs/{id}/relocate",
            post(artifacts::relocate_external_ref),
        )
        .route(
            "/v1/library/storage-usage",
            get(artifacts::get_storage_usage),
        )
        .route("/v1/library/gc", post(artifacts::run_artifact_gc))
        .route(
            "/v1/library/storage-policy",
            get(artifacts::get_storage_policy).put(artifacts::put_storage_policy),
        )
        .route("/v1/composer-drafts", get(artifacts::list_composer_drafts))
        .route(
            "/v1/composer-drafts/{key}",
            put(artifacts::put_composer_draft).delete(artifacts::delete_composer_draft),
        );

    let v1_routes = Router::new()
        // Health, Capabilities, Settings & Model Pool
        .route("/v1/health", get(system::get_health))
        .route("/v1/system/shutdown", post(system::shutdown))
        .route("/v1/capabilities", get(system::get_capabilities))
        .route(
            "/v1/settings",
            get(system::get_settings).put(system::put_settings),
        )
        .route(
            "/v1/models/providers",
            get(system::list_model_providers).post(system::upsert_model_provider),
        )
        .route(
            "/v1/models/providers/{id}",
            delete(system::delete_model_provider),
        )
        .route(
            "/v1/models/providers/{id}/test",
            post(system::test_model_provider),
        )
        .route(
            "/v1/models/providers/{id}/models/{*model_id}",
            put(system::upsert_model_profile).delete(system::delete_model_profile),
        )
        .route(
            "/v1/models/bindings",
            get(system::list_model_bindings).put(system::put_model_bindings),
        )
        .route(
            "/v1/models/bindings/{role}",
            delete(system::delete_model_binding),
        )
        // L1 Projects & Work-Isolated Project Memories
        .route(
            "/v1/projects",
            get(projects::list_projects).post(projects::create_project),
        )
        .route(
            "/v1/projects/{id}",
            get(projects::get_project)
                .patch(projects::update_project)
                .delete(projects::delete_project),
        )
        .route(
            "/v1/projects/{id}/chat-memories",
            get(projects::list_chat_project_memories),
        )
        .route(
            "/v1/projects/{id}/chat-memories/{memory_id}",
            delete(projects::delete_chat_project_memory),
        )
        .route(
            "/v1/projects/{id}/memories",
            get(projects::list_project_memories).post(projects::create_project_memory),
        )
        .route(
            "/v1/projects/{id}/memories/{memory_id}",
            patch(projects::update_project_memory).delete(projects::delete_project_memory),
        )
        // L2 Chats & Non-Destructive Session Tree
        .route("/v1/chats", get(chats::list_chats).post(chats::create_chat_with_receipt))
        .route(
            "/v1/chats/{id}",
            get(chats::get_chat)
                .patch(chats::update_chat)
                .delete(chats::delete_chat),
        )
        .route("/v1/chats/{id}/fork", post(chats::fork_chat))
        .route("/v1/chats/{id}/tree", get(chats::get_chat_tree))
        .route("/v1/chats/{id}/outline", get(chats::get_chat_outline))
        .route("/v1/chats/{id}/nodes", get(chats::get_chat_nodes))
        .route("/v1/chats/{id}/messages", post(chats::send_chat_message))
        .route(
            "/v1/chats/{id}/nodes/{node_id}/edit",
            post(chats::edit_chat_node),
        )
        .route(
            "/v1/chats/{id}/nodes/{node_id}/branch",
            post(chats::branch_chat_node),
        )
        .route(
            "/v1/chats/{id}/nodes/{node_id}/revert",
            post(chats::revert_chat_node),
        )
        .route(
            "/v1/chats/{id}/reverts/{group_id}/undo",
            post(chats::undo_chat_revert),
        )
        .route(
            "/v1/chats/{id}/branches/{branch_id}/activate",
            post(chats::activate_chat_branch),
        )
        .route("/v1/chats/{id}/interrupt", post(chats::interrupt_chat))
        .route("/v1/chats/{id}/turns/{turn_id}/interrupt", post(chats::interrupt_chat_turn))
        .route(
            "/v1/chats/{id}/interrupted-turn",
            get(artifacts::get_interrupted_turn),
        )
        .route(
            "/v1/chats/{id}/turns/{turn_id}/continue",
            post(artifacts::continue_interrupted_turn),
        )
        .route(
            "/v1/chats/{id}/memory-snapshot/refresh",
            post(chats::refresh_chat_memory_snapshot),
        )
        .route("/v1/chats/{id}/compact", post(chats::compact_chat))
        .route("/v1/chats/{id}/typing", put(chats::put_chat_typing_state))
        .route(
            "/v1/chats/{id}/work-notifications",
            get(chats::list_chat_work_notifications),
        )
        .route(
            "/v1/chats/{id}/nodes/{node_id}/reactions",
            post(chats::add_node_reaction).delete(chats::remove_node_reaction),
        )
        // Dual-Track 5-Layer Memory, Mesh, Thinking Threads & Dream
        .route(
            "/v1/memories",
            get(memory::list_memories).post(memory::create_memory),
        )
        .route("/v1/memories/recall", post(memory::recall_memories))
        .route(
            "/v1/memories/{id}",
            get(memory::get_memory)
                .patch(memory::update_memory)
                .delete(memory::delete_memory),
        )
        .route("/v1/memories/{id}/restore", post(memory::restore_memory))
        .route("/v1/memory-mesh", get(memory::list_memory_mesh))
        .route(
            "/v1/thinking-threads",
            get(memory::list_thinking_threads)
                .post(memory::create_thinking_thread)
                .patch(memory::update_thinking_thread_collection),
        )
        .route(
            "/v1/thinking-threads/{id}",
            patch(memory::update_thinking_thread),
        )
        .route(
            "/v1/thinking-threads/{id}/entries",
            get(memory::list_thinking_thread_entries),
        )
        .route(
            "/v1/dream/config",
            get(memory::get_dream_config).put(memory::put_dream_config),
        )
        .route("/v1/dream/trigger", post(memory::trigger_dream))
        .route("/v1/dream/cancel", post(memory::cancel_dream))
        .route("/v1/dream/runs", get(memory::list_dream_runs))
        // Works, Diff, Rollback, Approvals & Desktop Emergency Stop
        .route("/v1/works", get(works::list_works).post(works::create_work))
        .route("/v1/works/{id}", get(works::get_work).patch(works::pin_work))
        .route("/v1/works/{id}/permissions", patch(works::set_work_permission))
        .route("/v1/works/{id}/commands", get(works::get_work_commands))
        .route("/v1/works/{id}/history", get(works::get_work_history))
        .route("/v1/works/{id}/swarm", get(works::get_work_swarm))
        .route("/v1/works/{id}/cancel", post(works::cancel_work))
        .route("/v1/works/{id}/resume", post(works::resume_work))
        .route("/v1/works/{id}/inject", post(works::inject_work))
        .route(
            "/v1/works/{id}/attachments",
            get(artifacts::list_work_attachments),
        )
        .route(
            "/v1/works/{id}/injections",
            get(artifacts::list_work_injections),
        )
        .route(
            "/v1/works/{id}/workers/{worker_id}/control",
            post(works::control_worker),
        )
        .route("/v1/works/{id}/diff", get(works::get_work_diff))
        .route(ROLLBACK_PATH, post(works::rollback_work))
        .route("/v1/questions", get(works::list_questions))
        .route("/v1/questions/{id}/answer", post(works::answer_question))
        .route("/v1/approvals", get(works::list_approvals))
        .route(
            "/v1/approvals/{approval_id}/resolve",
            post(works::resolve_approval),
        )
        .route("/v1/desktop/lease", get(works::get_desktop_lease))
        .route(
            "/v1/desktop/emergency-stop",
            post(works::post_desktop_emergency_stop),
        )
        .route(
            "/v1/desktop/emergency-stop/reset",
            post(works::post_desktop_emergency_stop_reset),
        )
        // OpenUI Lang declarative documents, state CAS, read-only queries & Edit Mode merge
        .route("/v1/openui/library", get(openui::get_library))
        .route("/v1/openui/documents", get(openui::list_documents))
        .route("/v1/openui/documents/{id}", get(openui::get_document))
        .route("/v1/openui/documents/{id}/state", patch(openui::patch_state))
        .route("/v1/openui/documents/{id}/events", post(openui::submit_event))
        .route("/v1/openui/documents/{id}/patch", post(openui::patch_source))
        .route("/v1/openui/query", post(openui::execute_query))
        // Unified Real-Time Event Stream (SSE)
        .route("/v1/events", get(events_sse_handler))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES));

    Router::new()
        .merge(artifact_routes)
        .merge(v1_routes)
        .fallback(fallback_not_found)
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            security,
            security_and_idempotency_middleware,
        ))
}
