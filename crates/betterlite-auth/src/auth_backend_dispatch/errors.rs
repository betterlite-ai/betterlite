use std::collections::BTreeMap;

use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_errors::conversion::AuthFailure;

use super::ports::AuthError;

const INTERNAL_SERVER_ERROR: &str = "internal_server_error";

// A port the configuration needs but nothing installed is a named server error, never a silent success.
#[must_use]
pub fn missing(message: &str) -> Box<AuthFailure> {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: INTERNAL_SERVER_ERROR.to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    Box::new(AuthFailure::Proxy {
        exception,
        invalid_virtual_key: false,
    })
}

// A JWT auth failure is returned exactly as its implementation raised it; B8646's identity failure
// keeps its own status too: policy_unavailable is 503 and the rest carry 403.
#[must_use]
pub fn denied(error: AuthError) -> Box<AuthFailure> {
    match error {
        AuthError::Failure(failure) => failure,
        AuthError::Identity(error) => Box::new(AuthFailure::Http {
            detail: error.message,
            param: None,
            status_code: error.status,
            invalid_virtual_key: false,
        }),
    }
}
