use std::fmt;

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

pub const NO_DATABASE: &str = "No db connected";

pub const UI_TEAM_ID: &str = "litellm-dashboard";

// LiteLLM's HTTPException detail: a dict renders as Python str() in the ProxyException message, a plain
// string is the message itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    Error(String),
    Text(String),
}

impl Detail {
    #[must_use]
    pub fn error(message: String) -> Self {
        Self::Error(message)
    }

    #[must_use]
    pub fn text(message: String) -> Self {
        Self::Text(message)
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Error(message) => {
                let repr = python_repr(message);
                write!(formatter, "{{'error': {repr}}}")
            }
        }
    }
}

// Python repr picks single quotes unless the text holds one and no double quote, then escapes the quote.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len().saturating_add(2));
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if character == quote => {
                out.push('\\');
                out.push(character);
            }
            _ => out.push(character),
        }
    }
    out.push(quote);
    out
}

#[derive(Debug, thiserror::Error)]
pub enum TeamCreateError {
    #[error("{NO_DATABASE}")]
    NoDatabase,
    #[error("{detail}")]
    Http { status: u16, detail: Detail },
    #[error("{message}")]
    Failure { message: String },
}

impl TeamCreateError {
    #[must_use]
    pub fn http_error(status: u16, message: String) -> Self {
        Self::Http {
            status,
            detail: Detail::error(message),
        }
    }

    #[must_use]
    pub fn http_text(status: u16, message: String) -> Self {
        Self::Http {
            status,
            detail: Detail::text(message),
        }
    }

    #[must_use]
    pub fn failure(message: String) -> Self {
        Self::Failure { message }
    }

    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::NoDatabase | Self::Failure { .. } => 500,
            Self::Http { status, .. } => *status,
        }
    }
}

impl From<TeamLimitError> for TeamCreateError {
    fn from(error: TeamLimitError) -> Self {
        let TeamLimitError::Rejected(rejection) = &error else {
            return Self::failure(error.to_string());
        };
        let status = u16::from(REJECTION_STATUS);
        match rejection.detail() {
            RejectionDetail::Error { error: message } => Self::http_error(status, message),
            RejectionDetail::Text(message) => Self::http_text(status, message),
        }
    }
}

impl From<ManagementGuardError> for TeamCreateError {
    fn from(error: ManagementGuardError) -> Self {
        match error.status_code() {
            Some(status) => Self::http_error(u16::from(status), error.to_string()),
            None => Self::failure(error.to_string()),
        }
    }
}

// the two estimate and batch gates answer 500 for an unrepresentable deployment default, 403 otherwise
impl From<AuthLimitInputsError> for TeamCreateError {
    fn from(error: AuthLimitInputsError) -> Self {
        match error {
            AuthLimitInputsError::LimitOverflow { .. } => {
                Self::http_error(500, error.to_string())
            }
            AuthLimitInputsError::EstimateAdminOnly { .. }
            | AuthLimitInputsError::BatchLimitAdminOnly { .. } => {
                Self::http_error(403, error.to_string())
            }
        }
    }
}

impl From<TeamMetadataError> for TeamCreateError {
    fn from(error: TeamMetadataError) -> Self {
        Self::http_error(error.status(), error.message().to_owned())
    }
}

impl From<RouterWeightError> for TeamCreateError {
    fn from(error: RouterWeightError) -> Self {
        match error.status_code() {
            Some(status) => Self::http_text(u16::from(status), error.to_string()),
            None => Self::failure(error.to_string()),
        }
    }
}

impl From<AdminGrantError> for TeamCreateError {
    fn from(error: AdminGrantError) -> Self {
        match error {
            AdminGrantError::Denied(denial) => {
                Self::http_error(Denial::STATUS_CODE, denial.detail)
            }
            AdminGrantError::Existing(existing) => Self::failure(existing.to_string()),
        }
    }
}

impl From<ObjectPermissionError> for TeamCreateError {
    fn from(error: ObjectPermissionError) -> Self {
        match error.status_code() {
            Some(status) => Self::http_error(u16::from(status), error.to_string()),
            None => Self::failure(error.to_string()),
        }
    }
}

// the budget table write answers 400 for a rejected value and lets every other failure stay a 500
impl From<TeamMemberBudgetError> for TeamCreateError {
    fn from(error: TeamMemberBudgetError) -> Self {
        match &error {
            TeamMemberBudgetError::Budget(BudgetWriteError::Rejected { detail }) => {
                Self::http_error(400, detail.clone())
            }
            TeamMemberBudgetError::Problem(_)
            | TeamMemberBudgetError::Access(_)
            | TeamMemberBudgetError::Team(_)
            | TeamMemberBudgetError::Database(_)
            | TeamMemberBudgetError::Invalidation(_)
            | TeamMemberBudgetError::Budget(_)
            | TeamMemberBudgetError::Caller(_)
            | TeamMemberBudgetError::MetadataNotObject
            | TeamMemberBudgetError::Audit(_) => Self::failure(error.to_string()),
        }
    }
}

impl From<MemberAddError> for TeamCreateError {
    fn from(error: MemberAddError) -> Self {
        Self::http_error(u16::from(error.status()), error.to_string())
    }
}

impl From<DbError> for TeamCreateError {
    fn from(error: DbError) -> Self {
        Self::failure(error.to_string())
    }
}
