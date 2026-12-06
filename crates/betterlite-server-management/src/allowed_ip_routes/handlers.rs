use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use crate::bulk_team_removal::caller::RemovalCaller;

use super::SUCCESS;
use super::request::decode_allowed_ip_request;
use super::service;
use super::state::AllowedIpState;

#[derive(Serialize)]
struct SuccessBody {
    message: String,
    status: &'static str,
}

#[derive(Serialize)]
struct DataBody {
    data: JsonValue,
}

pub(super) async fn get_handler(
    State(state): State<AllowedIpState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(_context)) = caller else {
        return unauthenticated();
    };
    let body = DataBody {
        data: service::allowed_ips(&state),
    };
    (StatusCode::OK, Json(body)).into_response()
}

pub(super) async fn add_handler(
    State(state): State<AllowedIpState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let request = match decode_allowed_ip_request(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let caller = caller_identity(&context.principal);
    match service::add_allowed_ip(&state, &request.ip, &caller).await {
        Ok(()) => added(&request.ip),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn delete_handler(
    State(state): State<AllowedIpState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let request = match decode_allowed_ip_request(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let caller = caller_identity(&context.principal);
    match service::delete_allowed_ip(&state, &request.ip, &caller).await {
        Ok(()) => deleted(&request.ip),
        Err(error) => error.into_response(),
    }
}

fn added(ip: &str) -> Response {
    let body = SuccessBody {
        message: format!("IP {ip} address added successfully"),
        status: SUCCESS,
    };
    (StatusCode::OK, Json(body)).into_response()
}

fn deleted(ip: &str) -> Response {
    let body = SuccessBody {
        message: format!("IP {ip} deleted successfully"),
        status: SUCCESS,
    };
    (StatusCode::OK, Json(body)).into_response()
}

// the user_api_key_dict attribution B10137's audit row reads, from the caller's key when it has a user
fn caller_identity(principal: &Principal) -> CallerIdentity {
    let Some(key) = principal.source_key.0.as_ref() else {
        return CallerIdentity::default();
    };
    match RemovalCaller::from_auth(key) {
        Ok(caller) => caller.identity(),
        Err(error) => {
            tracing::error!("the caller identity could not be read: {error}");
            CallerIdentity::default()
        }
    }
}
