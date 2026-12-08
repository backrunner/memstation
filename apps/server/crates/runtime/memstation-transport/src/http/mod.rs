pub mod admin;
pub mod admin_workspace;
pub mod auth;
pub mod memory_api;
pub mod protocol;

use std::sync::Arc;

use async_graphql::http::GraphiQLSource;
use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::extract::State;
use axum::response::Html;
use axum::routing::{delete, get, post, put};
use axum::{Extension, Router, middleware};
use tower_http::trace::TraceLayer;

use crate::graphql::{GraphqlRequestContext, MemStationSchema, build_schema};
use crate::state::AppState;

async fn graphql_handler(
    State(state): State<Arc<AppState>>,
    Extension(schema): Extension<MemStationSchema>,
    _auth: auth::AdminAuth,
    req: GraphQLRequest,
) -> GraphQLResponse {
    let gql_ctx = GraphqlRequestContext {
        user_id: state.default_admin_user_id(None),
        is_admin: true,
    };
    schema.execute(req.into_inner().data(gql_ctx)).await.into()
}

async fn graphql_playground_handler(_auth: auth::AdminAuth) -> Html<String> {
    Html(GraphiQLSource::build().endpoint("/graphql").finish())
}

/// Builds the complete MemStation HTTP router mounting health, proxy/gateway,
/// memory/data-plane, GraphQL, and admin routes with CORS and recovery barrier middleware.
pub fn build_router(state: Arc<AppState>) -> Router {
    let schema = build_schema(state.clone());

    Router::new()
        // Health checks (unauthenticated)
        .route("/health/live", get(admin::health_live_handler))
        .route("/health/ready", get(admin::health_ready_handler))
        // Admin session endpoints
        .route("/api/admin/login", post(admin::admin_login_handler))
        .route("/api/admin/logout", post(admin::admin_logout_handler))
        .route("/api/admin/session", get(admin::admin_session_handler))
        // GraphQL (admin-authenticated)
        .route("/graphql", post(graphql_handler))
        .route("/graphql/playground", get(graphql_playground_handler))
        // Proxy / gateway protocol plane
        .route("/v1/models", get(protocol::list_models_handler))
        .route(
            "/v1/chat/completions",
            post(protocol::chat_completions_handler),
        )
        .route("/v1/responses", post(protocol::responses_handler))
        .route("/v1/messages", post(protocol::anthropic_messages_handler))
        .route("/v1/files", post(memory_api::upload_file_handler))
        .route(
            "/v1/files/{id}",
            get(memory_api::get_file_handler).delete(memory_api::delete_file_handler),
        )
        // Proxy memory / data plane
        .route("/api/v1/identity", get(memory_api::identity_handler))
        .route(
            "/api/v1/capabilities",
            get(memory_api::capabilities_handler),
        )
        .route(
            "/api/v1/workspaces",
            get(memory_api::workspace_discovery_handler),
        )
        .route(
            "/api/v1/memory/search",
            post(memory_api::memory_search_handler),
        )
        .route(
            "/api/v1/memory/keys",
            get(memory_api::key_memory_list_handler),
        )
        .route(
            "/api/v1/memory/keys/{key}",
            put(memory_api::key_memory_upsert_handler)
                .delete(memory_api::key_memory_delete_handler),
        )
        .route("/api/v1/usage", get(memory_api::usage_list_handler))
        .route(
            "/api/v1/usage/summary",
            get(memory_api::usage_summary_handler),
        )
        .route(
            "/api/v1/usage/{id}/reconcile",
            post(memory_api::usage_reconcile_handler),
        )
        // Ingestion & conversation windows
        .route(
            "/api/v1/events/batch",
            post(memory_api::ingest_batch_handler),
        )
        .route(
            "/api/v1/ingestions/{id}",
            get(memory_api::ingestion_progress_handler),
        )
        .route(
            "/api/v1/conversations",
            post(memory_api::open_window_handler),
        )
        .route(
            "/api/v1/conversations/{id}",
            get(memory_api::get_window_handler),
        )
        .route(
            "/api/v1/conversations/{id}/finalize",
            post(memory_api::finalize_window_handler),
        )
        // Lifecycle & sources (data plane)
        .route("/api/v1/sources/{id}", get(memory_api::get_source_handler))
        .route("/api/v1/sources/retract", post(memory_api::retract_handler))
        .route(
            "/api/v1/memory/records/{id}",
            get(memory_api::inspect_record_handler),
        )
        .route(
            "/api/v1/memory/candidates",
            get(memory_api::list_candidates_handler).post(memory_api::propose_candidate_handler),
        )
        .route(
            "/api/v1/memory/candidates/{id}",
            get(memory_api::get_candidate_handler),
        )
        .route("/api/v1/memory/forget", post(memory_api::forget_handler))
        .route("/api/v1/exports", post(memory_api::export_handler))
        .route(
            "/api/v1/operations/{id}",
            get(memory_api::get_operation_handler),
        )
        // Admin core plane
        .route("/api/admin/overview", get(admin::admin_overview_handler))
        .route("/api/admin/users", get(admin::admin_users_handler))
        .route(
            "/api/admin/users/{id}",
            get(admin::admin_user_detail_handler),
        )
        .route(
            "/api/admin/users/{id}/sources",
            get(admin::admin_user_sources_handler),
        )
        .route(
            "/api/admin/users/{id}/settings",
            put(admin::admin_user_settings_handler),
        )
        .route(
            "/api/admin/users/{id}/api-keys",
            post(admin::admin_user_api_key_create_handler),
        )
        .route(
            "/api/admin/users/{id}/api-keys/{key_id}",
            delete(admin::admin_user_api_key_revoke_handler),
        )
        .route(
            "/api/admin/users/{id}/agents",
            get(admin::admin_user_agents_list_handler)
                .post(admin::admin_user_agents_create_handler),
        )
        .route(
            "/api/admin/users/{id}/agents/{agent_id}",
            get(admin::admin_user_agent_detail_handler),
        )
        .route(
            "/api/admin/users/{id}/agents/{agent_id}/api-keys",
            get(admin::admin_user_agent_api_keys_handler),
        )
        .route(
            "/api/admin/users/{id}/agents/{agent_id}/grant",
            get(admin::admin_user_agent_grant_get_handler)
                .put(admin::admin_user_agent_grant_put_handler),
        )
        .route(
            "/api/admin/conversations",
            get(admin::admin_conversations_handler),
        )
        .route(
            "/api/admin/conversations/{id}",
            get(admin::admin_conversation_detail_handler),
        )
        .route(
            "/api/admin/conversations/{id}/memory",
            get(admin::admin_conversation_memory_handler),
        )
        .route(
            "/api/admin/conversations/{id}/sources",
            get(admin::admin_conversation_sources_handler),
        )
        .route("/api/admin/files/{id}", get(admin::admin_get_file_handler))
        .route(
            "/api/admin/memory/documents",
            get(admin::admin_memory_documents_handler),
        )
        .route(
            "/api/admin/memory/documents/{kind}/{id}",
            get(admin::admin_memory_document_get_handler)
                .put(admin::admin_memory_document_update_handler),
        )
        .route(
            "/api/admin/memory/search",
            post(admin::admin_memory_search_handler),
        )
        .route(
            "/api/admin/memory/entity-aliases",
            get(admin::admin_entity_aliases_get_handler)
                .put(admin::admin_entity_aliases_put_handler),
        )
        .route(
            "/api/admin/memory/rebuilds",
            get(admin::admin_memory_rebuilds_list_handler)
                .post(admin::admin_memory_rebuilds_create_handler),
        )
        .route(
            "/api/admin/memory/rebuilds/{id}",
            get(admin::admin_memory_rebuild_get_handler)
                .delete(admin::admin_memory_rebuild_discard_handler),
        )
        .route(
            "/api/admin/memory/rebuilds/{id}/activate",
            post(admin::admin_memory_rebuild_activate_handler),
        )
        .route(
            "/api/admin/memory/keys",
            get(admin::admin_memory_keys_list_handler).post(admin::admin_memory_key_create_handler),
        )
        .route(
            "/api/admin/memory/keys/{id}",
            get(admin::admin_memory_key_get_handler)
                .put(admin::admin_memory_key_update_handler)
                .delete(admin::admin_memory_key_delete_handler),
        )
        .route(
            "/api/admin/playground/memory-preview",
            post(admin::admin_memory_preview_handler),
        )
        .route(
            "/api/admin/stats/tokens",
            get(admin::admin_token_stats_handler),
        )
        .route(
            "/api/admin/config",
            get(admin::admin_config_get_handler).put(admin::admin_config_put_handler),
        )
        .route(
            "/api/admin/providers/diagnostics",
            get(admin::admin_provider_diagnostics_handler),
        )
        .route("/api/admin/queues", get(admin::admin_queues_handler))
        .route("/api/admin/tasks", get(admin::admin_tasks_handler))
        .route(
            "/api/admin/tasks/detail",
            get(admin::admin_task_detail_handler),
        )
        .route(
            "/api/admin/tasks/requeue",
            post(admin::admin_requeue_handler),
        )
        .route("/api/admin/cache", get(admin::admin_cache_handler))
        .route(
            "/api/admin/cache/clear",
            post(admin::admin_cache_clear_handler),
        )
        .route(
            "/api/admin/cache/flush",
            post(admin::admin_cache_flush_handler),
        )
        .route("/api/admin/audit", get(admin::admin_audit_handler))
        // Workspace admin & workspace-scoped routes
        .route(
            "/api/admin/workspaces",
            get(admin_workspace::admin_workspaces_list_handler)
                .post(admin_workspace::admin_workspaces_create_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}",
            get(admin_workspace::admin_workspace_get_handler)
                .put(admin_workspace::admin_workspace_update_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/agents",
            get(admin_workspace::admin_workspace_agents_list_handler)
                .post(admin_workspace::admin_workspace_agents_create_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/agents/{agent_id}/detail",
            get(admin_workspace::admin_workspace_agent_detail_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/agents/{agent_id}/grant",
            get(admin_workspace::admin_workspace_agent_grant_get_handler)
                .put(admin_workspace::admin_workspace_agent_grant_put_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/integrations",
            get(admin_workspace::admin_workspace_integrations_get_handler)
                .put(admin_workspace::admin_workspace_integrations_put_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/partitions",
            get(admin_workspace::admin_workspace_partitions_get_handler)
                .put(admin_workspace::admin_workspace_partitions_put_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/conversations",
            get(admin_workspace::admin_ws_conversations_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/conversations/page",
            get(admin_workspace::admin_ws_conversations_page_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/conversations/{id}",
            get(admin_workspace::admin_ws_conversation_detail_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/conversations/{id}/memory",
            get(admin_workspace::admin_ws_conversation_memory_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/conversations/{id}/sources",
            get(admin_workspace::admin_ws_conversation_sources_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/documents",
            get(admin_workspace::admin_ws_memory_documents_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/documents/page",
            get(admin_workspace::admin_ws_memory_documents_page_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/documents/{kind}/{id}",
            get(admin_workspace::admin_ws_memory_document_get_handler)
                .put(admin_workspace::admin_ws_memory_document_put_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/search",
            post(admin_workspace::admin_ws_memory_search_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/keys",
            get(admin_workspace::admin_ws_memory_keys_list_handler)
                .post(admin_workspace::admin_ws_memory_key_create_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/keys/page",
            get(admin_workspace::admin_ws_memory_keys_page_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/memory/keys/{id}",
            get(admin_workspace::admin_ws_memory_key_get_handler)
                .put(admin_workspace::admin_ws_memory_key_put_handler)
                .delete(admin_workspace::admin_ws_memory_key_delete_handler),
        )
        // Workspace lifecycle admin routes
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/capabilities",
            get(admin_workspace::admin_ws_lifecycle_capabilities_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/overview",
            get(admin_workspace::admin_ws_lifecycle_overview_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/jobs/{id}/replay",
            post(admin_workspace::admin_ws_lifecycle_replay_job_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/sources/{id}",
            get(admin_workspace::admin_ws_lifecycle_source_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/ingestions/{id}",
            get(admin_workspace::admin_ws_lifecycle_ingestion_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/usage",
            get(admin_workspace::admin_ws_lifecycle_usage_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/usage/summary",
            get(admin_workspace::admin_ws_lifecycle_usage_summary_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/usage/{id}/reconcile",
            post(admin_workspace::admin_ws_lifecycle_usage_reconcile_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/generations",
            get(admin_workspace::admin_ws_lifecycle_generations_list_handler)
                .post(admin_workspace::admin_ws_lifecycle_generations_create_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/generations/{id}",
            get(admin_workspace::admin_ws_lifecycle_generation_get_handler)
                .delete(admin_workspace::admin_ws_lifecycle_generation_discard_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/generations/{id}/activate",
            post(admin_workspace::admin_ws_lifecycle_generation_activate_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/memory/records/{id}",
            get(admin_workspace::admin_ws_lifecycle_record_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/memory/candidates",
            get(admin_workspace::admin_ws_lifecycle_candidates_list_handler)
                .post(admin_workspace::admin_ws_lifecycle_candidate_propose_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/memory/candidates/{id}",
            get(admin_workspace::admin_ws_lifecycle_candidate_get_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/memory/candidates/{id}/decision",
            post(admin_workspace::admin_ws_lifecycle_candidate_decision_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/memory/forget",
            post(admin_workspace::admin_ws_lifecycle_forget_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/sources/retract",
            post(admin_workspace::admin_ws_lifecycle_retract_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/exports",
            post(admin_workspace::admin_ws_lifecycle_export_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/operations/{id}",
            get(admin_workspace::admin_ws_lifecycle_operation_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/publications",
            get(admin_workspace::admin_ws_lifecycle_publications_list_handler)
                .post(admin_workspace::admin_ws_lifecycle_publication_create_handler),
        )
        .route(
            "/api/admin/workspaces/{workspace_id}/lifecycle/publications/{id}/retract",
            post(admin_workspace::admin_ws_lifecycle_publication_retract_handler),
        )
        .layer(Extension(schema))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::memory_barrier_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::cors_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
