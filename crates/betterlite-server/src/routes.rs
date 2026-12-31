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
mod completions;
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
mod mcp_byok_oauth;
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
mod realtime;
mod realtime_secret;
mod realtime_websocket;
pub(crate) mod rerank;
pub(crate) mod responses;
mod responses_input_tokens;
mod responses_read;
mod responses_ws_auth;
mod router_preview_validation;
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
use axum::extract::{Extension, Request};
use axum::http::uri::PathAndQuery;
use axum::http::{StatusCode, Uri};
use axum::middleware;
use betterlite_error::envelope::DetailBody;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;
use tower::timeout::TimeoutLayer;

// the stub routers merge in one list; splitting them into near-identical halves trips the similarity check
macro_rules! stub_router {
    ($state:expr) => {
        Router::new()
            .merge(access_group_read::routes($state))
            .merge(assistant_runs::routes($state))
            .merge(auto_router_read_api::routes($state))
            .merge(batch_read::routes($state))
            .merge(claude_plugin_write::routes($state))
            .merge(credentials::routes($state))
            .merge(customer_update::routes($state))
            .merge(file_upload::routes($state))
            .merge(key_bulk_update::routes($state))
            .merge(key_management::routes($state))
            .merge(managed_file::routes($state))
            .merge(messages_token::routes($state))
            .merge(model_group_read::routes($state))
            .merge(model_management::routes($state))
            .merge(model_write::routes($state))
            .merge(organization_create::routes($state))
            .merge(prompt_tools::routes($state))
            .merge(organization_update::routes($state))
            .merge(rerank::routes($state))
            .merge(responses_ws_auth::routes($state))
            .merge(shadow_eval_results::routes($state))
            .merge(team_callbacks::routes($state))
            .merge(team_lists::routes($state))
            .merge(team_member_resets::routes($state))
            .merge(team_state::routes($state))
            .merge(ui_sessions::routes($state))
            .merge(user_fields::routes($state))
            .merge(user_search_scope::routes($state))
            .merge(video_create::routes($state))
            .merge(access_group_write::routes($state))
            .merge(assistant_thread::routes($state))
            .merge(batch::routes($state))
            .merge(budget_api::routes($state))
            .merge(claude_gateway_settings::routes($state))
            .merge(claude_skill_read::routes($state))
            .merge(cursor_responses_compat::routes($state))
            .merge(debug_report::routes($state))
            .merge(image::routes($state))
            .merge(key_delete::routes($state))
            .merge(key_regenerate::routes($state))
            .merge(management_v1::routes($state))
            .merge(model_block::routes($state))
            .merge(model_group_write::routes($state))
            .merge(model_patch::routes($state))
            .merge(moderations::routes($state))
            .merge(organization_members::routes($state))
            .merge(realtime::routes($state))
            .merge(responses::routes($state))
            .merge(router_preview_validation::routes($state))
            .merge(tag_reads::routes($state))
            .merge(team_create::routes($state))
            .merge(team_logging_controls::routes($state))
            .merge(team_member_writes::routes($state))
            .merge(team_update::routes($state))
            .merge(user_activity::routes($state))
            .merge(user_info::routes($state))
            .merge(user_update::routes($state))
            .merge(video_edit::routes($state))
            .merge(anthropic_messages::routes($state))
            .merge(audio::routes($state))
            .merge(batch_create::routes($state))
            .merge(bulk_user::routes($state))
            .merge(claude_plugin_access::routes($state))
            .merge(claude_skill_write::routes($state))
            .merge(customer_create::routes($state))
            .merge(jwt_mapping_api::routes($state))
            .merge(key_info::routes($state))
            .merge(key_update::routes($state))
            .merge(master_key_rotation::routes($state))
            .merge(model_create::routes($state))
            .merge(model_info_v1::routes($state))
            .merge(model_prompt_preview::routes($state))
            .merge(ocr::routes($state))
            .merge(organization_patch_v2::routes($state))
            .merge(realtime_secret::routes($state))
            .merge(responses_input_tokens::routes($state))
            .merge(router_settings::routes($state))
            .merge(tag_writes::routes($state))
            .merge(team_delete::routes($state))
            .merge(team_member_bulk::routes($state))
            .merge(team_merge_patch::routes($state))
            .merge(tool_policy::routes($state))
            .merge(user_bulk_update::routes($state))
            .merge(user_list::routes($state))
            .merge(video_character::routes($state))
            .merge(assistant_object::routes($state))
            .merge(auto_router_preview::routes($state))
            .merge(batch_list::routes($state))
            .merge(callback_replay::routes($state))
            .merge(claude_plugin_read::routes($state))
            .merge(completions::routes($state))
            .merge(customer_read::routes($state))
            .merge(file_read::routes($state))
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
        .merge(stub_router!(&router_state))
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

// uvicorn hands Starlette the decoded path while axum matches the raw one, so an escaped unreserved character (RFC 3986 section 2.3) is written plain before any route or auth stack is picked
async fn unreserved_path(mut request: Request) -> Request {
    let path = request.uri().path();
    if !path.contains('%') {
        return request;
    }
    let mut target = decode_unreserved(path);
    if let Some(query) = request.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    let Ok(plain) = PathAndQuery::try_from(target) else {
        return request;
    };
    let mut parts = request.uri().clone().into_parts();
    parts.path_and_query = Some(plain);
    if let Ok(uri) = Uri::from_parts(parts) {
        *request.uri_mut() = uri;
    }
    request
}

// an escape of a reserved character such as / or of % itself stays as sent, so a path parameter keeps its own segments
pub(crate) fn decode_unreserved(path: &str) -> String {
    let mut pieces = path.split('%');
    let mut plain = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let decoded = piece
            .get(..2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .filter(|octet| octet.is_ascii_alphanumeric() || b"-._~".contains(octet));
        match (decoded, piece.get(2..)) {
            (Some(octet), Some(rest)) => {
                plain.push(char::from(octet));
                plain.push_str(rest);
            }
            (None, _) | (Some(_), None) => {
                plain.push('%');
                plain.push_str(piece);
            }
        }
    }
    plain
}
