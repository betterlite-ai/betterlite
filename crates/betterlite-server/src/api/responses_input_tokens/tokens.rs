use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::responses_input_tokens::error::InputTokensError;
use betterlite_core::api::responses_input_tokens::project;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;

use super::body::json_body;
use super::ports::{Authentication, ResponsesInputTokensState};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough_route_helpers::body::read_failure;
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::utility_routes::{TokenCountRequest, error_response};

#[derive(Serialize)]
struct TokenCountReply {
    object: &'static str,
    input_tokens: i64,
}

// responses_input_tokens: the input is converted to chat messages, counted, and never sent to a provider
pub(super) async fn responses_input_tokens(
    State(state): State<Arc<ResponsesInputTokensState>>,
    caller: Option<Extension<AuthContext>>,
    mut request: Request,
) -> Response {
    if state.authentication == Authentication::Required && caller.is_none() {
        return missing_key_response();
    }
    let body = match json_body(&state, &mut request).await {
        Ok(body) => body,
        Err(error) => return read_failure(&error),
    };
    let Some(store) = state.cache.as_deref() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let source_key = caller
        .as_ref()
        .and_then(|Extension(context)| context.principal.source_key.0.as_ref());
    let auth = default_management_auth(source_key).ok();
    let tool_calls = caller_tool_calls(
        store,
        state.authentication == Authentication::Required,
        auth.as_ref(),
    );
    let call = match project(&body, state.limits, tool_calls.as_ref()) {
        Ok(call) => call,
        Err(error) => return validation_failure(&error),
    };
    let token_request = TokenCountRequest {
        model: call.model,
        prompt: None,
        messages: Some(call.messages),
        contents: None,
        tools: call.tools,
        system: None,
    };
    match state.counter.count(&token_request, true).await {
        Ok(answer) => Json(TokenCountReply {
            object: "response.input_tokens",
            input_tokens: answer.total_tokens,
        })
        .into_response(),
        Err(error) => error_response(error),
    }
}

// the literal 400 envelope the three guards and every caught conversion failure share
fn validation_failure(error: &InputTokensError) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text("invalid_request_error".to_owned()),
            param: error
                .param()
                .map_or(WireField::Null, |name| WireField::Text(name.to_owned())),
            code: error
                .code()
                .map_or(WireField::Null, |code| WireField::Text(code.to_owned())),
        },
    };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}
