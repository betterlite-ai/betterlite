use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::api::anthropic_messages_routes::key::MessagesKey;
use betterlite_server::api::responses_input_tokens::ports::{
    CompactCall, CompactProcessing, InputTokensCounter,
};
use betterlite_server::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server::utility_routes::{TokenCountRequest, TokenCountResponse, UtilityRouteError};
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use serde_json::{Value, json};

use super::logging::logging_state;

// the pre-call step passes the route's data through untouched, so the processor reads the request body alone
pub(crate) struct FakePreCall;

#[async_trait]
impl PreCall<MessagesKey> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let logging = logging_state().map_err(|error| PreCallError {
            failure: PreCallFailure::Http {
                status: 500_u16,
                detail: Value::String(error.to_string()),
            },
            data: input.data.clone(),
        })?;
        Ok(PreCallOutput {
            data: input.data,
            logging,
        })
    }
}

pub(crate) struct FakeCompact {
    reply: Value,
    failure: bool,
    calls: Mutex<Vec<Value>>,
    handled: AtomicU32,
}

impl FakeCompact {
    pub(crate) fn new(reply: Value, failure: bool) -> Self {
        Self {
            reply,
            failure,
            calls: Mutex::new(Vec::new()),
            handled: AtomicU32::new(0),
        }
    }

    pub(crate) fn recorded(&self) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn handled(&self) -> u32 {
        self.handled.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl CompactProcessing for FakeCompact {
    async fn process(&self, call: CompactCall<'_>) -> Result<Response, PreCallFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({
                "data": call.data,
                "route_type": <&str>::from(call.route_type),
                "model": call.model,
            }));
        if self.failure {
            return Err(PreCallFailure::Http {
                status: 503_u16,
                detail: Value::Null,
            });
        }
        Ok((StatusCode::OK, Json(self.reply.clone())).into_response())
    }

    async fn handle_exception(
        &self,
        _failure: PreCallFailure,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
    ) -> Response {
        self.handled.fetch_add(1, Ordering::Relaxed);
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": "handled by the exception port",
                    "type": "internal_server_error",
                    "param": null,
                    "code": "502",
                },
            })),
        )
            .into_response()
    }
}

pub(crate) struct FakeCounter {
    total_tokens: i64,
    calls: Mutex<Vec<Value>>,
}

impl FakeCounter {
    pub(crate) const fn new(total_tokens: i64) -> Self {
        Self {
            total_tokens,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn recorded(&self) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl InputTokensCounter for FakeCounter {
    async fn count(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<TokenCountResponse, UtilityRouteError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({
                "request": {
                    "model": request.model,
                    "prompt": request.prompt,
                    "messages": request.messages,
                    "contents": request.contents,
                    "tools": request.tools,
                    "system": request.system,
                },
                "call_endpoint": call_endpoint,
            }));
        Ok(TokenCountResponse {
            total_tokens: self.total_tokens,
            request_model: request.model.clone(),
            model_used: request.model.clone(),
            tokenizer_type: "openai".to_owned(),
            original_response: None,
            error: false,
            error_message: None,
            status_code: Some(200_u16),
        })
    }
}
