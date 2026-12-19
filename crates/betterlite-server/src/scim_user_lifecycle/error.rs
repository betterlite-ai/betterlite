use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::projection::UserRecordError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::scim_access_reconciliation::key_blocks::error::ScimKeyBlockError;
use betterlite_server_management::scim_access_reconciliation::membership::error::ScimRosterSyncError;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_role_settings::metadata::MetadataError;
use betterlite_server_management::scim_user_delete::error::{
    ScimUserDeleteCaught, ScimUserDeleteError,
};
use betterlite_server_management::user_delete::audit::UserAuditError;
use betterlite_server_management::user_fields::duplicates::DuplicateError;
use betterlite_server_management::user_management::error::CreateError;
use serde::Serialize;
use std::panic::Location;

use super::create::generation::WriteError;
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::denial_response;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(super) enum LifecycleError {
    #[error("User already exists with username: {0}")]
    Conflict(String),
    #[error("the SCIM user cache is unavailable")]
    Cache,
    #[error("the SCIM user update returned no row")]
    MissingRow,
    #[error("the SCIM store is unavailable")]
    Session(#[from] DbError),
    #[error("SCIM user query failed")]
    Query(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Row(#[from] UserRecordError),
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    #[error(transparent)]
    Keys(#[from] ScimKeyBlockError),
    #[error("{}", .0.message())]
    Roster(ScimRosterSyncError),
    #[error("invalid SCIM account fields")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Create(Box<CreateError<WriteError>>),
    #[error(transparent)]
    Principal(#[from] AuthError),
    #[error(transparent)]
    Audit(#[from] UserAuditError),
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

#[derive(Serialize)]
struct Refusal {
    detail: Detail,
}

impl LifecycleError {
    fn http_status(&self) -> Option<StatusCode> {
        if let Self::Conflict(_) = self {
            Some(StatusCode::CONFLICT)
        } else if let Self::Projection(
            problem @ (ProjectionError::UserNotFound { .. } | ProjectionError::NoDatabase),
        ) = self
        {
            Some(problem.status_code())
        } else {
            None
        }
    }

    pub(super) fn response(&self, state: &ServerState, success: StatusCode) -> Response {
        let message = self.to_string();
        let caught = if let Some(status) = self.http_status() {
            if success == StatusCode::CREATED {
                return (
                    status,
                    Json(Refusal {
                        detail: Detail { error: message },
                    }),
                )
                    .into_response();
            }
            CaughtException::Http(HttpFailure {
                status_code: status.as_u16(),
                detail: message,
            })
        } else {
            let status_code = if let Self::Roster(sync) = self {
                Some(sync.status_code())
            } else if let Self::Create(source) = self {
                creation_status(source)
            } else {
                None
            };
            CaughtException::Failure(FailureFacts {
                message: &message,
                exception_type: "ScimUserError",
                status_code,
                param: None,
                database_error: None,
                location: Location::caller(),
            })
        };
        denial_response(&handle_exception_on_proxy(
            caught,
            None,
            &*state.proxy_diagnostics.notices,
            None,
        ))
    }
}

fn creation_status(source: &CreateError<WriteError>) -> Option<u16> {
    match source {
        CreateError::NoDatabase => Some(400),
        CreateError::AdministrativeRole { .. } | CreateError::Delegation(_) => Some(403),
        CreateError::Duration(guard) => guard.status_code().map(u16::from),
        CreateError::Duplicate(DuplicateError::Conflict(_)) => Some(409),
        CreateError::Effect(WriteError::Permission(problem)) => {
            problem.status_code().map(u16::from)
        }
        CreateError::Effect(WriteError::Persist(problem)) => problem.response().0,
        CreateError::Effect(WriteError::Random(_) | WriteError::Input(_))
        | CreateError::Fields(_)
        | CreateError::Team(_)
        | CreateError::TeamIds(_)
        | CreateError::MissingUserId
        | CreateError::Duplicate(
            DuplicateError::DatabaseNotConnected | DuplicateError::Lookup(_),
        ) => None,
    }
}

pub(super) fn deletion(state: &ServerState, error: &ScimUserDeleteError) -> Response {
    let failure = error.caught();
    let caught = match &failure {
        ScimUserDeleteCaught::Http {
            status_code,
            detail,
        } => CaughtException::Http(HttpFailure {
            status_code: *status_code,
            detail: detail.clone(),
        }),
        ScimUserDeleteCaught::Proxy(exception) => CaughtException::Proxy(exception.clone()),
        ScimUserDeleteCaught::Failure {
            message,
            status_code,
            database_error,
            location,
        } => CaughtException::Failure(FailureFacts {
            message,
            exception_type: "ScimUserDeleteError",
            status_code: *status_code,
            param: None,
            database_error: database_error.as_ref(),
            location,
        }),
    };
    denial_response(&handle_exception_on_proxy(
        caught,
        None,
        &*state.proxy_diagnostics.notices,
        None,
    ))
}
