use crate::admission_control::{AdmissionControl, AdmissionStack};
use crate::app::inference::native_compaction;
use crate::middleware::request_root_paths::RootPaths;
use betterlite_config::types::Config;
mod access_group_read;
mod access_group_write;
pub(crate) mod agent_daily_activity;
mod agent_discovery;
pub(crate) mod anthropic_messages;
mod assistant_object;
mod assistant_runs;
mod assistant_thread;
mod audio;
mod auto_router_preview;
mod auto_router_read_api;
mod batch;
mod batch_create;
mod batch_list;
mod batch_read;
mod budget_api;
mod bulk_user;
mod callback_replay;
pub(crate) mod chat;
mod claude_gateway_oauth;
mod claude_gateway_settings;
mod claude_plugin_access;
mod claude_plugin_read;
mod claude_plugin_write;
mod claude_skill_read;
mod claude_skill_write;
pub(crate) mod completions;
mod container_files;
mod containers;
mod credentials;
mod cursor_responses_compat;
mod customer_create;
mod customer_read;
mod customer_update;
mod customer_validation;
mod debug_report;
pub(crate) mod embeddings;
pub(crate) mod fallback_management;
pub(crate) mod file_content;
mod file_read;
mod file_upload;
mod image;
mod jwt_mapping_api;
#[path = "routes/key_auth/mod.rs"]
pub(crate) mod key_auth;
mod key_block;
mod key_bulk_update;
mod key_delete;
mod key_info;
mod key_list;
pub(crate) mod key_management;
mod key_regenerate;
mod key_update;
mod login;
mod managed_file;
mod management_v1;
mod master_key_rotation;
pub(crate) mod mcp_byok_consent;
pub(crate) mod mcp_byok_oauth;
mod messages_token;
mod model_block;
mod model_create;
mod model_group_budget;
mod model_group_read;
mod model_group_write;
mod model_info_shared;
mod model_info_v1;
mod model_info_v2;
mod model_management;
mod model_patch;
mod model_prompt_preview;
pub(crate) mod model_public_settings;
mod model_write;
mod moderations;
mod ocr;
pub(crate) mod organization_activity;
mod organization_create;
pub(crate) mod organization_members;
mod organization_patch_v2;
mod organization_read;
mod organization_update;
pub(crate) mod prompt_tools;
mod prompts;
pub(crate) mod realtime;
mod realtime_secret;
mod realtime_websocket;
pub(crate) mod rerank;
pub(crate) mod responses;
mod responses_input_tokens;
mod responses_read;
mod responses_ws_auth;
pub(crate) mod router_preview_validation;
mod router_settings;
mod shadow_eval_lifecycle;
mod shadow_eval_results;
mod tag_reads;
mod tag_writes;
mod team_activity;
mod team_callbacks;
pub(crate) mod team_create;
mod team_delete;
mod team_info;
mod team_lists;
mod team_logging_controls;
mod team_member_bulk;
pub(crate) mod team_member_delete;
mod team_member_resets;
pub(crate) mod team_member_writes;
mod team_merge_patch;
pub(crate) mod team_models;
mod team_state;
mod team_update;
pub(crate) mod tests;
mod tool_policy;
mod tool_reports;
mod ui_sessions;
mod user_activity;
mod user_bulk_update;
mod user_delete;
mod user_fields;
mod user_info;
mod user_list;
pub(crate) mod user_management;
mod user_search_scope;
mod user_update;
mod video_character;
mod video_content_remix;
mod video_create;
mod video_edit;

use crate::app;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::pass_through::unreserved_path;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::compliance_checks::router as compliance_router;
use crate::cost_estimate_route::router as cost_estimate_router;
use crate::error_body::json_error;
use crate::model_list::model_routes;
use crate::scim::scim_router;
use crate::state::ServerState;
use crate::state::shared::Shared;
use axum::Json;
use axum::Router;
use axum::error_handling::HandleErrorLayer;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::middleware;
use betterlite_error::envelope::DetailBody;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;
use tower::timeout::TimeoutLayer;

macro_rules! merge_stubs {
    ($state:expr; $($module:ident),+ $(,)?) => {
        Router::new()
            $(.merge($module::routes($state)))+
            .merge(key_block::handlers::mount(key_block::deps::build($state)))
            .merge(key_list::routes($state))
            .merge(model_group_budget::routes($state))
            .merge(model_info_v2::routes($state))
            .merge(model_public_settings::routes($state))
            .merge(organization_activity::routes($state))
            .merge(organization_read::routes($state))
            .merge(realtime_websocket::routes($state))
            .merge(crate::release_info::routes($state))
            .merge(responses_read::routes($state))
            .merge(shadow_eval_lifecycle::routes($state))
            .merge(team_activity::routes($state))
            .merge(team_info::routes($state))
            .merge(team_member_delete::routes($state))
            .merge(team_models::routes($state))
            .merge(tool_reports::routes($state))
            .merge(user_delete::routes($state))
            .merge(user_management::routes($state))
            .merge(video_content_remix::routes($state))
    };
}

fn stub_router(state: &Arc<ServerState>) -> Router {
    merge_stubs! {
        state;
        access_group_read, assistant_runs, auto_router_read_api, batch_read, claude_plugin_write,
        credentials, customer_update, file_upload, key_bulk_update, key_management, managed_file,
        messages_token, model_group_read, model_management, model_write, organization_create,
        prompt_tools, organization_update, rerank, responses_ws_auth, shadow_eval_results,
        team_callbacks, team_lists, team_member_resets, team_state, ui_sessions, user_fields,
        user_search_scope, video_create, access_group_write, assistant_thread, batch, budget_api,
        claude_gateway_settings, claude_skill_read, cursor_responses_compat, debug_report, image,
        key_delete, key_regenerate, management_v1, model_block, model_group_write, model_patch,
        moderations, organization_members, realtime, responses, router_preview_validation,
        tag_reads, team_create, team_logging_controls, team_member_writes, team_update,
        user_activity, user_info, user_update, video_edit, anthropic_messages, audio, batch_create,
        bulk_user, claude_plugin_access, claude_skill_write, customer_create, jwt_mapping_api,
        key_info, key_update, master_key_rotation, model_create, model_info_v1,
        model_prompt_preview, ocr, organization_patch_v2, realtime_secret, responses_input_tokens,
        router_settings, tag_writes, team_delete, team_member_bulk, team_merge_patch, tool_policy,
        user_bulk_update, user_list, video_character, assistant_object, auto_router_preview,
        batch_list, callback_replay, claude_plugin_read, completions, customer_read, file_read,
    }
}

pub(crate) fn router(
    state: Arc<ServerState>,
    chat: Router,
    embeddings: Router,
    calls: &RouterCalls,
) -> Router {
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    // neither the spend-tracking quote nor the compliance routes are in the table the route-match gate admits
    let router_state = Arc::clone(&state);
    let outside_gate = cost_estimate_router::routes(&state)
        .merge(compliance_router::routes(&state))
        .merge(fallback_management::routes(&state))
        .route_layer(middleware::from_fn_with_state(
            auth,
            auth_route_patterns::stage,
        ))
        .layer(Extension(state));
    let application = base_application()
        .merge(model_routes(&router_state.config.model_list))
        .merge(agent_discovery::routes(&router_state))
        .merge(chat)
        .merge(embeddings)
        .merge(stub_router(&router_state))
        .merge(scim_router(&router_state));
    let mut router =
        key_auth::with_key_auth(app::mount(application, &router_state, calls), &router_state)
            .merge(outside_gate);
    router = router.merge(app::mount_public(Router::new(), &router_state));
    router = router.merge(login::routes(&router_state));
    router = router.merge(claude_gateway_oauth::routes(&router_state));
    app::wrap(router, &router_state)
}

fn base_application() -> Router {
    with_request_timeout(Router::new().fallback(|| async {
        (
            StatusCode::NOT_FOUND,
            Json(DetailBody {
                detail: "Not Found",
            }),
        )
    }))
}

pub(crate) fn with_request_timeout(router: Router) -> Router {
    router.layer(
        ServiceBuilder::new()
            .layer(HandleErrorLayer::new(|_: tower::BoxError| async {
                json_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "request timed out",
                    "invalid_request_error",
                    "408",
                )
            }))
            .layer(TimeoutLayer::new(Duration::from_secs(30))),
    )
}

pub(crate) fn guarded(stacked: Router, config: &Config, shared: &Shared) -> Router {
    let registry = Arc::clone(&shared.prometheus_registry);
    let admission = AdmissionControl::from_settings(&config.sections.admission_control, registry);
    let stack = AdmissionStack {
        admission: Arc::new(admission),
        in_flight: Arc::clone(&shared.in_flight),
    };
    let admitted = stack.wrap(stacked);
    let root_wrapped = match RootPaths::from_settings(&config.sections.request_root_paths) {
        Some(paths) => paths.wrap(admitted),
        None => admitted,
    };
    let scalar_root = config.sections.request_root_paths.server_root_path.clone();
    let compacted = native_compaction::install(root_wrapped, scalar_root);
    // the outer router holds only a fallback, so its layer rewrites the path before the inner router matches it
    Router::new()
        .fallback_service(compacted)
        .layer(middleware::map_request(unreserved_path))
}
