use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::ports::CompletionService;
use crate::guardrails::callback_caps::errors::ProxyException;

pub(super) const CALL_ID_FIELD: &str = "litellm_call_id";
pub(super) const CALL_ID_HEADER: &str = "x-litellm-call-id";

// LiteLLM raises this error, catches it on the way out, and answers the status and type that go with it
pub(super) fn model_not_found(model: &str) -> ProxyException {
    let error = ProxyModelNotFoundError::new("completion", model, false);
    with_status(error.detail.error, ProxyModelNotFoundError::STATUS.as_u16())
}

pub(super) fn bad_request(message: String) -> ProxyException {
    with_status(message, 400_u16)
}

pub(super) fn internal(message: String) -> ProxyException {
    with_status(message, 500_u16)
}

fn with_status(message: String, status: u16) -> ProxyException {
    ProxyException {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: status.to_string(),
        headers: BTreeMap::new(),
    }
}

// the handler's except block: post_call_failure_hook, the log line, and a ProxyException carrying the call id
pub(super) async fn rebuilt(
    service: &CompletionService,
    key: &UserAPIKeyAuth,
    call_id: &str,
    error: ProxyException,
    data: &JsonMap,
) -> ProxyException {
    service
        .runtime
        .post_call_failure_hook(key, &error, data)
        .await;
    tracing::warn!(message = %error.message, "the completion adapter call failed");
    with_call_id(error, call_id)
}

// getattr(e, "message", str(e)), openai_error_type(e, status), openai_error_param(e) and litellm_call_id_headers
fn with_call_id(error: ProxyException, call_id: &str) -> ProxyException {
    let status = error.code.parse::<u16>().unwrap_or(500_u16);
    let mapped = if error.error_type.is_empty() {
        openai_error_type_for(status).to_owned()
    } else {
        error.error_type
    };
    ProxyException {
        message: error.message,
        error_type: mapped,
        param: error.param,
        code: status.to_string(),
        headers: BTreeMap::from([(CALL_ID_HEADER.to_owned(), call_id.to_owned())]),
    }
}

pub(super) const fn openai_error_type_for(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        below_500 if below_500 < 500 => "invalid_request_error",
        _ => "internal_server_error",
    }
}

// whether a hidden param counts as set: LiteLLM's `or ""` keeps only truthy values
pub(super) fn response_cost(hidden: &JsonMap) -> Option<JsonValue> {
    let value = hidden.get("response_cost")?;
    let present = match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number.as_f64().is_some_and(|float| float != 0.0_f64),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(fields) => !fields.is_empty(),
    };
    present.then_some(value.clone())
}

// `hidden.get(name, None) or ""` over the declared string type
pub(super) fn hidden_text(hidden: &JsonMap, name: &str) -> Option<String> {
    hidden
        .get(name)
        .and_then(JsonValue::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
