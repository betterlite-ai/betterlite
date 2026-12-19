use betterlite_error::proxy_exception::ProxyException;

use crate::auth_errors::conversion::AuthFailure;

// What leaves the centralized checks: a mapped auth failure B757 renders, or a dependency's own ProxyException kept as is.
#[derive(Debug, thiserror::Error)]
pub enum CentralChecksError {
    #[error(transparent)]
    Failure(Box<AuthFailure>),
    #[error(transparent)]
    Proxy(Box<ProxyException>),
}

impl From<AuthFailure> for CentralChecksError {
    fn from(failure: AuthFailure) -> Self {
        Self::Failure(Box::new(failure))
    }
}

impl CentralChecksError {
    // the ordinary exception B757 answers with its 401 auth_error and the "Authentication Error, " prefix
    #[must_use]
    pub fn other(message: String) -> Self {
        Self::Failure(Box::new(AuthFailure::Other {
            message,
            param: None,
        }))
    }

    // an HTTPException keeps its status and detail; every other lookup failure is an ordinary auth error
    #[must_use]
    pub fn http(detail: String, status_code: u16) -> Self {
        Self::Failure(Box::new(AuthFailure::Http {
            detail,
            param: None,
            status_code,
            invalid_virtual_key: false,
        }))
    }
}
