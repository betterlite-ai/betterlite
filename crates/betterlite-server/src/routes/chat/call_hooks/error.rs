use betterlite_auth::resolved_key::auth::AuthError;

use crate::api::vector_management_read::error::ManagementReadError;
use crate::server::logging_start::SuccessInputsError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum HookSetupError {
    #[error("the caller's key could not be read: {source}")]
    Principal {
        #[source]
        source: Box<ManagementReadError>,
    },
    #[error("the default key could not be built: {source}")]
    Key {
        #[source]
        source: AuthError,
    },
    #[error("the failure logging could not be built: {source}")]
    Failure {
        #[source]
        source: SuccessInputsError,
    },
}
