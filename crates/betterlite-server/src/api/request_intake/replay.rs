use std::time::Duration;

use axum::http::StatusCode;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use secrecy::SecretString;

use super::IntakeFailure;

const CLIENT_MOCK_KEYS: [&str; 2] = ["mock_response", "mock_tool_calls"];
const PROVIDER_FACING_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];
pub(crate) fn replay(
    result: &RequestIntakeResult,
    original: &ChatRequest,
) -> Result<ChatRequest, IntakeFailure> {
    let mut request = original.clone();
    request.model = match result.data.get("model") {
        Some(Json::Text(model)) => Some(model.clone()),
        Some(Json::Null) | None => None,
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            original.model.clone()
        }
    };
    request
        .passthrough
        .retain(|name, _| result.data.contains_key(name));
    for key in PROVIDER_FACING_KEYS {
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
