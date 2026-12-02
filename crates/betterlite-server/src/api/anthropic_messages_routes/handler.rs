use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::http::header::{ALLOW, HeaderValue};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::{
    ClaudeGatewayPolicyError, ensure_gateway_enabled,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{Authentication, MessagesRouteServices};
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::management_effects::wrapper::default_management_auth;

pub(crate) const MESSAGES_PATH: &str = "/v1/messages";
pub(crate) const GATEWAY_PATH: &str = "/claude_code_gateway/v1/messages";

// Both paths are POST only and run the same handler; only the gateway alias checks its setting
pub(crate) fn router(services: Arc<MessagesRouteServices>) -> Router {
    Router::new()
        .route(MESSAGES_PATH, post(messages).fallback(method_not_allowed))
        .route(GATEWAY_PATH, post(messages).fallback(method_not_allowed))
        .with_state(services)
}

async fn messages(
    State(services): State<Arc<MessagesRouteServices>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    if request.uri().path() == GATEWAY_PATH
        && let Err(ClaudeGatewayPolicyError::Disabled {
            status_code,
            detail,
        }) = ensure_gateway_enabled(&services.settings.gateway)
    {
        return detail_response(status_code, detail);
    }
    let identity = caller.map(|Extension(context)| context);
    if services.settings.authentication == Authentication::Required && identity.is_none() {
        return missing_key_response();
    }
    let source_key = identity
        .as_ref()
        .and_then(|context| context.principal.source_key.0.as_ref());
    let Ok(auth) = default_management_auth(source_key) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let Ok(key) = MessagesKey::new(&auth) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let (parts, data) = match messages_body(&services, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    Box::pin(services.pipeline.respond(parts, key, data)).await
}

// The auth read runs first, so the body is buffered and parsed only for a request that carries a key
async fn messages_body(
    services: &MessagesRouteServices,
    request: Request,
) -> Result<(Parts, JsonMap), Box<Response>> {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(error)) => {
            tracing::warn!(%error, "the request body could not be read");
            return Err(Box::new(unreadable_body_response()));
        }
    };
    match request_json(
        &parts,
        &bytes,
        &services.settings.request_body,
        &ApiLimits::default(),
    ) {
        Ok(RequestJson::Object(data)) => Ok((parts, data)),
        Ok(RequestJson::NonObject(kind)) => {
            tracing::warn!(kind, "the messages body is not a JSON object");
            Err(Box::new(
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
            ))
        }
        Err(response) => Err(response),
    }
}

async fn method_not_allowed() -> Response {
    let mut response = detail_response(
        StatusCode::METHOD_NOT_ALLOWED.as_u16(),
        "Method Not Allowed",
    );
    response
        .headers_mut()
        .insert(ALLOW, HeaderValue::from_static("POST"));
    response
}
