use crate::api::cursor_responses_compat::{CHAT_PATH, before_auth};
use crate::api::vector_store_routes::{Operation, search_method_error};
use axum::extract::{MatchedPath, Request};
use axum::response::{IntoResponse, Response};
use axum::{Json, body::Body, http::StatusCode, middleware::Next};
use betterlite_auth::auxiliary_routes;
use betterlite_auth::management_routes;
use betterlite_auth::organization_route_policy::role_check::ORGANIZATION_CREATE_ROUTE;
use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::{
    RouteValue, check_route_access, route_matches_pattern,
};
use betterlite_server_management::access_group_read::http::{GET_PATH, LIST_PATH};
use betterlite_server_spend::daily_activity_router::is_registered_path;
use percent_encoding::percent_decode_str;
use serde::Serialize;

use crate::api::messages_token_route::EVENT_LOGGING_PATH;
use crate::api::vector_search_routes::{INDEX_PATH, search_id};
use crate::app::admin::{debugging, prompts};
use crate::app::management::KEYED_PATHS;
use crate::auth::auth_errors::raised_exception;
use crate::auth::failures::{StageFailure, stage_failure_response};
use crate::auto_router_read_api::READ_PATHS;
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::error_body::json_error;
use crate::management::spend_facets::PATHS as SPEND_FACET_PATHS;
use crate::router_settings::ROUTE_PATHS;
use crate::routes::model_public_settings::{MAKE_PUBLIC_PATH, USEFUL_LINKS_PATH};
use crate::routes::organization_activity::ORGANIZATION_ACTIVITY_PATH;
use crate::routes::team_models::{ADD_PATH, DELETE_PATH};
use crate::scim_placeholder_repair::{SCIM_PLACEHOLDER_MERGE_PATH, SCIM_PLACEHOLDERS_PATH};
use crate::shadow_eval_results::SHADOW_EVAL_ROUTES;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;
use std::sync::Arc;

#[path = "../routes/credentials/admission.rs"]
mod credential_routes;
mod tables;
mod tests;

use tables::{BUDGET_ROUTES, CUSTOMER_WRITE_ROUTES, RESOURCE_ROUTE_PATTERNS};

const MAX_ROUTE_PATH_BYTES: usize = 8_192;

// B1709's callback-ingest path: the route and this gate must admit exactly the same string
pub(crate) const CALLBACK_LOGS_PATH: &str = "/v1/rust_control_plane/logs";

// LiteLLM serves both writes from its management endpoints but lists neither path in management_routes
const MODEL_BLOCK_ROUTES: [&str; 2] = ["/model/block", "/model/unblock"];
// model_deprecations serves both spellings, and no admitted table carries either
const MODEL_DEPRECATION_ROUTES: [&str; 2] = ["/model/deprecations", "/v1/model/deprecations"];
// B2342's organization settings form patches through the v2 route; no route table carries the template
const ORGANIZATION_V2_PATCH_PATTERN: &str = "/v2/organization/{organization_id}";

// tag_management_endpoints registers all four; LiteLLM's route tables carry only the list and daily reads
const TAG_ROUTE_PATHS: [&str; 4] = ["/tag/new", "/tag/info", "/tag/update", "/tag/delete"];

// The tool path converter keeps a slash, so an empty tool name reads /v1/tool//overrides.
const TOOL_ROUTE_PATTERNS: [&str; 1] = ["/v1/tool/{tool_name:path}"];

// B1642's discovery routes and B1641's directory reads; the other SCIM methods share the resource paths
const SCIM_ROUTES: [&str; 11] = [
    "/scim/v2",
    "/scim/v2/",
    "/scim/v2/ResourceTypes",
    "/scim/v2/ResourceTypes/{resource_type_id}",
    "/scim/v2/Schemas",
    "/scim/v2/Schemas/{schema_id:path}",
    "/scim/v2/ServiceProviderConfig",
    "/scim/v2/Users",
    "/scim/v2/Users/{user_id}",
    "/scim/v2/Groups",
    "/scim/v2/Groups/{group_id}",
];
// LiteLLM registers placeholder repair separately from its shared management route table.
const SCIM_PLACEHOLDER_ROUTES: [&str; 2] = [SCIM_PLACEHOLDERS_PATH, SCIM_PLACEHOLDER_MERGE_PATH];

// Probes and the kubelet preStop hook reach these without a key, in LiteLLM and in betterlite
pub const PUBLIC_HEALTH_PATHS: [&str; 4] = [
    "/health/liveliness",
    "/health/liveness",
    "/health/readiness",
    "/health/drain",
];

// B813's UI team search is registered by its own router and absent from the shared route tables
const TEAM_FILTER_UI_PATH: &str = "/team/filter/ui";

// The diagnostics keep the master-key check and only need admitting past the route table
const AUTHENTICATED_HEALTH_PATHS: [&str; 5] = [
    "/health/readiness/details",
    "/health/backlog",
    "/health/license",
    "/settings",
    "/active/callbacks",
];

// /debug/report authenticates like every route; its handler keeps LiteLLM's proxy admin check
const DEBUG_REPORT_PATH: &str = "/debug/report";

#[derive(Debug, thiserror::Error, Serialize)]
#[serde(tag = "detail")]
pub enum RouteMatchError {
    #[error("route not recognized")]
    #[serde(rename = "Not Found")]
    Unrecognized,
}

impl IntoResponse for RouteMatchError {
    fn into_response(self) -> Response {
        (StatusCode::NOT_FOUND, Json(self)).into_response()
    }
}

pub fn admit(route: &str, method: &str) -> Result<(), RouteMatchError> {
    let recognized = classifier::is_llm_api_route(&RouteValue::Text(route))
        || check_route_access(route, &management_routes::management_routes())
        || check_route_access(route, auxiliary_routes::SELF_MANAGED_ROUTES)
        || SPEND_FACET_PATHS.contains(&route)
        || CUSTOMER_WRITE_ROUTES.contains(&route)
        || route == TEAM_FILTER_UI_PATH
        || check_route_access(route, &management_routes::admin_viewer_routes())
        || credential_routes::methods(route).is_some()
        || BUDGET_ROUTES.contains(&route)
        || TAG_ROUTE_PATHS.contains(&route)
        || check_route_access(route, &TOOL_ROUTE_PATTERNS)
        || check_route_access(route, &SCIM_ROUTES)
        || check_route_access(route, &SCIM_PLACEHOLDER_ROUTES)
        || check_route_access(route, &prompts::PATHS)
        || auxiliary_routes::INFO_ROUTES.contains(&route)
        || AUTHENTICATED_HEALTH_PATHS.contains(&route)
        || route == DEBUG_REPORT_PATH
        || vector_route(route, method)
        || KEYED_PATHS.contains(&route)
        || is_registered_path(route)
        || [CACHE_ACTIVITY_PATH, EVENT_LOGGING_PATH].contains(&route)
        || route == MAKE_PUBLIC_PATH
        || route == USEFUL_LINKS_PATH
        || MODEL_BLOCK_ROUTES.contains(&route)
        || MODEL_DEPRECATION_ROUTES.contains(&route)
        || organization_route(route)
        || route == CALLBACK_LOGS_PATH
        || [ADD_PATH, DELETE_PATH].contains(&route)
        || ROUTE_PATHS.contains(&route)
        || READ_PATHS.contains(&route)
        || SHADOW_EVAL_ROUTES
            .iter()
            .any(|pattern| route_matches_pattern(&RouteValue::Text(route), pattern))
        || classifier::is_mcp_discovery_route(route, Some(method))
        || check_route_access(route, &RESOURCE_ROUTE_PATTERNS);
    recognized
        .then_some(())
        .ok_or(RouteMatchError::Unrecognized)
}

// The organization paths the dashboard pages request, including the v2 PATCH template
fn organization_route(route: &str) -> bool {
    [ORGANIZATION_ACTIVITY_PATH, ORGANIZATION_CREATE_ROUTE].contains(&route)
        || check_route_access(route, management_routes::ORG_ADMIN_ONLY_ROUTES)
        || route_matches_pattern(&RouteValue::Text(route), ORGANIZATION_V2_PATCH_PATTERN)
}

pub(crate) async fn stage(request: Request, next: Next) -> Response {
    let Some(route) = decoded_route_path(request.uri().path()) else {
        return RouteMatchError::Unrecognized.into_response();
    };
    if PUBLIC_HEALTH_PATHS.contains(&route.as_str()) {
        return next.run(request).await;
    }
    if let Some(response) = search_method_error(&route, request.method())
        .or_else(|| credential_routes::method_error(&route, request.method()))
    {
        return response;
    }
    // LiteLLM's permission tables omit the mounted access groups and include unmounted projects.
    let matched = request.extensions().get::<MatchedPath>();
    if matched.is_none() && route.starts_with("/project/") {
        return RouteMatchError::Unrecognized.into_response();
    }
    if matched.is_some_and(|path| {
        let pattern = path.as_str();
        matches!(pattern, LIST_PATH | GET_PATH)
            && route_matches_pattern(&RouteValue::Text(&route), pattern)
    }) {
        return next.run(mark_admitted(request)).await;
    }
    let method = request.method().as_str().to_owned();
    if admit(&route, &method).is_err() && !debugging::is_mounted(&request) {
        return RouteMatchError::Unrecognized.into_response();
    }
    let admitted = mark_admitted(request);
    match (route.as_str(), method.as_str()) {
        (CHAT_PATH, "POST") => cursor_auth(admitted, next).await,
        (path, verb) if vector_route(path, verb) => vector_auth(admitted, next, path, verb).await,
        _ => next.run(admitted).await,
    }
}

async fn cursor_auth(request: Request, next: Next) -> Response {
    match before_auth(request).await {
        Ok(resolved) => next.run(resolved).await,
        Err(response) => *response,
    }
}

fn vector_route(path: &str, method: &str) -> bool {
    match (method, path) {
        ("GET" | "POST", INDEX_PATH) | ("POST", "/vector_stores" | "/v1/vector_stores") => true,
        ("POST", candidate) if search_id(candidate).is_some() => true,
        _ => Operation::resolve(path, method).is_some(),
    }
}

#[derive(Clone, Copy)]
struct RouteMatchAdmitted;

fn mark_admitted(mut request: Request) -> Request {
    request.extensions_mut().insert(RouteMatchAdmitted);
    request
}

#[must_use]
pub fn decoded_route_path(path: &str) -> Option<String> {
    if path.len() > MAX_ROUTE_PATH_BYTES {
        return None;
    }
    Some(percent_decode_str(path).decode_utf8().ok()?.into_owned())
}

// B003 retains the authenticated context, so the inner auth layer can reuse it without running the checks twice.
async fn vector_auth(mut request: Request, next: Next, path: &str, method: &str) -> Response {
    // B003 reads JSON before dispatch. Store reads and deletes have no body, even if a client supplied one.
    if matches!(
        Operation::resolve(path, method),
        Some(Operation::List | Operation::Retrieve(_) | Operation::Delete(_))
    ) {
        *request.body_mut() = Body::empty();
    }
    let Some(server) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return next.run(request).await;
    };
    let Some(master) = server.config.general_settings.master_key.clone() else {
        return next.run(request).await;
    };
    let auth = authorize(server, Some(master), request, stage_failure_response);
    match Box::pin(auth).await {
        Ok(authorized) => next.run(authorized).await,
        Err(denial) => {
            let failure = denial.failure.as_deref();
            if matches!(failure, Some(StageFailure::AuthRequestPolicy(_))) {
                return *denial.response;
            }
            let exception = failure.and_then(raised_exception);
            // A database outage also answers no_db_connection, but with the 503 LiteLLM's handler derives from its code.
            if matches!(failure, Some(StageFailure::Authentication(_)))
                || denial.response.status() == StatusCode::UNAUTHORIZED
                || exception.is_some_and(|error| {
                    error.error_type == "no_db_connection" && error.code == "400"
                })
            {
                return json_error(
                    StatusCode::UNAUTHORIZED,
                    "the API key is not valid",
                    "authentication_error",
                    "401",
                );
            }
            *denial.response
        }
    }
}
