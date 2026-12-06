use betterlite_config::sections::settings::JsonValue;

use super::error::ResetError;
use super::value::ResetTarget;
use crate::proxy_request_contracts::key::ResetSpendRequest;

// FastAPI validates ResetSpendRequest before the handler runs, so a contract failure is a 422
// that never reaches the reset's ordered checks.
pub fn reset_spend_target(value: &JsonValue) -> Result<ResetTarget, ResetError> {
    ResetSpendRequest::from_value(value)
        .map(|request| ResetTarget::from_amount(request.reset_to))
        .map_err(|error| ResetError::RequestValidation {
            message: error.to_string(),
        })
}
