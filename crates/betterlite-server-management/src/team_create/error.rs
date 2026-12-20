use std::fmt::Display;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_core::duration::error::DurationError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::team_rows::decoder::TeamRowError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::access_group_sync::team::TeamSyncError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::resource_delegation::admin_grant::AdminGrantError;
use crate::resource_delegation::denial::Denial;
use crate::router_weight_references::error::RouterWeightError;
use crate::team_fields::validation::TeamMetadataError;
use crate::team_member_add_service::error::MemberAddError;
use crate::team_member_budgets::error::{BudgetWriteError, TeamMemberBudgetError};
use crate::team_parent_limits::error::{REJECTION_STATUS, RejectionDetail, TeamLimitError};
use crate::team_request_contracts::TeamContractError;

pub const NO_DATABASE: &str = "No db connected";

#[derive(Debug, thiserror::Error)]
pub enum TeamCreateError {
    #[error("{NO_DATABASE}")]
    NoDatabase,
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("the new team request does not serialize to an object")]
    RequestNotAnObject,
    #[error("the team metadata is not a JSON object")]
    MetadataNotAnObject,
    #[error("a budget_limits window is not an object")]
    BudgetWindowNotAnObject,
    #[error("a budget_limits window has no budget_duration")]
    BudgetWindowWithoutDuration,
    #[error("the team row has no column named {name}")]
    MissingColumn { name: String },
    #[error("the team column {name} holds a value that is not text")]
    ColumnNotText { name: &'static str },
    #[error("the team row needs a text {name}")]
    MissingText { name: String },
    #[error("create returned no team row")]
    MissingRow,
    #[error("the team create route has no user lookup")]
    NoUserLookup,
    #[error("the team create route has no audit stack")]
    NoAudit,
    #[error("{0}")]
    Contract(#[source] TeamContractError),
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("{0}")]
    Reset(#[source] DurationError),
    #[error("{0}")]
    AccessGroups(#[source] TeamSyncError),
    #[error("{0}")]
    Invalidation(#[source] InvalidationError),
    #[error("{0}")]
    Decode(#[source] TeamRecordError),
    #[error("{0}")]
    Row(#[source] TeamRowError),
    #[error("{0}")]
    Guard(#[source] ManagementGuardError),
    #[error("{0}")]
    Router(#[source] RouterWeightError),
    #[error("{0}")]
    Permission(#[source] ObjectPermissionError),
    #[error("{0}")]
    Limits(#[source] TeamLimitError),
    #[error("{0}")]
    Admin(#[source] AdminGrantError),
    #[error("{0}")]
    Budget(#[source] TeamMemberBudgetError),
    #[error("{0}")]
    Database(#[source] DbError),
}

impl TeamCreateError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        if let Self::Http { status, .. } = self {
            return *status;
        }
        500
    }
}

fn refused(status: u16, message: &dyn Display) -> TeamCreateError {
    TeamCreateError::Http {
        status,
        message: message.to_string(),
    }
}

impl From<TeamLimitError> for TeamCreateError {
    fn from(error: TeamLimitError) -> Self {
        if let TeamLimitError::Rejected(rejection) = &error {
            let message = match rejection.detail() {
                RejectionDetail::Error { error: detail } | RejectionDetail::Text(detail) => detail,
            };
            return refused(u16::from(REJECTION_STATUS), &message);
        }
        Self::Limits(error)
    }
}

impl From<ManagementGuardError> for TeamCreateError {
    fn from(error: ManagementGuardError) -> Self {
        match error.status_code() {
            Some(status) => refused(u16::from(status), &error),
            None => Self::Guard(error),
        }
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
        Self::Http {
            status: error.status(),
            message: error.message().to_owned(),
        }
    }
}

impl From<RouterWeightError> for TeamCreateError {
    fn from(error: RouterWeightError) -> Self {
        match error.status_code() {
            Some(status) => refused(u16::from(status), &error),
            None => Self::Router(error),
        }
    }
}

impl From<AdminGrantError> for TeamCreateError {
    fn from(error: AdminGrantError) -> Self {
        if let AdminGrantError::Denied(denial) = &error {
            return refused(Denial::STATUS_CODE, &denial.detail);
        }
        Self::Admin(error)
    }
}

impl From<ObjectPermissionError> for TeamCreateError {
    fn from(error: ObjectPermissionError) -> Self {
        match error.status_code() {
            Some(status) => refused(u16::from(status), &error),
            None => Self::Permission(error),
        }
    }
}

// the budget table write answers 400 for a rejected value and lets every other failure stay a 500
impl From<TeamMemberBudgetError> for TeamCreateError {
    fn from(error: TeamMemberBudgetError) -> Self {
        if let TeamMemberBudgetError::Budget(BudgetWriteError::Rejected { detail }) = &error {
            return refused(400, detail);
        }
        Self::Budget(error)
    }
}

impl From<MemberAddError> for TeamCreateError {
    fn from(error: MemberAddError) -> Self {
        Self::Http {
            status: error.status(),
            message: error.to_string(),
        }
    }
}

impl From<DbError> for TeamCreateError {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl From<TeamRowError> for TeamCreateError {
    fn from(error: TeamRowError) -> Self {
        Self::Row(error)
    }
}
