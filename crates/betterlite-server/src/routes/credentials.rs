use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, patch};

use crate::credentials;
use crate::credentials::error::CredentialError;
use crate::credentials::request::MAX_CREDENTIAL_BODY_BYTES;
use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod path;
mod tests;
mod validation;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let handlers = state.credentials.handlers();
    let writes = patch(path::write)
        .delete(path::write)
        .with_state(handlers.clone());
    let empty = get(path::empty_lookup).with_state(handlers.clone());
    let router = credentials::router(handlers)
        .route("/credentials/by_name/", empty)
        .method_not_allowed_fallback(writes.clone())
        .route("/credentials/", writes)
        .route_layer(from_fn_with_state(Arc::clone(state), prepare));
    with_request_timeout(router)
}

// FastAPI reports request model errors as 422 before the endpoint's own error handling.
async fn prepare(State(state): State<Arc<ServerState>>, request: Request, next: Next) -> Response {
    state.credentials.initialize().await;
    if !matches!(*request.method(), Method::POST | Method::PATCH) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let method = parts.method.clone();
    let Ok(bytes) = to_bytes(body, MAX_CREDENTIAL_BODY_BYTES).await else {
        return CredentialError::BodyTooLarge.into_response();
    };
    let response = next
        .run(Request::from_parts(parts, Body::from(bytes.clone())))
        .await;
    if response.status() == StatusCode::BAD_REQUEST {
        return validation::invalid_body(&method, &bytes).unwrap_or(response);
    }
    response
}
