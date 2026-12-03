use std::time::Duration;

use axum::http::StatusCode;
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_core::api::request_intake::handoff::{
    FAILURE_CALLBACK_KEY, SUCCESS_CALLBACK_KEY, TRUSTED_CALLBACK_VARS_FIELD,
};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::IntakeFailure;

const CLIENT_MOCK_KEYS: [&str; 2] = ["mock_response", "mock_tool_calls"];
const PROVIDER_FACING_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];
pub(crate) fn replay(
    result: &RequestIntakeResult,
    original: &ChatRequest,
) -> Result<ChatRequest, IntakeFailure> {
    let mut request = original.clone();
    request.model = replay_text(result.data.get("model"), original.model.as_deref());
    request.user = replay_text(result.data.get("user"), original.user.as_deref());
    request.passthrough = replay_passthrough(result, original)?;
    Ok(request)
}

fn replay_text(value: Option<&Json>, original: Option<&str>) -> Option<String> {
    match value {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null) | None => None,
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            original.map(str::to_owned)
        }
    }
}

fn replay_passthrough(
    result: &RequestIntakeResult,
    original: &ChatRequest,
) -> Result<IndexMap<String, serde_json::Value>, IntakeFailure> {
    let mut passthrough = original.passthrough.clone();
    let callback_vars = result.data.get(TRUSTED_CALLBACK_VARS_FIELD);
    passthrough.retain(|name, _| {
        let is_callback_secret = matches!(
            callback_vars,
            Some(Json::Object(variables)) if variables.contains_key(name)
        );
        result.data.contains_key(name)
            && (!UNTRUSTED_ROOT_CONTROL_FIELDS.contains(&name.as_str())
                && name != SUCCESS_CALLBACK_KEY
                && name != FAILURE_CALLBACK_KEY
                && !is_callback_secret
                || CLIENT_MOCK_KEYS.contains(&name.as_str())
                || name == "litellm_disabled_callbacks")
    });
    for (name, value) in &mut passthrough {
        if let Some(data_value) = result.data.get(name) {
            *value = provider_value(data_value)?;
        }
    }
    for key in PROVIDER_FACING_KEYS {
        if let Some(value) = result.data.get(key) {
            passthrough.insert(key.to_owned(), provider_value(value)?);
        }
    }
    // a body-level mock control only survives when the authenticated key allows client mocks
    for key in CLIENT_MOCK_KEYS {
        if !result.data.contains_key(key) {
            passthrough.shift_remove(key);
        }
    }
    Ok(passthrough)
}

fn provider_value(value: &Json) -> Result<serde_json::Value, IntakeFailure> {
    serde_json::to_value(value).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })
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
