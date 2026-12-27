use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use crate::bulk_team_removal::caller::RemovalCaller;

use super::SUCCESS;
use super::request::decode_allowed_ip_request;
use super::service::{self, RuntimeEdit};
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

pub(super) fn get_response(
    state: &AllowedIpState,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(_context)) = caller else {
        return unauthenticated();
    };
    let body = DataBody {
        data: match state.overlay.allowed_ips(state) {
            Ok(data) => data,
            Err(error) => return error.into_response(),
        },
    };
    (StatusCode::OK, Json(body)).into_response()
}

pub(super) async fn edit_response(
    state: &AllowedIpState,
    caller: Option<Extension<AuthContext>>,
    headers: &HeaderMap,
    body: Bytes,
    edit: RuntimeEdit,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let request = match decode_allowed_ip_request(headers.get(CONTENT_TYPE), &body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let identity = caller_identity(&context.principal);
    let outcome = service::edit_allowed_ip(state, &request.ip, &identity, edit).await;
    match outcome {
        Ok(()) => success(&request.ip, edit),
        Err(error) => error.into_response(),
    }
}

fn success(ip: &str, edit: RuntimeEdit) -> Response {
    let message = match edit {
        RuntimeEdit::Add => format!("IP {ip} address added successfully"),
        RuntimeEdit::Delete => format!("IP {ip} deleted successfully"),
    };
    let body = SuccessBody {
        message,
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
