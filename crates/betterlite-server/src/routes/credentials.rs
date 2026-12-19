use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};

use crate::credentials;
use crate::credentials::error::CredentialError;
use crate::credentials::request::MAX_CREDENTIAL_BODY_BYTES;
use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod tests;
mod validation;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    with_request_timeout(
        credentials::router(state.credentials.handlers()).route_layer(from_fn(validate_writes)),
    )
}

// FastAPI reports request model errors as 422 before the endpoint's own error handling.
async fn validate_writes(request: Request, next: Next) -> Response {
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
