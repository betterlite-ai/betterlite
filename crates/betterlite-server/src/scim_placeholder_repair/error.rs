use std::convert::Infallible;
use std::panic::Location;

use axum::response::Response;
use betterlite_config::loader::ConfigError;
use betterlite_db::key_repository::TokenRepositoryError;
use betterlite_db::key_repository::table::TokenTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::placeholders::PlaceholderError;
use betterlite_server_management::scim_access_reconciliation::membership::error::ScimRosterSyncError;
use betterlite_server_management::scim_member_identity::error::ScimMemberIdentityError;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_role_settings::recompute::ScimRoleError;
use betterlite_server_management::scim_user_delete::error::{
    ScimUserDeleteCaught, ScimUserDeleteError,
};

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::denial_response;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(super) enum RepairError {
    #[error("No database connected")]
    NoDatabase,
    #[error("Cannot open a database session")]
    Session(#[from] DbError),
    #[error("Placeholder transaction failed")]
    Transaction(#[from] tokio_postgres::Error),
    #[error("Cannot read placeholders")]
    List(#[from] DbError<PlaceholderError>),
    #[error(transparent)]
    Lookup(#[from] ProjectionError),
    #[error(transparent)]
    Identity(#[from] ScimMemberIdentityError),
    #[error("Cannot access verification tokens")]
    Repository(#[from] TokenRepositoryError<Infallible>),
    #[error("Cannot read verification tokens")]
    Tokens(#[from] TokenTableError),
    #[error("{0}")]
    Conflict(String),
    #[error("Team membership update failed")]
    Roster(ScimRosterSyncError),
    #[error(transparent)]
    Delete(#[from] ScimUserDeleteError),
    #[error("Cannot encode SCIM role settings")]
    Encode(#[from] serde_json::Error),
    #[error("Invalid SCIM role settings")]
    Settings(#[from] ConfigError),
    #[error(transparent)]
    Role(#[from] ScimRoleError),
}

impl RepairError {
    fn caught(&self) -> ScimUserDeleteCaught {
        let status_code = match self {
            Self::NoDatabase => 500,
            Self::Lookup(ProjectionError::UserNotFound { .. }) => 404,
            Self::Conflict(_) => 409,
            Self::Roster(error) => {
                return ScimUserDeleteCaught::Http {
                    status_code: error.status_code(),
                    detail: error.message(),
                };
            }
            Self::Delete(error) => return error.caught(),
            Self::Session(_)
            | Self::Transaction(_)
            | Self::List(_)
            | Self::Lookup(_)
            | Self::Identity(_)
            | Self::Repository(_)
            | Self::Tokens(_)
            | Self::Encode(_)
            | Self::Settings(_)
            | Self::Role(_) => {
                return ScimUserDeleteCaught::Failure {
                    message: self.to_string(),
                    status_code: None,
                    database_error: None,
                    location: Location::caller(),
                };
            }
        };
        ScimUserDeleteCaught::Http {
            status_code,
            detail: self.to_string(),
        }
    }

    pub(super) fn response(&self, state: &ServerState) -> Response {
        let message;
        let database_error;
        let exception = match self.caught() {
            ScimUserDeleteCaught::Proxy(proxy) => CaughtException::Proxy(proxy),
            ScimUserDeleteCaught::Http {
                status_code,
                detail,
            } => CaughtException::Http(HttpFailure {
                status_code,
                detail,
            }),
            ScimUserDeleteCaught::Failure {
                message: text,
                status_code,
                database_error: fault,
                location,
            } => {
                message = text;
                database_error = fault;
                CaughtException::Failure(FailureFacts {
                    message: &message,
                    exception_type: "Exception",
                    status_code,
                    param: None,
                    database_error: database_error.as_ref(),
                    location,
                })
            }
        };
        let proxy =
            handle_exception_on_proxy(exception, None, &*state.proxy_diagnostics.notices, None);
        denial_response(&proxy)
    }
}
