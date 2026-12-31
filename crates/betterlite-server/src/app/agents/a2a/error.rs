use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use thiserror::Error;

use crate::app::agents::a2a_backend_auth::error::BackendAuthError;
use crate::app::inference::completion_target::SetupError;
use crate::server::ServerError;
use crate::server::error::ChatCallsError;

#[derive(Debug, Error)]
pub(crate) enum A2aStateError {
    #[error("the A2A completion bridge client could not be set up")]
    Completion(#[source] SetupError),
    #[error("the A2A TLS policy could not be resolved")]
    Tls(#[source] TlsPolicyError),
    #[error("the A2A token counter is unavailable")]
    Counter(#[source] Arc<ChatCallsError>),
    #[error("the Databricks backend auth could not be built")]
    BackendAuth(#[source] BackendAuthError),
    #[error("the A2A success log could not be configured")]
    Logging(#[source] Box<ServerError>),
}
