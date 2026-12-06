use axum::http::StatusCode;
use betterlite_core::duration::error::DurationError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use serde::Serialize;

use crate::model_group_data::errors::{GroupDataError, HttpFailure};

pub const INTERNAL_MESSAGE: &str = "Internal server error";
pub const INTERNAL_KIND: &str = "internal_server_error";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Vec<String>,
    pub msg: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ValidationBody {
    pub detail: Vec<ValidationIssue>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct DetailError {
    pub error: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct DetailBody {
    pub detail: DetailError,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct InternalError {
    pub message: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct InternalBody {
    pub error: InternalError,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum BudgetFailureBody {
    Validation(ValidationBody),
    Detail(DetailBody),
    Internal(InternalBody),
}

// Every failure the budget routes can answer: FastAPI's detail envelope, its 422 list, or the generic JSON 500.
#[derive(Debug, thiserror::Error)]
pub enum BudgetRouteError {
    #[error("the request body is not valid")]
    Validation(ValidationBody),
    #[error(transparent)]
    Http(#[from] HttpFailure),
    #[error(transparent)]
    Data(#[from] GroupDataError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error("the budget reset time could not be computed")]
    Reset(#[source] DurationError),
    #[error("the supplied budget_id collides with the linked budget")]
    DuplicateBudgetId,
    #[error("a budget value cannot be stored")]
    Unrepresentable,
    #[error("the linked budget row no longer exists")]
    MissingBudgetRow,
}

impl From<HttpFailure> for BudgetFailureBody {
    fn from(failure: HttpFailure) -> Self {
        Self::Detail(DetailBody {
            detail: DetailError {
                error: failure.message,
            },
        })
    }
}

impl BudgetRouteError {
    // a 4xx the data or guard layer raised keeps its status and detail; every other failure is the generic JSON 500
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Http(failure) | Self::Data(GroupDataError::Http(failure)) => failure.status,
            Self::Guard(ManagementGuardError::BudgetDuration { status, .. }) => *status,
            Self::Data(_)
            | Self::Table(_)
            | Self::Guard(_)
            | Self::Reset(_)
            | Self::DuplicateBudgetId
            | Self::Unrepresentable
            | Self::MissingBudgetRow => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    #[must_use]
    pub fn into_body(self) -> BudgetFailureBody {
        match self {
            Self::Validation(body) => BudgetFailureBody::Validation(body),
            Self::Http(failure) | Self::Data(GroupDataError::Http(failure)) => {
                BudgetFailureBody::from(failure)
            }
            Self::Guard(ManagementGuardError::BudgetDuration { message, status }) => {
                BudgetFailureBody::from(HttpFailure { status, message })
            }
            Self::Data(_)
            | Self::Table(_)
            | Self::Guard(_)
            | Self::Reset(_)
            | Self::DuplicateBudgetId
            | Self::Unrepresentable
            | Self::MissingBudgetRow => BudgetFailureBody::Internal(InternalBody {
                error: InternalError {
                    message: INTERNAL_MESSAGE,
                    kind: INTERNAL_KIND,
                },
            }),
        }
    }
}
