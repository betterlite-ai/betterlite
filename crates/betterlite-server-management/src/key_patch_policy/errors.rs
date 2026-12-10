use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;

use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_regenerate::error::http_error;

#[must_use]
pub fn http_text(status: u16, message: String) -> CaughtFailure {
    CaughtFailure::Http {
        status,
        detail: DetailValue::Text(message),
    }
}

// the two admin-only guards answer 403 with the {"error": ...} body B745's message carries.
#[must_use]
pub fn limit_inputs_failure(error: &AuthLimitInputsError) -> CaughtFailure {
    match error {
        AuthLimitInputsError::EstimateAdminOnly { .. }
        | AuthLimitInputsError::BatchLimitAdminOnly { .. } => http_error(403, error.to_string()),
        AuthLimitInputsError::LimitOverflow { .. } => http_error(500, error.to_string()),
    }
}
