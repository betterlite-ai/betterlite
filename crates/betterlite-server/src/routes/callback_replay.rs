use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_error::envelope::DetailBody;
use betterlite_server_ops::callback_replay::records::{CallbackLogsError, decode_callback_logs};
use betterlite_server_ops::callback_replay::replayer::{CallbackReplayer, replay_batch};
use chrono::Utc;

use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::CALLBACK_LOGS_PATH;
use crate::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use crate::error_body::unauthenticated;
use crate::error_handlers::request::{LocationPart, ValidationIssue};
use crate::state::ServerState;

mod build;
mod tests;

const ADMIN_ONLY_DETAIL: &str =
    "/v1/rust_control_plane/logs is admin-only (proxy admin key required).";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let replay = match build::replayer(
        &state.config,
        Arc::clone(&state.redactor),
        Arc::clone(&state.shared.callbacks),
    ) {
        Ok(replayer) => Some(Arc::new(replayer)),
        Err(error) => {
            tracing::error!(%error, "the callback replay logging lifecycle could not be built");
            None
        }
    };
    Router::new()
        .route(CALLBACK_LOGS_PATH, post(ingest))
        .with_state(replay)
}

// FastAPI's order: the auth dependency answers 401, the body model answers 422, then the endpoint checks the role.
#[cfg_attr(test, mutants::skip)]
async fn ingest(
    State(target): State<Option<Arc<CallbackReplayer>>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let records = match decode_callback_logs(&body) {
        Ok(records) => records,
        Err(error) => return validation(&error),
    };
    let Ok(identity) = caller_identity(&context.principal) else {
        return admin_only();
    };
    if identity.user_role.as_deref() != Some(PROXY_ADMIN_ROLE) {
        return admin_only();
    }
    let Some(replay) = target else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut clock = || Utc::now().fixed_offset();
    Json(replay_batch(replay.as_ref(), &records, &mut clock).await).into_response()
}

// FastAPI's RequestValidationError body; the message names the record and field the decoder rejected.
#[cfg_attr(test, mutants::skip)]
fn validation(error: &CallbackLogsError) -> Response {
    let issue = ValidationIssue {
        error_type: error.kind().to_owned(),
        loc: vec![LocationPart::Field("body".to_owned())],
        msg: error.to_string(),
    };
    let body = DetailBody {
        detail: vec![issue],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

#[cfg_attr(test, mutants::skip)]
fn admin_only() -> Response {
    let body = DetailBody {
        detail: ADMIN_ONLY_DETAIL.to_owned(),
    };
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}
