use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::{
    ClaudeGatewayPolicyError, ensure_gateway_enabled,
};
use betterlite_core::api::messages_token_route::{
    DetailBody, ErrorDetail, MessagesTokenRouteError, MessagesTokenRouteResult, project,
    proxy_exception_detail,
};
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use super::MessagesTokenRouteState;
use super::body::request_json_body;
use crate::passthrough_route_helpers::body::read_failure;
use crate::sso_login_entry::response as sso_response;
use crate::utility_routes::{TokenCountRequest, UtilityRouteError, error_response, token_counter};

#[derive(Serialize)]
struct EventLoggingAck {
    status: &'static str,
}

pub(super) async fn count_tokens(
    State(state): State<Arc<MessagesTokenRouteState>>,
    mut request: Request,
) -> Response {
    count(&state, &mut request).await
}

// the gateway alias answers its enable guard before the handler reads the body
pub(super) async fn gateway_count_tokens(
    State(state): State<Arc<MessagesTokenRouteState>>,
    mut request: Request,
) -> Response {
    match ensure_gateway_enabled(&state.gateway) {
        Ok(_result) => count(&state, &mut request).await,
        Err(ClaudeGatewayPolicyError::Disabled {
            status_code,
            detail,
        }) => {
            let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::NOT_FOUND);
            sso_response::detail(status, detail)
        }
    }
}

// the body is never read and the answer is always {"status": "ok"}
pub(super) async fn event_logging_batch() -> Response {
    Json(EventLoggingAck { status: "ok" }).into_response()
}

async fn count(state: &MessagesTokenRouteState, request: &mut Request) -> Response {
    let call_id = client_call_id(request);
    let decoded = match request_json_body(state, request).await {
        Ok(decoded) => decoded,
        Err(error) => return read_failure(&error),
    };
    let fields = match typed_body(decoded) {
        Ok(fields) => fields,
        Err(error) => {
            tracing::error!(
                call_id = call_id.as_deref().unwrap_or("-"),
                error = %error,
                "the messages token request body could not be typed"
            );
            return internal_failure(&error.to_string());
        }
    };
    let call = match project(fields, call_id).and_then(|input| input.required()) {
        Ok(call) => call,
        Err(error) => return bad_request(&error),
    };
    let token_request = TokenCountRequest {
        model: call.model,
        prompt: None,
        messages: Some(call.messages),
        contents: None,
        tools: call.tools,
        system: call.system,
    };
    match token_counter(&state.server, &token_request, true).await {
        Ok(answer) => Json(MessagesTokenRouteResult {
            input_tokens: answer.total_tokens,
        })
        .into_response(),
        Err(error) => count_failure(error, call.call_id.as_deref(), state.limits),
    }
}

// B1100's map in the body's key order and the typed values project reads; every JSON value has a Json shape
fn typed_body(body: RequestBody) -> Result<JsonObject, serde_json::Error> {
    let mut fields = JsonObject::with_capacity(body.len());
    for (name, value) in body {
        fields.insert(name, serde_json::from_value(value)?);
    }
    Ok(fields)
}

pub(super) fn client_call_id(request: &Request) -> Option<String> {
    request
        .headers()
        .get("x-litellm-call-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn bad_request(error: &MessagesTokenRouteError) -> Response {
    let detail = ErrorDetail {
        error: error.to_string(),
    };
    (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
}

// the count endpoint re-raises HTTPException, catches ProxyException, and answers any other exception with a 500
fn count_failure(error: UtilityRouteError, call_id: Option<&str>, limits: ApiLimits) -> Response {
    match error {
        raised @ (UtilityRouteError::Detail { .. } | UtilityRouteError::Nested { .. }) => {
            error_response(raised)
        }
        UtilityRouteError::Proxy(exception) => proxy_failure(&exception, limits),
        UtilityRouteError::Internal { message } => {
            tracing::error!(
                call_id = call_id.unwrap_or("-"),
                error = %message,
                "the messages token count failed"
            );
            internal_failure(&message)
        }
    }
}

// `int(e.code) if e.code and e.code.isdigit() else 500`, then the Anthropic error mapping of e.message
pub(super) fn proxy_failure(exception: &ProxyException, limits: ApiLimits) -> Response {
    let code = exception.code.parse::<u16>().unwrap_or(500);
    match proxy_exception_detail(code, &exception.message, limits) {
        Ok(detail) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(DetailBody { detail })).into_response()
        }
        Err(error) => internal_failure(&error.to_string()),
    }
}

// the uncaught-exception branch: HTTPException(500, {"error": f"Internal server error: {e}"})
fn internal_failure(message: &str) -> Response {
    let detail = ErrorDetail {
        error: format!("Internal server error: {message}"),
    };
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(DetailBody { detail }),
    )
        .into_response()
}
