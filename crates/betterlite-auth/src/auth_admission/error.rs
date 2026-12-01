use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_errors::handler::HandlerError;
use crate::auth_request_models::catalog::CatalogError;
use crate::central_auth_checks::error::CentralChecksError;

pub const MANAGED_ROUTE_DENIED: &str =
    "Agent identities can only access inference and agent discovery routes";
pub const MANAGED_ROUTE_DENIED_STATUS: u16 = 403;

// What leaves _authorize_authenticated_request: the pre-try failures keep their own type, a rejected
// protected block carries B757's own error, and the end-user fallback stays apart from that handler.
#[derive(Debug, Error)]
pub enum AdmissionFailure {
    #[error(transparent)]
    Route(Box<ProxyException>),
    #[error(transparent)]
    Model(Box<CatalogError>),
    #[error(transparent)]
    Handled(#[from] HandlerError),
    #[error(transparent)]
    EndUser(Box<CentralChecksError>),
}

// the HTTPException the managed route gate raises, and the one B8544's admission failures become
#[must_use]
pub fn http_failure(detail: String, status_code: u16) -> AuthFailure {
    AuthFailure::Http {
        detail,
        param: None,
        status_code,
        invalid_virtual_key: false,
    }
}

// a mapped failure reaches B757 as it is, and a dependency's ProxyException is preserved unchanged
#[must_use]
pub fn from_central(error: CentralChecksError) -> AuthFailure {
    match error {
        CentralChecksError::Failure(failure) => *failure,
        CentralChecksError::Proxy(exception) => AuthFailure::Proxy {
            exception: *exception,
            invalid_virtual_key: false,
        },
    }
}
