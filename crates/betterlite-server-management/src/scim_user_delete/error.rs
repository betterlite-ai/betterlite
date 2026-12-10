use std::panic::Location;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::database_faults::DbError as DatabaseFault;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::team_access::error::TeamAccessError;

use super::faults::database_fault;
use crate::scim_access_reconciliation::cleanup::error::ScimCleanupError;
use crate::scim_access_reconciliation::key_blocks::error::ScimKeyBlockError;
use crate::scim_projections::error::ProjectionError;
use crate::team_member_delete::error::{FailureStatus, MemberDeleteError};

// the CaughtException B1638 and B1643 hand to handle_exception_on_proxy: its HttpFailure, ProxyException and FailureFacts, without naming the server's types here
#[derive(Debug)]
pub enum ScimUserDeleteCaught {
    Http {
        status_code: u16,
        detail: String,
    },
    Proxy(ProxyException),
    Failure {
        message: String,
        status_code: Option<u16>,
        database_error: Option<DatabaseFault>,
        // B10218's location: the line that built the failure, one frame of the bug report
        location: &'static Location<'static>,
    },
}

// delete_user's steps: one variant each, and every later step runs only when the ones before it succeeded
#[derive(Debug, thiserror::Error)]
pub enum ScimUserDeleteError {
    #[error("No database connected")]
    NoDatabase,
    #[error("User not found with ID: {user_id}")]
    UserNotFound { user_id: String },
    #[error("the user row could not be read")]
    UserRead {
        #[source]
        source: Box<ProjectionError>,
        location: &'static Location<'static>,
    },
    #[error("the teams of the user could not be read")]
    TeamRead {
        team_id: String,
        #[source]
        source: Box<TeamQueryError>,
        location: &'static Location<'static>,
    },
    #[error("the legacy members of team {team_id} could not be written")]
    LegacyMembers {
        team_id: String,
        #[source]
        source: Box<ScimLegacyMembersError>,
        location: &'static Location<'static>,
    },
    #[error("the user could not be removed from team {team_id}")]
    MemberDelete {
        team_id: String,
        #[source]
        source: Box<MemberDeleteError>,
        location: &'static Location<'static>,
    },
    #[error("the SCIM proxy admin principal could not be built")]
    Principal {
        #[source]
        source: Box<AuthError>,
        location: &'static Location<'static>,
    },
    #[error("the user's virtual keys could not be blocked")]
    KeyBlock {
        #[source]
        source: Box<ScimKeyBlockError>,
        location: &'static Location<'static>,
    },
    #[error("the rows referencing the user could not be deleted")]
    Cleanup {
        #[source]
        source: Box<ScimCleanupError>,
        location: &'static Location<'static>,
    },
    #[error("the user row could not be deleted")]
    UserDelete {
        #[source]
        source: Box<ScimUserRowError>,
        location: &'static Location<'static>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ScimLegacyMembersError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error("the legacy members update failed")]
    Statement(#[source] tokio_postgres::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum ScimUserRowError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error(transparent)]
    Delete(#[from] DbError<RowDecodeError>),
}

impl ScimUserDeleteError {
    // the two HTTP refusals keep LiteLLM's status and detail.error text; every other failure is the 500 its except block raises
    #[must_use]
    pub fn caught(&self) -> ScimUserDeleteCaught {
        match self {
            Self::NoDatabase => ScimUserDeleteCaught::Http {
                status_code: 500,
                detail: String::from("No database connected"),
            },
            Self::UserNotFound { user_id } => ScimUserDeleteCaught::Http {
                status_code: 404,
                detail: format!("User not found with ID: {user_id}"),
            },
            Self::MemberDelete {
                source, location, ..
            } => self.member_delete_caught(source, *location),
            Self::UserRead { location, .. }
            | Self::TeamRead { location, .. }
            | Self::LegacyMembers { location, .. }
            | Self::Principal { location, .. }
            | Self::KeyBlock { location, .. }
            | Self::Cleanup { location, .. }
            | Self::UserDelete { location, .. } => self.failure(*location),
        }
    }

    fn failure(&self, location: &'static Location<'static>) -> ScimUserDeleteCaught {
        ScimUserDeleteCaught::Failure {
            message: self.to_string(),
            status_code: None,
            database_error: database_fault(self),
            location,
        }
    }

    // team_member_delete raises its own HTTPException, ProxyException or a 500, and this service passes each through as it is
    fn member_delete_caught(
        &self,
        source: &MemberDeleteError,
        location: &'static Location<'static>,
    ) -> ScimUserDeleteCaught {
        match source {
            MemberDeleteError::Rejection(rejection) => ScimUserDeleteCaught::Http {
                status_code: rejection_status(rejection.status()),
                detail: rejection.to_string(),
            },
            MemberDeleteError::Access(access) => self.access_caught(access, location),
            MemberDeleteError::Caller(_)
            | MemberDeleteError::Team(_)
            | MemberDeleteError::Database(_)
            | MemberDeleteError::UserRecord(_)
            | MemberDeleteError::KeyRecord(_)
            | MemberDeleteError::Jwt(_)
            | MemberDeleteError::Archive(_)
            | MemberDeleteError::Audit(_)
            | MemberDeleteError::Membership(_)
            | MemberDeleteError::Encode(_)
            | MemberDeleteError::Invalidation(_)
            | MemberDeleteError::MissingRow
            | MemberDeleteError::Timeout { .. } => self.failure(location),
        }
    }

    // a permission check raises a ProxyException, a bare access denial an HTTPException, and a lookup failure a 500
    fn access_caught(
        &self,
        access: &TeamAccessError,
        location: &'static Location<'static>,
    ) -> ScimUserDeleteCaught {
        if let Some(exception) = access.proxy_exception() {
            return ScimUserDeleteCaught::Proxy(exception);
        }
        if let Some(status_code) = access.status() {
            return ScimUserDeleteCaught::Http {
                status_code,
                detail: access.to_string(),
            };
        }
        self.failure(location)
    }
}

const fn rejection_status(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
    }
}
