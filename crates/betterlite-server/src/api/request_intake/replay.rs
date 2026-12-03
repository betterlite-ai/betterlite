use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use secrecy::SecretString;

use super::IntakeFailure;

const CLIENT_MOCK_KEYS: [&str; 2] = ["mock_response", "mock_tool_calls"];
const PROVIDER_FACING_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];
const INTAKE_UNSUPPORTED_CHAT_KEYS: [&str; 6] = [
    "api_version",
    "api_key",
    "extra_headers",
    "timeout",
    "stream_timeout",
    "num_retries",
];

pub(crate) fn replay(
    result: &RequestIntakeResult,
    original: &ChatRequest,
) -> Result<ChatRequest, IntakeFailure> {
    let mut body = result.data.clone();
    for key in INTAKE_UNSUPPORTED_CHAT_KEYS {
        body.shift_remove(key);
    }
    let encoded = Bytes::from(serde_json::to_vec(&body).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?);
    let mut request = ChatRequest::parse(&encoded).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    for key in ["api_version", "extra_headers"] {
        if let Some(value) = result.data.get(key) {
            let provider_value = serde_json::to_value(value).map_err(|error| {
                IntakeFailure::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_server_error",
                    &error,
                )
            })?;
            request.passthrough.insert(key.to_owned(), provider_value);
        }
    }
    // the client's own unmodelled parameters stay; intake-added call controls do not become body fields
    request.passthrough.retain(|name, _| {
        original.passthrough.contains_key(name) || PROVIDER_FACING_KEYS.contains(&name.as_str())
    });
    // a body-level mock control only survives when the authenticated key allows client mocks
    if !result.data.contains_key(CLIENT_MOCK_KEYS[0]) {
        request.passthrough.shift_remove(CLIENT_MOCK_KEYS[0]);
    }
    if !result.data.contains_key(CLIENT_MOCK_KEYS[1]) {
        request.passthrough.shift_remove(CLIENT_MOCK_KEYS[1]);
    }
    Ok(request)
}

// the lifted x-api-key replaces the configured credential, and header timeouts replace the deployment's
pub(crate) fn apply_edge_overrides(
    mut deployment: ChatDeployment,
    result: &RequestIntakeResult,
) -> ChatDeployment {
    if let Some(Json::Text(key)) = result.data.get("api_key") {
        deployment.api_key = Some(SecretString::from(key.clone()));
        deployment.authorization = None;
    }
    if let Some(organization) = &result.backend.organization {
        deployment.organization = Some(organization.clone());
    }
    let Some(seconds) = result.backend.timeout else {
        return deployment;
    };
    let Ok(timeout) = Duration::try_from_secs_f64(seconds) else {
        return deployment;
    };
    deployment.timeout = timeout;
    deployment.timeout_seconds = seconds;
    deployment
}
