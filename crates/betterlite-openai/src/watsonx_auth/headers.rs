use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use super::credentials::param_set;
use super::error::WatsonxError;
use super::types::WatsonxParams;

// remove is false for a param another step still reads, and true for one this step consumes
pub(super) fn secret_from_params(
    params: &mut WatsonxParams,
    key: &'static str,
    remove: bool,
    environment_secret: Option<&SecretString>,
) -> Result<Option<SecretString>, WatsonxError> {
    let value = if remove {
        params.remove(key)
    } else {
        params.get(key).cloned()
    };
    if !param_set(value.as_ref()) {
        return Ok(environment_secret
            .filter(|candidate| !candidate.expose_secret().is_empty())
            .cloned());
    }
    match value {
        Some(Value::String(text)) => Ok(Some(SecretString::from(text))),
        None
        | Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_),
        ) => Err(WatsonxError::InvalidField { field: key }),
    }
}
