use std::convert::Infallible;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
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
    // an unhandled exception: LiteLLM answers 500 with the two-key internal body
    #[error("{message}")]
    Internal { message: String },
}

impl MemberWriteError {
    // Some(status) answers with the HTTPException body `detail` names; None is an unhandled failure.
    const fn from_status(status: Option<u16>, detail: Detail, message: String) -> Self {
        match (status, detail) {
            (Some(code), Detail::Error) => Self::Detail {
                status: code,
                message,
            },
            (Some(code), Detail::Text) => Self::Text {
                status: code,
                message,
            },
            (None, Detail::Error) | (None, Detail::Text) => Self::Internal { message },
        }
    }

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
            Self::Internal { .. } => 500,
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
            Self::Internal { .. } => failure_facts("InternalServerError", self.to_string(), status),
        }
    }
}

impl From<TeamLookupError> for MemberWriteError {
    fn from(error: TeamLookupError) -> Self {
        let Some((status, detail)) = error.http() else {
            return Self::Internal {
                message: error.to_string(),
            };
        };
        Self::from_detail(status, detail, error.to_string())
    }
}

impl From<TeamAccessError> for MemberWriteError {
    fn from(error: TeamAccessError) -> Self {
        if let Some(exception) = error.proxy_exception() {
            return Self::Proxy(Box::new(exception));
        }
        Self::from_status(error.status(), Detail::Text, error.to_string())
    }
}

// The Access variant carries its own HTTP mapping; every other variant goes through the failure facts.
impl From<TeamMemberIdentityError> for MemberWriteError {
    fn from(error: TeamMemberIdentityError) -> Self {
        if let TeamMemberIdentityError::Access(access) = error {
            return Self::from(access);
        }
        from_team_member_identity(&error)
    }
}

impl From<MemberIdentityError> for MemberWriteError {
    fn from(error: MemberIdentityError) -> Self {
        if let MemberIdentityError::Caller(access) = error {
            return Self::from(access);
        }
        from_member_identity(&error)
    }
}

impl From<MemberAddError> for MemberWriteError {
    fn from(error: MemberAddError) -> Self {
        if let MemberAddError::Member(inner) = error {
            return Self::from(inner);
        }
        from_member_add(&error)
    }
}

impl From<ManagementGuardError> for MemberWriteError {
    fn from(error: ManagementGuardError) -> Self {
        let status = error.status_code().map(|status| status.as_u16());
        Self::from_status(status, Detail::Error, error.to_string())
    }
}

// team_info's outer except raises a ProxyException; the handler sees exactly that one.
impl From<TeamInfoError<Infallible>> for MemberWriteError {
    fn from(error: TeamInfoError<Infallible>) -> Self {
        Self::Proxy(Box::new(error.into_proxy_exception()))
    }
}

impl From<DbError> for MemberWriteError {
    fn from(source: DbError) -> Self {
        Self::Internal {
            message: source.to_string(),
        }
    }
}

impl From<TeamQueryError> for MemberWriteError {
    fn from(source: TeamQueryError) -> Self {
        Self::Internal {
            message: source.to_string(),
        }
    }
}

impl From<InvalidationError> for MemberWriteError {
    fn from(source: InvalidationError) -> Self {
        Self::Internal {
            message: source.to_string(),
        }
    }
}

impl From<BulkRemovalError> for MemberWriteError {
    fn from(source: BulkRemovalError) -> Self {
        Self::Internal {
            message: source.to_string(),
        }
    }
}

fn from_team_member_identity(error: &TeamMemberIdentityError) -> MemberWriteError {
    if let Some(exception) = error.proxy_exception() {
        return MemberWriteError::Proxy(Box::new(exception.clone()));
    }
    let Some(failure) = error.failure() else {
        return MemberWriteError::Internal {
            message: error.to_string(),
        };
    };
    from_error_detail(failure.status.as_u16(), failure.detail)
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

fn from_member_identity(error: &MemberIdentityError) -> MemberWriteError {
    let internal = error.status() == 500 && !matches!(error, MemberIdentityError::AddMember { .. });
    if internal {
        return MemberWriteError::Internal {
            message: error.to_string(),
        };
    }
    MemberWriteError::Detail {
        status: error.status(),
        message: error.to_string(),
    }
}

fn from_member_add(error: &MemberAddError) -> MemberWriteError {
    if matches!(error, MemberAddError::TeamDeleted { .. }) {
        return MemberWriteError::Detail {
            status: 404_u16,
            message: error.to_string(),
        };
    }
    MemberWriteError::Internal {
        message: error.to_string(),
    }
}
