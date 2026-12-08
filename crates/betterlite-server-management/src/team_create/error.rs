use std::fmt::Display;

use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::object_permissions::error::ObjectPermissionError;
use crate::resource_delegation::admin_grant::AdminGrantError;
use crate::resource_delegation::denial::Denial;
use crate::router_weight_references::error::RouterWeightError;
use crate::team_fields::validation::TeamMetadataError;
use crate::team_member_add_service::error::MemberAddError;
use crate::team_member_budgets::error::{BudgetWriteError, TeamMemberBudgetError};
use crate::team_parent_limits::error::{REJECTION_STATUS, RejectionDetail, TeamLimitError};

pub use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;

pub const NO_DATABASE: &str = "No db connected";

#[derive(Debug, thiserror::Error)]
pub enum TeamCreateError {
    #[error("{NO_DATABASE}")]
    NoDatabase,
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("{0}")]
    Failure(String),
}

impl TeamCreateError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::NoDatabase | Self::Failure(_) => 500,
            Self::Http { status, .. } => *status,
        }
    }
}

fn refused(status: u16, message: &dyn Display) -> TeamCreateError {
    TeamCreateError::Http {
        status,
        message: message.to_string(),
    }
}

fn status_or_failure(status: Option<u16>, error: &dyn Display) -> TeamCreateError {
    match status {
        Some(code) => refused(code, error),
        None => TeamCreateError::Failure(error.to_string()),
    }
}

impl From<TeamLimitError> for TeamCreateError {
    fn from(error: TeamLimitError) -> Self {
        let TeamLimitError::Rejected(rejection) = &error else {
            return TeamCreateError::Failure(error.to_string());
        };
        let message = match rejection.detail() {
            RejectionDetail::Error { error: detail } => detail,
            RejectionDetail::Text(detail) => detail,
        };
        refused(u16::from(REJECTION_STATUS), &message)
    }
}

impl From<ManagementGuardError> for TeamCreateError {
    fn from(error: ManagementGuardError) -> Self {
        status_or_failure(error.status_code().map(u16::from), &error)
    }
}

// the two estimate and batch gates answer 500 for an unrepresentable deployment default, 403 otherwise
impl From<AuthLimitInputsError> for TeamCreateError {
    fn from(error: AuthLimitInputsError) -> Self {
        let admin_only = !matches!(error, AuthLimitInputsError::LimitOverflow { .. });
        refused(if admin_only { 403 } else { 500 }, &error)
    }
}

impl From<TeamMetadataError> for TeamCreateError {
    fn from(error: TeamMetadataError) -> Self {
        TeamCreateError::Http {
            status: error.status(),
            message: error.message().to_owned(),
        }
    }
}

impl From<RouterWeightError> for TeamCreateError {
    fn from(error: RouterWeightError) -> Self {
        status_or_failure(error.status_code().map(u16::from), &error)
    }
}

impl From<AdminGrantError> for TeamCreateError {
    fn from(error: AdminGrantError) -> Self {
        match error {
            AdminGrantError::Denied(denial) => refused(Denial::STATUS_CODE, &denial.detail),
            AdminGrantError::Existing(existing) => TeamCreateError::Failure(existing.to_string()),
        }
    }
}

impl From<ObjectPermissionError> for TeamCreateError {
    fn from(error: ObjectPermissionError) -> Self {
        status_or_failure(error.status_code().map(u16::from), &error)
    }
}

// the budget table write answers 400 for a rejected value and lets every other failure stay a 500
impl From<TeamMemberBudgetError> for TeamCreateError {
    fn from(error: TeamMemberBudgetError) -> Self {
        let TeamMemberBudgetError::Budget(BudgetWriteError::Rejected { detail }) = &error else {
            return TeamCreateError::Failure(error.to_string());
        };
        refused(400, detail)
    }
}

impl From<MemberAddError> for TeamCreateError {
    fn from(error: MemberAddError) -> Self {
        TeamCreateError::Http {
            status: error.status(),
            message: error.to_string(),
        }
    }
}

impl From<DbError> for TeamCreateError {
    fn from(error: DbError) -> Self {
        TeamCreateError::Failure(error.to_string())
    }
}
