use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use chrono::Days;
use secrecy::ExposeSecret;

use crate::auth::auth_identity::AuthContext;
use crate::spend::totals::responses::detail_error;
use crate::tracing_routes::router::unauthenticated;

use super::error::{NO_DB_CONNECTED, caught_failure};
use super::query::{EndUserSpendBody, decode_end_users_body};
use super::rows::EndUsersBody;
use super::state::DiagnosticsState;
use super::store::EndUserSpendRequest;

// SELECT DISTINCT end_user: nulls are values LiteLLM's clients filter themselves
pub(super) async fn all_end_users_respond(
    State(state): State<DiagnosticsState>,
    identity: Option<Extension<AuthContext>>,
) -> Response {
    if identity.is_none() {
        return unauthenticated();
    }
    let Some(store) = state.store.as_deref() else {
        return detail_error(StatusCode::INTERNAL_SERVER_ERROR, NO_DB_CONNECTED);
    };
    match store.all_end_users().await {
        Ok(None) => Json(Vec::<Option<String>>::new()).into_response(),
        Ok(Some(end_users)) => Json(EndUsersBody { end_users }).into_response(),
        Err(error) => caught_failure(&error),
    }
}

// startTime defaults to thirty days before now and endTime to now, each only when it is absent
fn spend_window<'request>(
    request: &'request EndUserSpendBody,
    state: &DiagnosticsState,
) -> EndUserSpendRequest<'request> {
    let now = state.clock.now();
    let start = request
        .start_time
        .unwrap_or_else(|| now.checked_sub_days(Days::new(30)).unwrap_or(now));
    let end = request.end_time.unwrap_or_else(|| state.clock.now());
    let api_key = request.api_key.as_ref().map(ExposeSecret::expose_secret);
    EndUserSpendRequest {
        start,
        end,
        api_key,
    }
}

pub(super) async fn end_users_spend_respond(
    State(state): State<DiagnosticsState>,
    identity: Option<Extension<AuthContext>>,
    raw_body: Bytes,
) -> Response {
    if identity.is_none() {
        return unauthenticated();
    }
    let body = match decode_end_users_body(&raw_body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(StatusCode::INTERNAL_SERVER_ERROR, NO_DB_CONNECTED);
    };
    let request = spend_window(&body, &state);
    match store.end_user_spend(request).await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => caught_failure(&error),
    }
}
