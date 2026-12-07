use betterlite_config::sections::settings::JsonValue;

use super::error::ResetError;
use super::value::ResetTarget;
use crate::proxy_request_contracts::key::ResetSpendRequest;

// FastAPI validates ResetSpendRequest before the handler, so a bad contract is a 422.
pub fn reset_spend_target(value: &JsonValue) -> Result<ResetTarget, ResetError> {
    ResetSpendRequest::from_value(value)
        .map(|request| ResetTarget::Number(request.reset_to.0))
        .map_err(|error| ResetError::RequestValidation {
            message: error.to_string(),
        })
}
