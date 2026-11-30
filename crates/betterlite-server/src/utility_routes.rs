pub mod listing;
mod local_content;
mod local_count;
mod metadata;
mod model_info;
mod provider_counter;
mod supported_params;
mod token_count;
mod transform;

#[path = "utility_routes/tests.rs"]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sso_login_entry::response as sso_response;
use crate::state::ServerState;

const PROMPT_OR_MESSAGES: &str = "prompt or messages or contents must be provided";

// LiteLLM's TokenCountRequest from proxy/_types.py; the message dicts stay as the caller sent them
#[derive(Debug, Clone, Deserialize)]
pub struct TokenCountRequest {
    pub model: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub messages: Option<Vec<JsonObject>>,
    #[serde(default)]
    pub contents: Option<Vec<JsonObject>>,
    #[serde(default)]
    pub tools: Option<Vec<JsonObject>>,
    #[serde(default)]
    pub system: Option<JsonValue>,
}

// LiteLLM's TokenCountResponse from types/utils.py; an absent optional field serializes as null
#[derive(Debug, Clone, Deserialize, PartialEq, Serialize)]
pub struct TokenCountResponse {
    pub total_tokens: i64,
    pub request_model: String,
    pub model_used: String,
    pub tokenizer_type: String,
    pub original_response: Option<JsonValue>,
    pub error: bool,
    pub error_message: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Error)]
pub enum UtilityRouteError {
    // HTTPException raised with a string detail, whose FastAPI body is {"detail": "..."}
    #[error("{message}")]
    Detail { status: StatusCode, message: String },
    // HTTPException raised with the {"error": ...} detail the utils routes use
    #[error("{message}")]
    Nested { status: StatusCode, message: String },
    #[error(transparent)]
    Proxy(ProxyException),
    // an exception LiteLLM leaves uncaught, answered as Starlette's bare 500
    #[error("{message}")]
    Internal { message: String },
}

impl UtilityRouteError {
    // the ProxyException proxy_server.token_counter raises for a counting failure, with type, param and code
    #[must_use]
    pub fn count_error(error_type: &str, status: u16, message: String) -> Self {
        Self::Proxy(ProxyException::new(ProxyExceptionInit {
            message,
            error_type: error_type.to_owned(),
            param: Some(String::from("model")),
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    }
}

// a provider crate's own failure: LiteLLM catches it nowhere, and Starlette logs the traceback it answers 500 with
fn internal(error: &dyn Display) -> UtilityRouteError {
    let message = error.to_string();
    tracing::error!(%message, "the utils request failed");
    UtilityRouteError::Internal { message }
}

// the HTTP answer an exception from a utils route or B10197's adapter produces
#[must_use]
pub fn error_response(error: UtilityRouteError) -> Response {
    match error {
        UtilityRouteError::Detail { status, message } => sso_response::detail(status, &message),
        UtilityRouteError::Nested { status, message } => nested_detail(status, &message),
        UtilityRouteError::Proxy(exception) => sso_response::proxy_exception(&exception),
        UtilityRouteError::Internal { .. } => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}

impl IntoResponse for UtilityRouteError {
    fn into_response(self) -> Response {
        error_response(self)
    }
}

// FastAPI's HTTPException(detail={"error": ...}) body, which the utils routes raise for a bad model
fn nested_detail(status: StatusCode, message: &str) -> Response {
    let detail = JsonValue::Object(IndexMap::from([(
        String::from("error"),
        JsonValue::Text(message.to_owned()),
    )]));
    let body = JsonValue::Object(IndexMap::from([(String::from("detail"), detail)]));
    let mut response = Json(body).into_response();
    *response.status_mut() = status;
    response
}

// the serde bridge from LiteLLM's JSON to the typed values its crates declare
fn decode<T, S>(value: &S) -> Result<T, UtilityRouteError>
where
    T: DeserializeOwned,
    S: Serialize + ?Sized,
{
    serde_json::from_value(serde_json::to_value(value).map_err(|error| internal(&error))?)
        .map_err(|error| internal(&error))
}

#[must_use]
pub fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route(
            "/utils/token_counter",
            post(token_count::token_counter_route),
        )
        .route(
            "/utils/supported_openai_params",
            get(supported_params::supported_openai_params_route),
        )
        .route("/utils/model_info", get(model_info::model_info_route))
        .route(
            "/utils/transform_request",
            post(transform::transform_request_route),
        )
}

// LiteLLM's proxy_server.token_counter, also called by B10197's Google countTokens adapter
pub async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    if request.prompt.is_none() && request.messages.is_none() && request.contents.is_none() {
        return Err(UtilityRouteError::Detail {
            status: StatusCode::BAD_REQUEST,
            message: String::from(PROMPT_OR_MESSAGES),
        });
    }
    token_count::token_counter(state, request, call_endpoint).await
}
