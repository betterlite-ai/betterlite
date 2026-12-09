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
        match error.http() {
            Some((status, Detail::Error)) => Self::Detail {
                status,
                message: error.to_string(),
            },
            Some((status, Detail::Text)) => Self::Text {
                status,
                message: error.to_string(),
            },
            None => Self::Internal {
                message: error.to_string(),
            },
        }
    }
}

impl From<TeamAccessError> for MemberWriteError {
    fn from(error: TeamAccessError) -> Self {
        if let Some(exception) = error.proxy_exception() {
            return Self::Proxy(Box::new(exception));
        }
        match error.status() {
            Some(status) => Self::Text {
                status,
                message: error.to_string(),
            },
            None => Self::Internal {
                message: error.to_string(),
            },
        }
    }
}

impl From<TeamMemberIdentityError> for MemberWriteError {
    fn from(error: TeamMemberIdentityError) -> Self {
        match error {
            TeamMemberIdentityError::Access(access) => Self::from(access),
            other => {
                if let Some(exception) = other.proxy_exception() {
                    return Self::Proxy(Box::new(exception.clone()));
                }
                match other.failure() {
                    Some(failure) => match failure.detail {
                        ErrorDetail::Error { error: message } => Self::Detail {
                            status: failure.status.as_u16(),
                            message,
                        },
                        ErrorDetail::Text(message) => Self::Text {
                            status: failure.status.as_u16(),
                            message,
                        },
                    },
                    None => Self::Internal {
                        message: other.to_string(),
                    },
                }
            }
        }
    }
}

impl From<MemberIdentityError> for MemberWriteError {
    fn from(error: MemberIdentityError) -> Self {
        match error {
            MemberIdentityError::Caller(access) => Self::from(access),
            MemberIdentityError::MissingIdentity
            | MemberIdentityError::MultipleUsers { .. }
            | MemberIdentityError::IdentityMismatch { .. }
            | MemberIdentityError::ProvisioningForbidden { .. }
            | MemberIdentityError::AddMember { .. } => Self::Detail {
                status: error.status(),
                message: error.to_string(),
            },
            MemberIdentityError::Store(_)
            | MemberIdentityError::UserQuery(_)
            | MemberIdentityError::UserRead(_) => Self::Internal {
                message: error.to_string(),
            },
        }
    }
}

impl From<MemberAddError> for MemberWriteError {
    fn from(error: MemberAddError) -> Self {
        match error {
            MemberAddError::TeamDeleted { .. } => Self::Detail {
                status: 404_u16,
                message: error.to_string(),
            },
            MemberAddError::Member(inner) => Self::from(inner),
            MemberAddError::Database(_)
            | MemberAddError::Roster(_)
            | MemberAddError::Payload(_)
            | MemberAddError::Timeout { .. } => Self::Internal {
                message: error.to_string(),
            },
        }
    }
}

impl From<ManagementGuardError> for MemberWriteError {
    fn from(error: ManagementGuardError) -> Self {
        match error.status_code() {
            Some(status) => Self::Detail {
                status: status.as_u16(),
                message: error.to_string(),
            },
            None => Self::Internal {
                message: error.to_string(),
            },
        }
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

impl From<serde_json::Error> for MemberWriteError {
    fn from(source: serde_json::Error) -> Self {
        Self::Internal {
            message: source.to_string(),
        }
    }
}
