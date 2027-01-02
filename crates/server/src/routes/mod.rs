pub mod auth;
pub mod bots;
pub mod comms;
pub mod events;
pub mod health;
pub mod issues;
pub mod notifications;
pub mod pages;
pub mod providers;
pub mod secrets;
pub mod sessions;
pub mod settings;
pub mod spaces;
pub mod user_inbox;
pub mod voice_lexicon;

use crate::auth::{AuthConfig, bearer_auth_middleware};
use crate::error::ServerError;
use crate::runtime::ServerState;
use crate::web_ui;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::handler::Handler;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{any, delete, get, post, put};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

async fn api_not_found() -> impl IntoResponse {
    ServerError::not_found("API endpoint not found")
}

pub fn build_router(state: Arc<ServerState>, auth: Arc<AuthConfig>) -> Router {
    let public_api_v1 = Router::new()
        .route("/auth/status", get(auth::get_auth_status))
        .route("/auth/session", post(auth::create_auth_session))
        .route("/auth/logout", post(auth::clear_auth_session))
        .with_state(auth.clone());

    let protected_api_v1 = Router::new()
        // 1. Health & Server Info
        .route("/health", get(health::get_health))
        // 2. Spaces & Stats
        .route("/spaces", get(spaces::list_spaces).post(spaces::create_space))
        .route(
            "/spaces/{space_id}",
            get(spaces::get_space)
                .patch(spaces::update_space)
                .delete(spaces::delete_space),
        )
        .route("/spaces/{space_id}/view", get(spaces::get_space_view))
        .route("/spaces/{space_id}/memory", get(spaces::get_space_memory))
        .route(
            "/spaces/{space_id}/memory/file",
            get(spaces::get_space_memory_file)
                .put(spaces::put_space_memory_file)
                .delete(spaces::delete_space_memory_file),
        )
        .route(
            "/spaces/{space_id}/permissions",
            get(spaces::get_space_permissions).put(spaces::update_space_permissions),
        )
        .route("/spaces/{space_id}/stats", get(spaces::get_space_stats))
        .route("/stats", get(spaces::get_global_stats))
        // 3. Sessions & Messages
        .route(
            "/sessions",
            get(sessions::list_sessions).post(sessions::create_session),
        )
        .route(
            "/sessions/{session_id}",
            get(sessions::get_session)
                .patch(sessions::update_session)
                .delete(sessions::delete_session),
        )
        .route(
            "/sessions/{session_id}/archive",
            post(sessions::archive_session),
        )
        .route("/sessions/{session_id}/fork", post(sessions::fork_session))
        .route(
            "/sessions/{session_id}/messages",
            get(sessions::list_messages).post(
                sessions::send_message
                    .layer(DefaultBodyLimit::max(sessions::MAX_MESSAGE_BODY_BYTES)),
            ),
        )
        .route(
            "/sessions/{session_id}/attachments",
            post(
                sessions::upload_attachment
                    .layer(DefaultBodyLimit::max(sessions::MAX_ATTACHMENT_UPLOAD_BYTES)),
            ),
        )
        .route(
            "/sessions/{session_id}/interrupt",
            post(sessions::interrupt_session),
        )
        .route(
            "/sessions/{session_id}/view",
            get(sessions::get_session_view),
        )
        .route(
            "/sessions/{session_id}/compact",
            post(sessions::compact_session),
        )
        .route(
            "/sessions/{session_id}/pending/{message_id}",
            delete(sessions::remove_pending_message),
        )
        .route(
            "/subagents/{tool_call_id}/view",
            get(sessions::get_subagent_view),
        )
        .route(
            "/sessions/{session_id}/usage",
            get(sessions::get_session_usage),
        )
        // 4. Real-Time SSE Event Stream & 5. Interactive Brokers
        .route("/events", get(events::sse_events))
        .route(
            "/questions/{request_id}/answer",
            post(events::submit_question_answer),
        )
        .route(
            "/approvals/{request_id}/decision",
            post(events::submit_approval_decision),
        )
        // 6. Kanban Issues & Labels
        .route("/spaces/{space_id}/board", get(issues::get_space_board))
        .route(
            "/spaces/{space_id}/labels",
            get(issues::list_space_labels).post(issues::create_space_label),
        )
        .route(
            "/labels/{label_id}",
            axum::routing::patch(issues::update_issue_label).delete(issues::delete_issue_label),
        )
        .route(
            "/spaces/{space_id}/issues",
            get(issues::list_space_issues).post(issues::create_space_issue),
        )
        .route(
            "/spaces/{space_id}/issues/by-number/{number}",
            get(issues::get_issue_by_number),
        )
        .route(
            "/issues/{issue_id}",
            get(issues::get_issue)
                .patch(issues::update_issue)
                .delete(issues::delete_issue),
        )
        .route("/issues/{issue_id}/labels", put(issues::set_issue_labels))
        .route("/issues/{issue_id}/move", post(issues::move_issue))
        .route("/issues/{issue_id}/reorder", post(issues::reorder_issue))
        .route(
            "/issues/{issue_id}/comments",
            get(issues::list_issue_comments).post(issues::add_issue_comment),
        )
        .route(
            "/issues/{issue_id}/links",
            get(issues::list_issue_links).post(issues::add_issue_link),
        )
        // 6b. Structured Pages
        .route("/spaces/{space_id}/pages", get(pages::list_space_pages))
        .route(
            "/pages/{page_id}",
            get(pages::get_page).delete(pages::delete_page),
        )
        .route(
            "/pages/{page_id}/responses",
            put(pages::save_page_responses),
        )
        .route("/pages/{page_id}/submit", post(pages::submit_page))
        .route("/pages/{page_id}/reopen", post(pages::reopen_page))
        .route("/pages/{page_id}/archive", post(pages::archive_page))
        .route(
            "/pages/{page_id}/assets/{asset_id}",
            get(pages::get_page_asset),
        )
        // 6c. Inter-Space Comms Feed & Unified Group Chat
        .route("/comms/messages", get(comms::list_comms_messages))
        .route("/comms/feed", get(comms::list_comms_feed))
        .route("/comms/send", post(comms::send_comms_message))
        .route(
            "/comms/attachments",
            post(
                comms::upload_comms_attachment
                    .layer(DefaultBodyLimit::max(sessions::MAX_ATTACHMENT_UPLOAD_BYTES)),
            ),
        )
        .route(
            "/comms/attachments/{id}",
            get(comms::get_comms_attachment),
        )
        // 6d. User Inbox ("For Me")
        .route("/user-inbox", get(user_inbox::list_user_inbox))
        .route(
            "/user-inbox/{id}/resolve",
            post(user_inbox::resolve_user_inbox_item),
        )
        .route(
            "/user-inbox/{id}/reopen",
            post(user_inbox::reopen_user_inbox_item),
        )
        .route(
            "/user-inbox/{id}/answer",
            post(user_inbox::answer_user_inbox_item),
        )
        .route(
            "/user-inbox/{id}/acknowledge",
            post(user_inbox::acknowledge_user_inbox_item),
        )
        // 7. Space Maintainer Bots, Inbox & Schedules
        .route("/bots", get(bots::list_bots).post(bots::create_bot))
        .route(
            "/bots/{bot_id}",
            get(bots::get_bot)
                .patch(bots::update_bot)
                .delete(bots::delete_bot),
        )
        .route(
            "/bots/{bot_id}/avatar",
            get(bots::get_bot_avatar)
                .put(
                    bots::put_bot_avatar
                        .layer(DefaultBodyLimit::max(crate::avatar::MAX_BOT_AVATAR_HTTP_BODY_BYTES)),
                )
                .delete(bots::delete_bot_avatar),
        )
        .route("/bots/{bot_id}/pause", post(bots::pause_bot))
        .route("/bots/{bot_id}/resume", post(bots::resume_bot))
        .route(
            "/bots/{bot_id}/agent-md",
            get(bots::get_bot_agent_md).put(bots::update_bot_agent_md),
        )
        .route("/bots/{bot_id}/memory", get(bots::get_bot_memory))
        .route(
            "/bots/{bot_id}/memory/file",
            get(bots::get_bot_memory_file)
                .put(bots::put_bot_memory_file)
                .delete(bots::delete_bot_memory_file),
        )
        .route("/bots/{bot_id}/inbox", get(bots::list_bot_inbox))
        .route("/bots/{bot_id}/inbox/ack", post(bots::ack_bot_inbox))
        .route(
            "/bots/{bot_id}/inbox/settings",
            get(bots::get_bot_inbox_settings).put(bots::update_bot_inbox_settings),
        )
        .route(
            "/bots/{bot_id}/schedules",
            get(bots::list_bot_schedules).post(bots::create_bot_schedule),
        )
        .route(
            "/bots/{bot_id}/schedules/{schedule_id}",
            delete(bots::delete_bot_schedule),
        )
        .route(
            "/bots/{bot_id}/schedules/{schedule_id}/pause",
            post(bots::pause_bot_schedule),
        )
        .route(
            "/bots/{bot_id}/schedules/{schedule_id}/resume",
            post(bots::resume_bot_schedule),
        )
        // 8. Settings, Providers, Models, Plugins & MCP
        .route(
            "/settings",
            get(settings::get_settings)
                .patch(settings::update_settings)
                .put(settings::update_settings),
        )
        .route("/providers", get(settings::list_providers))
        .route(
            "/provider-configs",
            get(providers::list_provider_configs).post(providers::create_custom_provider),
        )
        .route(
            "/provider-configs/{provider_id}",
            get(providers::get_provider_config)
                .patch(providers::update_provider_config)
                .delete(providers::delete_custom_provider),
        )
        .route(
            "/provider-configs/{provider_id}/models",
            post(providers::add_provider_model),
        )
        .route(
            "/provider-configs/{provider_id}/models/remove",
            post(providers::remove_provider_model),
        )
        .route(
            "/provider-configs/{provider_id}/discover-models",
            post(providers::discover_provider_models),
        )
        .route(
            "/provider-configs/{provider_id}/test-auth",
            post(providers::test_provider_auth),
        )
        .route(
            "/external-agents/probe",
            get(settings::probe_external_agents).post(settings::probe_external_agents),
        )
        .route(
            "/external-agents/claude-code/auth",
            get(settings::get_claude_code_auth).delete(settings::sign_out_claude_code),
        )
        .route(
            "/external-agents/claude-code/sign-in",
            post(settings::start_claude_code_sign_in),
        )
        .route(
            "/external-agents/claude-code/sign-in/{sign_in_id}",
            delete(settings::cancel_claude_code_sign_in),
        )
        .route(
            "/external-agents/claude-code/sign-in/{sign_in_id}/code",
            post(settings::submit_claude_code_sign_in_code),
        )
        .route(
            "/external-agents/agy/auth",
            get(settings::get_agy_auth).delete(settings::sign_out_agy),
        )
        .route(
            "/external-agents/agy/sign-in",
            post(settings::start_agy_sign_in),
        )
        .route(
            "/external-agents/agy/sign-in/{sign_in_id}",
            delete(settings::cancel_agy_sign_in),
        )
        .route(
            "/external-agents/agy/sign-in/{sign_in_id}/code",
            post(settings::submit_agy_sign_in_code),
        )
        .route(
            "/spaces/{space_id}/plugins",
            get(settings::list_space_plugins),
        )
        .route(
            "/spaces/{space_id}/plugins/install",
            post(settings::install_space_plugin),
        )
        .route(
            "/spaces/{space_id}/plugins/{plugin_id}",
            put(settings::set_space_plugin_enabled),
        )
        .route("/spaces/{space_id}/mcp", get(settings::list_space_mcp))
        .route(
            "/spaces/{space_id}/mcp/reload",
            post(settings::reload_space_mcp),
        )
        .route("/bots/{bot_id}/plugins", get(settings::list_bot_plugins))
        .route(
            "/bots/{bot_id}/plugins/install",
            post(settings::install_bot_plugin),
        )
        .route(
            "/bots/{bot_id}/plugins/{plugin_id}",
            put(settings::set_bot_plugin_enabled),
        )
        .route("/bots/{bot_id}/mcp", get(settings::list_bot_mcp))
        .route("/bots/{bot_id}/mcp/reload", post(settings::reload_bot_mcp))
        // 9. Notifications (device registration & test dispatch)
        .route(
            "/notifications/devices",
            get(notifications::list_devices).post(notifications::register_device),
        )
        .route(
            "/notifications/devices/{token}",
            delete(notifications::delete_device),
        )
        .route(
            "/notifications/test",
            post(notifications::send_test_notification),
        )
        // 10. MCP secrets (#HorsieDev/262): user write path; values are never returned.
        .route("/mcp-secrets", get(secrets::list_mcp_secrets))
        .route("/mcp-secrets/audit", get(secrets::list_mcp_secret_audit))
        .route(
            "/mcp-secrets/{space_id}/{name}",
            put(secrets::upsert_mcp_secret).delete(secrets::delete_mcp_secret),
        )
        .route(
            "/mcp-secrets/{space_id}/{name}/value",
            put(secrets::set_mcp_secret_value),
        )
        .route(
            "/mcp-secrets/{space_id}/{name}/command",
            put(secrets::set_mcp_secret_command),
        )
        .route(
            "/mcp-secrets/{space_id}/{name}/test",
            post(secrets::test_mcp_secret),
        )
        .route(
            "/mcp-secrets/{space_id}/{name}/source",
            axum::routing::delete(secrets::clear_mcp_secret),
        )
        .route_layer(middleware::from_fn_with_state(
            auth.clone(),
            bearer_auth_middleware,
        ))
        .with_state(state.clone());

    // 11. Opt-in decoupled Voice Lexicon (#HorsieDev/265)
    let voice_lexicon_service = match crate::voice_lexicon::VoiceLexiconService::open(
        &state.data_dir,
        state.store.clone(),
        state.shutdown.clone(),
    ) {
        Ok(svc) => Some(svc),
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize voice_lexicon service");
            None
        }
    };
    let protected_voice_v1 = Router::new()
        .route(
            "/voice/lexicon",
            get(voice_lexicon::get_lexicon).delete(voice_lexicon::delete_lexicon),
        )
        .route(
            "/voice/lexicon/settings",
            axum::routing::patch(voice_lexicon::update_settings),
        )
        .route("/voice/confusions", post(voice_lexicon::record_confusion))
        .route_layer(middleware::from_fn_with_state(auth, bearer_auth_middleware))
        .with_state(voice_lexicon_service);

    let api_v1 = public_api_v1
        .merge(protected_api_v1)
        .merge(protected_voice_v1)
        .fallback(api_not_found);

    Router::new()
        .nest("/api/v1", api_v1)
        .route("/api", any(api_not_found))
        .route("/api/{*path}", any(api_not_found))
        .fallback(web_ui::serve_web_ui)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .layer(TraceLayer::new_for_http())
}
