use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::http::header::{HeaderValue, SET_COOKIE};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::ui_sessions::change::change_password as apply_password_change;
use betterlite_server_management::ui_sessions::decode::decode_password_change_request;
use betterlite_server_management::ui_sessions::error::UiSessionError;
use betterlite_server_management::ui_sessions::logout::logout as apply_logout;
use serde::Serialize;

use super::error;
use super::state::UiSessionState;
use crate::auth::auth_identity::AuthContext;

// Starlette's delete_cookie("token") defaults: path /, max-age and expiry zero, SameSite=lax. Python 3.13
// renders the zero expiry as the response time; the epoch date keeps this header deterministic.
const CLEAR_SESSION_COOKIE: &str =
    "token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax";

#[derive(Serialize)]
struct SessionLogoutResponse {
    message: &'static str,
}

// POST /user/password/change: FastAPI validates the body before the endpoint, so a malformed body 422s
// ahead of the database and session checks.
pub(crate) async fn change_password(
    State(state): State<Arc<UiSessionState>>,
    Extension(context): Extension<AuthContext>,
    body: Bytes,
) -> Response {
    let request = match decode_password_change_request(&body) {
        Ok(request) => request,
        Err(decode_error) => return error::response(decode_error),
    };
    let Some(caller) = context.principal.source_key.0.as_ref() else {
        // No key record behind the credential: neither a password login session nor a revocable UI token.
        return error::response(UiSessionError::NotPasswordSession);
    };
    match apply_password_change(&state.change_deps(), caller, &request).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(failure) => error::response(failure),
    }
}

// POST /session/logout: no body or key selector, so the token comes only from the authenticated caller.
pub(crate) async fn logout(
    State(state): State<Arc<UiSessionState>>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    let Some(caller) = context.principal.source_key.0.as_ref() else {
        return error::response(UiSessionError::NotUiSession);
    };
    match apply_logout(&state.logout_deps(), caller).await {
        Ok(outcome) => {
            let mut answer = (
                StatusCode::OK,
                Json(SessionLogoutResponse {
                    message: outcome.message,
                }),
            )
                .into_response();
            // A failing stage never reaches this point, so the cookie survives an archive, delete or cache error.
            answer
                .headers_mut()
                .insert(SET_COOKIE, HeaderValue::from_static(CLEAR_SESSION_COOKIE));
            answer
        }
        Err(failure) => error::response(failure),
    }
}
