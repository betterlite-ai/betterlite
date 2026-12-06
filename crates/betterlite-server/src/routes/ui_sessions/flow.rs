use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::http::header::{HeaderValue, SET_COOKIE};
use axum::response::{IntoResponse, Response};
use betterlite_server_management::proxy_request_contracts::user::ChangePasswordRequest;
use betterlite_server_management::ui_sessions::change::change_password as apply_password_change;
use betterlite_server_management::ui_sessions::decode::decode_password_change_request;
use betterlite_server_management::ui_sessions::error::UiSessionError;
use betterlite_server_management::ui_sessions::logout::logout as apply_logout;
use serde::Serialize;

use super::error;
use super::state::UiSessionState;
use crate::auth::auth_identity::AuthContext;

// Starlette's delete_cookie("token") defaults: path /, zero max-age and expiry, SameSite=lax; Python renders a zero expiry as Thu, 01 Jan 1970 00:00:00 GMT, so this header is the framework's.
const CLEAR_SESSION_COOKIE: &str =
    "token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax";

#[derive(Serialize)]
struct SessionLogoutResponse {
    message: &'static str,
}

// One place turns a management call's result into the route's answer: the value as HTTP, or the typed envelope for the failure.
fn respond<T: IntoResponse>(outcome: Result<T, UiSessionError>) -> Response {
    match outcome {
        Ok(value) => value.into_response(),
        Err(failure) => error::response(failure),
    }
}

fn logout_response(message: &'static str) -> Response {
    let mut response = (StatusCode::OK, Json(SessionLogoutResponse { message })).into_response();
    // A failing stage never reaches this point, so the cookie survives an archive, delete or cache error.
    response
        .headers_mut()
        .insert(SET_COOKIE, HeaderValue::from_static(CLEAR_SESSION_COOKIE));
    response
}

enum SessionCall {
    Change(ChangePasswordRequest),
    Logout,
}

// Both endpoints share the caller gate and the answer envelope; only the management call and its success body differ.
async fn invoke(state: &UiSessionState, context: &AuthContext, call: SessionCall) -> Response {
    let absent = match &call {
        SessionCall::Change(_) => UiSessionError::NotPasswordSession,
        SessionCall::Logout => UiSessionError::NotUiSession,
    };
    // Without a key record behind the credential there is neither a password login session nor a revocable UI token.
    let Some(caller) = context.principal.source_key.0.as_ref() else {
        return error::response(absent);
    };
    match call {
        SessionCall::Change(request) => respond(
            apply_password_change(&state.change_deps(), caller, &request)
                .await
                .map(|body| (StatusCode::OK, Json(body))),
        ),
        SessionCall::Logout => respond(
            apply_logout(&state.logout_deps(), caller)
                .await
                .map(|outcome| logout_response(outcome.message)),
        ),
    }
}

// POST /user/password/change: FastAPI validates the body before the endpoint, so a malformed body 422s ahead of the database and session checks.
pub(crate) async fn change_password(
    State(state): State<Arc<UiSessionState>>,
    Extension(context): Extension<AuthContext>,
    body: Bytes,
) -> Response {
    let request = match decode_password_change_request(&body) {
        Ok(request) => request,
        Err(decode_error) => return error::response(decode_error),
    };
    invoke(&state, &context, SessionCall::Change(request)).await
}

// POST /session/logout: no body or key selector, so the token comes only from the authenticated caller.
pub(crate) async fn logout(
    State(state): State<Arc<UiSessionState>>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    invoke(&state, &context, SessionCall::Logout).await
}
