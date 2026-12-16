use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::key_persistence::error::KeyPersistenceError;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::user_delete::hook::UserCreatedHookError;
use betterlite_server_management::user_fields::duplicates::DuplicateError;
use betterlite_server_management::user_management::error::CreateError;
use std::panic::Location;

#[derive(Debug, thiserror::Error)]
pub(super) enum RouteError {
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Generation(#[from] KeyPersistenceError),
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Entropy(#[from] LockError),
    #[error(transparent)]
    Caller(#[from] serde_json::Error),
    #[error(transparent)]
    Authentication(#[from] AuthError),
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error(transparent)]
    Hook(#[from] UserCreatedHookError),
    #[error("table_name must be user")]
    InvalidTable,
    #[error("models must contain strings")]
    InvalidModel,
}

pub(super) fn status_code(error: &CreateError<RouteError>) -> Option<u16> {
    match error {
        CreateError::NoDatabase => Some(400),
        CreateError::AdministrativeRole { .. } | CreateError::Delegation(_) => Some(403),
        CreateError::Duration(guard) => guard.status_code().map(|status| status.as_u16()),
        CreateError::Duplicate(DuplicateError::Conflict(_)) => Some(409),
        CreateError::Effect(RouteError::Permission(permission)) => {
            permission.status_code().map(|status| status.as_u16())
        }
        CreateError::Effect(RouteError::Generation(generation)) => generation.response().0,
        CreateError::Duplicate(
            DuplicateError::Lookup(_) | DuplicateError::DatabaseNotConnected,
        )
        | CreateError::Fields(_)
        | CreateError::Team(_)
        | CreateError::TeamIds(_)
        | CreateError::MissingUserId
        | CreateError::Effect(
            RouteError::Proxy(_)
            | RouteError::Decode(_)
            | RouteError::Entropy(_)
            | RouteError::Caller(_)
            | RouteError::Authentication(_)
            | RouteError::Contract(_)
            | RouteError::Hook(_)
            | RouteError::InvalidTable
            | RouteError::InvalidModel,
        ) => None,
    }
}

pub(super) fn exception(state: &ServerState, error: &CreateError<RouteError>) -> ProxyException {
    tracing::error!(%error, "/user/new: creation failed");
    let message = error.to_string();
    let caught = if let CreateError::Effect(
        RouteError::Generation(KeyPersistenceError::RotationAlias(proxy))
        | RouteError::Proxy(proxy),
    ) = error
    {
        CaughtException::Proxy(proxy.as_ref().clone())
    } else if let Some(status_code) = status_code(error) {
        CaughtException::Http(HttpFailure {
            status_code,
            detail: message,
        })
    } else {
        CaughtException::Failure(FailureFacts {
            message: &message,
            exception_type: "UserCreationError",
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        })
    };
    handle_exception_on_proxy(caught, None, &*state.proxy_diagnostics.notices, None)
}
