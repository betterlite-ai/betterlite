use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse as _;
use axum::response::Response;
use betterlite_core::api::claude_gateway_policy::{
    ClaudeGatewayPolicyError, ensure_gateway_enabled,
};
use betterlite_core::api::claude_gateway_settings::{
    ClaudeGatewaySettingsInput, ClaudeGatewaySettingsResult,
};
use serde::Serialize;

use super::ClaudeGatewaySettingsState;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};

#[derive(Serialize)]
struct DisabledBody {
    detail: &'static str,
}

pub(super) async fn managed_settings(
    State(state): State<Arc<ClaudeGatewaySettingsState>>,
    headers: HeaderMap,
) -> Response {
    let policy = match ensure_gateway_enabled(&state.policy) {
        Ok(policy) => policy,
        Err(error) => return disabled_response(&error),
    };
    let if_none_match = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    let result = ClaudeGatewaySettingsInput {
        managed_settings: policy.managed_settings,
        if_none_match,
    }
    .run();
    settings_response(result)
}

pub(super) async fn otlp_metrics(
    State(state): State<Arc<ClaudeGatewaySettingsState>>,
    request: Request,
) -> Response {
    accept_otlp(state.as_ref(), request).await
}

pub(super) async fn otlp_logs(
    State(state): State<Arc<ClaudeGatewaySettingsState>>,
    request: Request,
) -> Response {
    accept_otlp(state.as_ref(), request).await
}

pub(super) async fn otlp_traces(
    State(state): State<Arc<ClaudeGatewaySettingsState>>,
    request: Request,
) -> Response {
    accept_otlp(state.as_ref(), request).await
}

// _skip_otlp_body_parsing never parses the payload, so any bytes are accepted up to the route's bound
async fn accept_otlp(state: &ClaudeGatewaySettingsState, request: Request) -> Response {
    if let Err(error) = ensure_gateway_enabled(&state.policy) {
        return disabled_response(&error);
    }
    let limit = state.limits.max_json_bytes;
    match read_body(request.into_body(), limit).await {
        Ok(_payload) => StatusCode::OK.into_response(),
        Err(BufferError::TooLarge { observed }) => body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_error)) => unreadable_body_response(),
    }
}

fn settings_response(result: ClaudeGatewaySettingsResult) -> Response {
    match result {
        ClaudeGatewaySettingsResult::NotConfigured => StatusCode::NOT_FOUND.into_response(),
        ClaudeGatewaySettingsResult::NotModified { etag } => {
            etag_response(StatusCode::NOT_MODIFIED, &etag, None)
        }
        ClaudeGatewaySettingsResult::Configured { body, etag } => {
            etag_response(StatusCode::OK, &etag, Some(body))
        }
    }
}

fn etag_response(status: StatusCode, etag: &str, body: Option<String>) -> Response {
    let Ok(value) = HeaderValue::from_str(etag) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = match body {
        Some(text) => ([(CONTENT_TYPE, "application/json")], text).into_response(),
        None => StatusCode::OK.into_response(),
    };
    *response.status_mut() = status;
    response.headers_mut().insert(ETAG, value);
    response
}

fn disabled_response(error: &ClaudeGatewayPolicyError) -> Response {
    let ClaudeGatewayPolicyError::Disabled {
        status_code,
        detail,
    } = error;
    let status = StatusCode::from_u16(*status_code).unwrap_or(StatusCode::NOT_FOUND);
    (status, Json(DisabledBody { detail: *detail })).into_response()
}
