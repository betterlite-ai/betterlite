use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_execution::result::mapped_failure;

pub fn convert<T, U>(value: &T) -> Result<U, ProxyHookError>
where
    T: Serialize,
    U: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| invalid(&error))
}

pub(super) fn invalid(error: &serde_json::Error) -> ProxyHookError {
    ProxyHookError::Http {
        status: 500,
        detail: error.to_string(),
    }
}

#[must_use]
pub fn proxy_error(failure: &GuardrailFailure) -> ProxyHookError {
    match mapped_failure(failure) {
        Ok(error) | Err(error) => error,
    }
}
