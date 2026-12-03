use super::super::GateFailure;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_db::database_availability::{chain::Chain, message::database_unavailable_message};
use betterlite_error::proxy_exception::ProxyException;

#[derive(Debug, thiserror::Error)]
pub enum GateRejection {
    #[error(transparent)]
    Auth(Box<AuthFailure>),
    #[error(transparent)]
    Body(RequestBodyError),
}

#[must_use]
pub fn map_proxy_failure(exception: ProxyException) -> GateFailure<GateRejection> {
    GateFailure::Rejected(GateRejection::Auth(Box::new(AuthFailure::Proxy {
        exception,
        invalid_virtual_key: false,
    })))
}
#[must_use]
pub fn map_common_failure(error: CentralChecksError) -> GateFailure<GateRejection> {
    match error {
        CentralChecksError::Proxy(exception) => map_proxy_failure(*exception),
        CentralChecksError::Failure(failure) => match *failure {
            rejected @ (AuthFailure::Http { .. }
            | AuthFailure::Proxy { .. }
            | AuthFailure::ModelAccessDenied { .. }) => {
                GateFailure::Rejected(GateRejection::Auth(Box::new(rejected)))
            }
            AuthFailure::BudgetExceeded {
                message,
                status_code,
                ..
            } => GateFailure::BudgetExceeded {
                status: status_code.unwrap_or(429),
                message,
            },
            AuthFailure::Database(fault) => {
                let chain = Chain::from_error(&fault);
                if chain.find_outage().is_some() {
                    GateFailure::DatabaseUnavailable {
                        message: database_unavailable_message(&chain),
                    }
                } else {
                    GateFailure::Unclassified
                }
            }
            AuthFailure::Other { .. } => GateFailure::Unclassified,
        },
    }
}
