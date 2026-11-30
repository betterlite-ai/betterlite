use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_error::envelope::project_provider_headers;
use betterlite_models::decisions::Json as ParamJson;
use betterlite_redact::structured::mask_credentials_in_payload;
use indexmap::IndexMap;
use serde::Serialize;

use super::{BedrockRouter, CountTokensBackend, CountTokensFailure};
use crate::passthrough_route_helpers::models::RouterModels;

const MODEL_REQUIRED: &str = "Model is required in request body";

// handle_bedrock_count_tokens: the model check, the router's first deployment, then the count backend
pub async fn handle_bedrock_count_tokens(
    auth: &UserAPIKeyAuth,
    body: &JsonObject,
    router: Option<&dyn BedrockRouter>,
    backend: &dyn CountTokensBackend,
) -> Response {
    let Some(model) = requested_model(body) else {
        return detail_response(400_u16, String::from(MODEL_REQUIRED));
    };
    let Ok(key) = serde_json::to_value(auth) else {
        return processing_failure("user_api_key_dict could not be serialized");
    };
    let mut params = IndexMap::new();
    params.insert(String::from("user_api_key_dict"), key);
    let mut resolved_model = model.to_owned();
    if let Some(hop) = router {
        let param_source: &dyn RouterModels = hop;
        let deployments = match param_source.group_deployments(model) {
            Ok(deployments) => deployments,
            Err(error) => return processing_failure(&error.to_string()),
        };
        if let Some(deployment) = deployments.first() {
            apply_deployment(&mut params, &mut resolved_model, &deployment.litellm_params);
        }
    }
    log_params(&params, &resolved_model);
    match backend
        .handle_count_tokens_request(body, &params, &resolved_model)
        .await
    {
        Ok(result) => Json(result).into_response(),
        Err(failure) => count_failure(failure),
    }
}

// BedrockError keeps its status and projected headers; every other failure becomes the 500 wrapper.
fn count_failure(failure: CountTokensFailure) -> Response {
    match failure {
        CountTokensFailure::Bedrock {
            status,
            message,
            response_headers,
        } => {
            tracing::error!("BedrockError in handle_bedrock_count_tokens: {message}");
            bedrock_failure(status, &message, response_headers.as_ref())
        }
        CountTokensFailure::Other(message) => processing_failure(&message),
    }
}

// _optional_str then `if not model`: only a JSON string with at least one character names a model
fn requested_model(body: &JsonObject) -> Option<&str> {
    body.get("model")
        .and_then(JsonValue::as_str)
        .filter(|model| !model.is_empty())
}

// the first deployment's litellm_params: model resolves the request, every other entry joins the params
fn apply_deployment(
    params: &mut IndexMap<String, JsonValue>,
    resolved_model: &mut String,
    deployment_params: &IndexMap<String, ParamJson>,
) {
    if let Some(ParamJson::Text(model)) = deployment_params.get("model") {
        model.clone_into(resolved_model);
    }
    for (key, value) in deployment_params {
        if key != "user_api_key_dict" {
            params.insert(key.clone(), param_value(value));
        }
    }
}

fn param_value(value: &ParamJson) -> JsonValue {
    match value {
        ParamJson::Null => JsonValue::Null,
        ParamJson::Bool(flag) => JsonValue::Bool(*flag),
        ParamJson::Number(number) => JsonValue::Number(number.clone()),
        ParamJson::Text(text) => JsonValue::String(text.clone()),
        ParamJson::List(items) => JsonValue::Array(items.iter().map(param_value).collect()),
        ParamJson::Object(entries) => JsonValue::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), param_value(item)))
                .collect(),
        ),
    }
}

fn log_params(params: &IndexMap<String, JsonValue>, resolved_model: &str) {
    let redacted =
        mask_credentials_in_payload(&JsonValue::Object(params.clone().into_iter().collect()));
    tracing::debug!("Count tokens litellm_params: {redacted}");
    tracing::debug!("Resolved model: {resolved_model}");
}

fn processing_failure(message: &str) -> Response {
    tracing::error!("Error in handle_bedrock_count_tokens: {message}");
    detail_response(500_u16, format!("CountTokens processing error: {message}"))
}

fn bedrock_failure(
    status: u16,
    message: &str,
    response_headers: Option<&BTreeMap<String, String>>,
) -> Response {
    let mut response = detail_response(status, message.to_owned());
    let Some(headers) = response_headers.filter(|headers| !headers.is_empty()) else {
        return response;
    };
    for (name, text) in project_provider_headers(headers) {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::from_str(&text),
        ) {
            response.headers_mut().insert(header_name, header_value);
        }
    }
    response
}

pub(super) fn detail_response(status: u16, message: String) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(DetailBody {
            detail: DetailMessage { error: message },
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct DetailMessage {
    error: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailMessage,
}
