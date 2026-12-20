use std::convert::Infallible;
use std::error::Error;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::sections::team_state::AvailableTeamsDefect;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::team_access::error::TeamAccessError;
use thiserror::Error;

use crate::bulk_team_removal::error::BulkRemovalError;
use crate::member_identity::error::MemberIdentityError;
use crate::team_callback_policy::error::ErrorDetail;
use crate::team_info::error::TeamInfoError;
use crate::team_member_add_service::error::MemberAddError;
use crate::team_member_identity::error::TeamMemberIdentityError;

// The failures both member-write endpoints raise, rendered the way LiteLLM's three proxy handlers do.
#[derive(Debug, Error)]
pub enum MemberWriteError {
    // HTTPException with detail {"error": message}
    #[error("{message}")]
    Detail { status: u16, message: String },
    // HTTPException with a bare string detail
    #[error("{message}")]
    Text { status: u16, message: String },
    // ProxyException, whose type, param and code reach the response body
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    // unhandled failures: LiteLLM answers 500 with the two-key internal body, and each keeps its typed cause
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Team(#[from] TeamQueryError),
    #[error(transparent)]
    Invalidation(#[from] InvalidationError),
    #[error(transparent)]
    Caller(#[from] BulkRemovalError),
    // the spend crate sits above this one, so its budget cause can only travel boxed
    #[error(transparent)]
    Budget(#[from] Box<dyn Error + Send + Sync>),
    #[error(transparent)]
    Internal(#[from] InternalFailure),
}

// The remaining unhandled failures, each a typed source; respond.rs and facts() render them as the 500.
#[derive(Debug, Error)]
pub enum InternalFailure {
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    AvailableTeams(#[from] AvailableTeamsDefect),
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error(transparent)]
    Identity(#[from] TeamMemberIdentityError),
    #[error(transparent)]
    MemberAdd(#[from] MemberAddError),
    #[error(transparent)]
    MemberIdentity(#[from] MemberIdentityError),
    #[error("the audit value cannot be encoded")]
    Membership(#[from] PrivateJsonError),
    #[error("the audit value cannot be encoded")]
    Payload(#[from] serde_json::Error),
    #[error(transparent)]
    TeamLookup(#[from] TeamLookupError),
    #[error("the updated team row cannot be decoded")]
    TeamRow,
    #[error("member update timed out after {seconds}s")]
    Timeout { seconds: u64 },
    #[error("the team member {route} route is not wired")]
    Unwired { route: &'static str },
}

impl MemberWriteError {
    // the body shape `detail` names for an HTTPException status
    const fn from_detail(status: u16, detail: Detail, message: String) -> Self {
        match detail {
            Detail::Error => Self::Detail { status, message },
            Detail::Text => Self::Text { status, message },
        }
    }

    // the HTTP status the error answers with, before the body shape is chosen
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::Detail { status, .. } | Self::Text { status, .. } => *status,
            Self::Proxy(exception) => exception.code.parse::<u16>().ok().unwrap_or(500_u16),
            Self::Database(_)
            | Self::Team(_)
            | Self::Invalidation(_)
            | Self::Caller(_)
            | Self::Budget(_)
            | Self::Internal(_) => 500,
        }
    }

    // B865's failure span: the class LiteLLM's handler sees and the status it answers with
    #[must_use]
    pub fn facts(&self) -> ExceptionFacts {
        let status = Some(self.status());
        match self {
            Self::Proxy(_) => failure_facts("ProxyException", self.to_string(), status),
            Self::Detail { .. } | Self::Text { .. } => {
                failure_facts("HTTPException", self.to_string(), status)
            }
            Self::Database(_)
            | Self::Team(_)
            | Self::Invalidation(_)
            | Self::Caller(_)
            | Self::Budget(_)
            | Self::Internal(_) => failure_facts("InternalServerError", self.to_string(), status),
        }
    }
}

impl From<TeamLookupError> for MemberWriteError {
    fn from(error: TeamLookupError) -> Self {
        let Some((status, detail)) = error.http() else {
            return Self::Internal(InternalFailure::TeamLookup(error));
        };
        Self::from_detail(status, detail, error.to_string())
    }
}

impl From<TeamAccessError> for MemberWriteError {
    fn from(error: TeamAccessError) -> Self {
        if let Some(exception) = error.proxy_exception() {
            return Self::Proxy(Box::new(exception));
        }
        match error.status() {
            Some(status) => Self::from_detail(status, Detail::Text, error.to_string()),
            None => Self::Internal(InternalFailure::Access(error)),
        }
    }
}

// The Access variant carries its own HTTP mapping; every other variant goes through the failure facts.
impl From<TeamMemberIdentityError> for MemberWriteError {
    fn from(error: TeamMemberIdentityError) -> Self {
        if let TeamMemberIdentityError::Access(access) = error {
            return Self::from(access);
        }
        if let Some(exception) = error.proxy_exception() {
            return Self::Proxy(Box::new(exception.clone()));
        }
        if let Some(failure) = error.failure() {
            return from_error_detail(failure.status.as_u16(), failure.detail);
        }
        Self::Internal(InternalFailure::Identity(error))
    }
}

impl From<MemberIdentityError> for MemberWriteError {
    fn from(error: MemberIdentityError) -> Self {
        if let MemberIdentityError::Caller(access) = error {
            return Self::from(access);
        }
        let status = error.status();
        if status == 500 && !matches!(error, MemberIdentityError::AddMember { .. }) {
            return Self::Internal(InternalFailure::MemberIdentity(error));
        }
        Self::Detail {
            status,
            message: error.to_string(),
        }
    }
}

impl From<MemberAddError> for MemberWriteError {
    fn from(error: MemberAddError) -> Self {
        if let MemberAddError::Member(inner) = error {
            return Self::from(inner);
        }
        if matches!(error, MemberAddError::TeamDeleted { .. }) {
            return Self::Detail {
                status: 404_u16,
                message: error.to_string(),
            };
        }
        Self::Internal(InternalFailure::MemberAdd(error))
    }
}

impl From<ManagementGuardError> for MemberWriteError {
    fn from(error: ManagementGuardError) -> Self {
        match error.status_code() {
            Some(status) => Self::from_detail(status.as_u16(), Detail::Error, error.to_string()),
            None => Self::Internal(InternalFailure::Guard(error)),
        }
    }
}

// team_info's outer except raises a ProxyException; the handler sees exactly that one.
impl From<TeamInfoError<Infallible>> for MemberWriteError {
    fn from(error: TeamInfoError<Infallible>) -> Self {
        Self::Proxy(Box::new(error.into_proxy_exception()))
    }
}

fn from_error_detail(status: u16, detail: ErrorDetail) -> MemberWriteError {
    match detail {
        ErrorDetail::Error { error } => MemberWriteError::Detail {
            status,
            message: error,
        },
        ErrorDetail::Text(message) => MemberWriteError::Text { status, message },
    }
}
