use crate::api::cursor_responses_compat::{CHAT_PATH, before_auth};
use crate::api::realtime_websocket_route::{Handshake, PATHS};
use crate::api::responses_ws_auth::live::retain_headers;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_search_routes::{INDEX_PATH, search_id};
use crate::api::vector_store_routes::{Operation, search_method_error};
use crate::api::video_content_remix_routes as video;
use crate::app::admin::debugging;
use crate::app::mcp::{server_admin, user_routes};
use crate::app::pass_through;
use crate::app::pass_through::configured::matching::RouteMatch;
use crate::app::pass_through::routes::saas_vgw::vgw::registration as vgw;
use crate::app::pass_through::routes::{aws_speech, saas_vgw, vertex_azure};
use crate::auth::auth_errors::raised_exception;
use crate::auth::failures::{StageFailure, stage_failure_response};
use crate::error_body::json_error;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;
use axum::extract::{MatchedPath, Request};
use axum::http::header::ALLOW;
use axum::response::{IntoResponse, Response};
use axum::{Json, body::Body, http::StatusCode, middleware::Next};
pub(crate) use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_auth::route_match::templates::{RouteValue, route_matches_pattern};
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::access_group_read::http::{GET_PATH, LIST_PATH};
use betterlite_server_mcp::agent_daily_activity::request::PATH as AGENT_ACTIVITY;
use betterlite_server_mcp::mcp::submission_review::REVIEW_PATHS;
use std::sync::Arc;
use tokio::sync::Notify;
use tower::ServiceExt as _;

mod agents;
#[path = "../routes/credentials/admission.rs"]
mod credential_routes;
pub(crate) mod file_paths;
mod inference;
mod management;
mod models;
mod operations;
mod spend;
mod tests;
mod vector;

// B1709's callback-ingest path: the route and this gate must admit exactly the same string
pub(crate) const CALLBACK_LOGS_PATH: &str = "/v1/rust_control_plane/logs";

// Probes and the kubelet preStop hook reach these without a key, in LiteLLM and in betterlite
pub const PUBLIC_HEALTH_PATHS: [&str; 4] = [
    "/health/liveliness",
    "/health/liveness",
    "/health/readiness",
    "/health/drain",
];

#[derive(Debug, thiserror::Error)]
pub enum RouteMatchError {
    #[error("route not recognized")]
    Unrecognized,
}

impl IntoResponse for RouteMatchError {
    fn into_response(self) -> Response {
        (
            StatusCode::NOT_FOUND,
            Json(DetailBody {
                detail: "Not Found",
            }),
        )
            .into_response()
    }
}

// A new route's admission goes into its area module under route_match/.
pub fn admit(route: &str, method: &str) -> Result<(), RouteMatchError> {
    let recognized = management::admits(route)
        || models::admits(route)
        || spend::admits(route)
        || route == AGENT_ACTIVITY
        || agents::admits(route, method)
        || inference::admits(route, method)
        || operations::admits(route);
    recognized
        .then_some(())
        .ok_or(RouteMatchError::Unrecognized)
}

fn method_error(route: &str, request: &Request) -> Option<Response> {
    search_method_error(route, request.method())
        .or_else(|| credential_routes::method_error(route, request.method()))
        .or_else(|| agents::method_error(route, request.method()))
        .or_else(|| vgw::method_error(route, request))
        .or_else(|| saas_vgw::method_error(route, request))
}

pub(crate) async fn stage(request: Request, next: Next) -> Response {
    let Some(route) = decoded_route_path(request.uri().path()) else {
        return RouteMatchError::Unrecognized.into_response();
    };
    if PUBLIC_HEALTH_PATHS.contains(&route.as_str()) {
        return next.run(request).await;
    }
    if let Some(response) = method_error(&route, &request) {
        return response;
    }
    if let Some(handler) = inference::model_alias(&request, &route) {
        let Ok(answer) = handler.oneshot(mark_admitted(request)).await;
        return answer;
    }
    admit_route(request, next, &route).await
}

async fn admit_route(request: Request, next: Next, route: &str) -> Response {
    let matched = request.extensions().get::<MatchedPath>();
    // Key auth buffers the upload, including on the legacy card path omitted from the permission tables.
    if let Some(path) = matched.filter(|path| agents::A2A_PATHS.contains(&path.as_str())) {
        if !route_matches_pattern(&RouteValue::Text(route), path.as_str()) {
            return RouteMatchError::Unrecognized.into_response();
        }
        // A2A signals dispatch after backend auth and push URL checks, so agent calls keep their own timeouts.
        return Box::pin(admit_pass_through(Intake::Accepted, request, next, route)).await;
    }
    if let Some(endpoint) = matched.and_then(|path| video::endpoint(path.as_str())) {
        return Box::pin(video::admit(endpoint, mark_admitted(request), next)).await;
    }
    if let Some(admission) = pass_through_admission(&request, route) {
        return Box::pin(admit_pass_through(admission, request, next, route)).await;
    }
    // LiteLLM's permission tables omit the mounted access groups and include unmounted projects.
    if matched.is_none() && route.starts_with("/project/") {
        return RouteMatchError::Unrecognized.into_response();
    }
    if matched.is_some_and(|path| {
        let pattern = path.as_str();
        matches!(pattern, LIST_PATH | GET_PATH)
            && route_matches_pattern(&RouteValue::Text(route), pattern)
    }) {
        return next.run(mark_admitted(request)).await;
    }
    let method = request.method().as_str().to_owned();
    if admit(route, &method).is_err() && !debugging::is_mounted(&request) {
        return RouteMatchError::Unrecognized.into_response();
    }
    if matched.and_then(saas_vgw::matched_root).is_some() {
        return Box::pin(dispatch_intake(request, next, route, &method)).await;
    }
    let deadline = matched.is_none_or(|path| auth_deadline(path.as_str(), &method));
    dispatch_admitted(request, next, route, &method, deadline).await
}

fn auth_deadline(pattern: &str, method: &str) -> bool {
    server_admin::is_admin_write(pattern, method)
        || REVIEW_PATHS.contains(&pattern)
        || matches!((pattern, method), ("/v1/mcp/server/health", "DELETE"))
        || pass_through::PATHS.contains(&pattern)
        || user_routes::SERVER_PATHS.contains(&pattern)
        || user_routes::LIST_PATHS.contains(&pattern)
}

enum Intake {
    Accepted,
    WrongMethod(String),
}

fn pass_through_admission(request: &Request, route: &str) -> Option<Intake> {
    if let Some(path) = request.extensions().get::<MatchedPath>() {
        let allowed = aws_speech::methods(path).or_else(|| vertex_azure::methods(path))?;
        return Some(if allowed.contains(&request.method().as_str()) {
            Intake::Accepted
        } else {
            Intake::WrongMethod(vertex_azure::allow_header(route, allowed))
        });
    }
    let server = request.extensions().get::<Arc<ServerState>>()?;
    let table = &server.shared.config_sync.pass_through.routes;
    match pass_through::configured_route(table, request)? {
        RouteMatch::WrongMethod { allow } => Some(Intake::WrongMethod(allow.join(", "))),
        RouteMatch::Missing
        | RouteMatch::Unregistered { .. }
        | RouteMatch::UnregisteredMethod { .. }
        | RouteMatch::Found { .. } => Some(Intake::Accepted),
    }
}

async fn admit_pass_through(
    admission: Intake,
    request: Request,
    next: Next,
    route: &str,
) -> Response {
    if let Intake::WrongMethod(allow) = admission {
        let refusal = detail_response(405, "Method Not Allowed");
        return ([(ALLOW, allow)], refusal).into_response();
    }
    let method = request.method().as_str().to_owned();
    dispatch_intake(request, next, route, &method).await
}

async fn dispatch_intake(mut request: Request, next: Next, route: &str, method: &str) -> Response {
    let done = Arc::new(Notify::new());
    let mark = pass_through::IntakeDone(Arc::clone(&done));
    request.extensions_mut().insert(mark);
    let serving = dispatch_admitted(request, next, route, method, false);
    pass_through::within_intake(serving, &done).await
}

async fn dispatch_admitted(
    request: Request,
    next: Next,
    route: &str,
    method: &str,
    deadline: bool,
) -> Response {
    let mut admitted = mark_admitted(request);
    retain_headers(&mut admitted, route);
    match (route, method) {
        _ if deadline => server_admin::with_auth_deadline(admitted, next).await,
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
    if PATHS.contains(&request.uri().path()) {
        // Key auth strips credential protocols, so preserve the original offers with their values hidden from Debug.
        let mut offers = Handshake(request.headers().clone());
        for value in offers.0.values_mut() {
            value.set_sensitive(true);
        }
        request.extensions_mut().insert(offers);
    }
    request.extensions_mut().insert(RouteMatchAdmitted);
    request
}

fn invalid_vector_key(failure: Option<&StageFailure>, status: StatusCode) -> bool {
    let exception = failure.and_then(raised_exception);
    // A database outage also answers no_db_connection, but with the 503 LiteLLM's handler derives from its code.
    matches!(failure, Some(StageFailure::Authentication(_)))
        || status == StatusCode::UNAUTHORIZED
        || exception
            .is_some_and(|error| error.error_type == "no_db_connection" && error.code == "400")
}

// B003 retains the authenticated context, so the inner auth layer can reuse it without running the checks twice.
async fn vector_auth(mut request: Request, next: Next, path: &str, method: &str) -> Response {
    // B003 reads JSON before dispatch. Store reads and deletes have no body, even if a client supplied one.
    let operation = Operation::resolve(path, method);
    if let Some(Operation::List | Operation::Retrieve(_) | Operation::Delete(_)) = operation {
        *request.body_mut() = Body::empty();
    }
    let Some(server) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return next.run(request).await;
    };
    let Some(master) = server.config.general_settings.master_key.clone() else {
        return vector::checked(request, next, path, &server).await;
    };
    let state = Arc::clone(&server);
    let auth = authorize(state, Some(master), request, stage_failure_response);
    match Box::pin(auth).await {
        Ok(authorized) => vector::checked(authorized, next, path, &server).await,
        Err(denial) => {
            let failure = denial.failure.as_deref();
            if matches!(failure, Some(StageFailure::AuthRequestPolicy(_))) {
                return *denial.response;
            }
            if invalid_vector_key(failure, denial.response.status()) {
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
