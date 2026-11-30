mod deployment_pick;
pub mod listing;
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
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_error::proxy_exception::{ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sso_login_entry::response as sso_response;
use crate::state::ServerState;

// LiteLLM's TokenCountRequest from proxy/_types.py; the message dicts stay as sent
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
    pub system: Option<Json>,
}

// LiteLLM's TokenCountResponse from types/utils.py; the optional fields serialize as nulls
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenCountResponse {
    pub total_tokens: i64,
    pub request_model: String,
    pub model_used: String,
    pub tokenizer_type: String,
    pub original_response: Option<Json>,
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
    Proxy(#[from] ProxyException),
    // an exception LiteLLM does not catch, answered as Starlette's bare 500
    #[error("{message}")]
    Internal { message: String },
}

impl UtilityRouteError {
    #[must_use]
    pub fn detail(status: StatusCode, message: String) -> Self {
        Self::Detail { status, message }
    }

    #[must_use]
    pub fn nested(status: StatusCode, message: String) -> Self {
        Self::Nested { status, message }
    }

    #[must_use]
    pub fn internal(message: String) -> Self {
        Self::Internal { message }
    }

    // the ProxyException proxy_server raises for a token counting failure, with its type, param and code
    #[must_use]
    pub fn count_error(error_type: &str, status: u16, message: String) -> Self {
        Self::Proxy(ProxyException::new(ProxyExceptionInit {
            message,
            error_type: error_type.to_owned(),
            param: Some(String::from("model")),
            code: status.to_string(),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    }
}

fn none_placeholder(status: StatusCode, message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: String::from("None"),
        param: Some(String::from("None")),
        code: status.as_u16().to_string(),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// the ProxyException B10197's adapter hands on; an HTTPException takes the shape
// proxy_server's run_thread gives it, with the status as the code and LiteLLM's "None" placeholders
#[must_use]
pub fn proxy_exception(error: &UtilityRouteError) -> ProxyException {
    match error {
        UtilityRouteError::Detail { status, message }
        | UtilityRouteError::Nested { status, message } => none_placeholder(*status, message),
        UtilityRouteError::Proxy(exception) => exception.clone(),
        UtilityRouteError::Internal { message } => {
            none_placeholder(StatusCode::INTERNAL_SERVER_ERROR, message)
        }
    }
}

// the HTTP answer each route's exception produces
#[must_use]
pub fn error_response(error: UtilityRouteError) -> Response {
    match &error {
        UtilityRouteError::Detail { status, message } => sso_response::detail(*status, message),
        UtilityRouteError::Nested { status, message } => nested_detail(*status, message),
        UtilityRouteError::Proxy(_) => sso_response::proxy_exception(&proxy_exception(&error)),
        UtilityRouteError::Internal { message } => {
            tracing::error!(error = %message, "the utils request failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}

#[derive(Serialize)]
struct NestedErrorBody<'body> {
    error: &'body str,
}

#[derive(Serialize)]
struct NestedDetailBody<'body> {
    detail: NestedErrorBody<'body>,
}

fn nested_detail(status: StatusCode, message: &str) -> Response {
    let body = NestedDetailBody {
        detail: NestedErrorBody { error: message },
    };
    let mut response = Json(body).into_response();
    *response.status_mut() = status;
    response
}

#[must_use]
pub fn routes() -> Router {
    Router::new()
        .route("/utils/token_counter", post(token_counter_route))
        .route(
            "/utils/supported_openai_params",
            get(supported_openai_params_route),
        )
        .route("/utils/model_info", get(model_info_route))
        .route("/utils/transform_request", post(transform_request_route))
}

#[derive(Deserialize)]
struct TokenCounterQuery {
    #[serde(default)]
    call_endpoint: Option<String>,
}

// FastAPI's bool conversion accepts any case and the numbers 0 and 1
fn call_endpoint_flag(value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes" | "t" | "y"
        )
    })
}

async fn token_counter_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<TokenCounterQuery>,
    Json(body): Json<TokenCountRequest>,
) -> Response {
    let call_endpoint = call_endpoint_flag(query.call_endpoint.as_deref());
    match token_counter(&state, &body, call_endpoint).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}

// LiteLLM's proxy_server.token_counter handler body, which B10197's adapter also calls
pub async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    token_count::token_counter(state, request, call_endpoint).await
}

#[derive(Deserialize)]
struct SupportedParamsQuery {
    model: String,
}

#[derive(Serialize)]
struct SupportedParamsBody {
    supported_openai_params: Option<Vec<String>>,
}

async fn supported_openai_params_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SupportedParamsQuery>,
) -> Response {
    match supported_params::lookup(&state, &query.model) {
        Ok(params) => Json(SupportedParamsBody {
            supported_openai_params: params,
        })
        .into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
struct ModelInfoQuery {
    model: String,
    #[serde(default)]
    custom_llm_provider: Option<String>,
}

async fn model_info_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ModelInfoQuery>,
) -> Response {
    match model_info::lookup(&state, &query.model, query.custom_llm_provider.as_deref()).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}

async fn transform_request_route(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<transform::TransformRequestBody>,
) -> Response {
    match transform::transform_request(&state, &body).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}
