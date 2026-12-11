use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_oracle_helper_api::error::HelperError;

// The status dispatch.py carries from an exception: HTTPException and BudgetExceededError keep
// their status_code, while a ProxyException reaches the helper as this value instead.
pub(super) fn envelope(failure: &AuthFailure) -> Box<HelperError> {
    let status = match failure {
        AuthFailure::Http { status_code, .. }
        | AuthFailure::ModelAccessDenied { status_code, .. } => Some(*status_code),
        AuthFailure::BudgetExceeded { status_code, .. } => *status_code,
        AuthFailure::Proxy { .. } | AuthFailure::Database(_) | AuthFailure::Other { .. } => None,
    };
    Box::new(HelperError {
        class: "AuthenticationError".to_owned(),
        status,
        error_type: None,
        param: None,
        code: None,
        message: failure.to_string(),
    })
}

pub(super) fn helper_failure(class: &str, message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
