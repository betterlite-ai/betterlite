use axum::http::StatusCode;
use betterlite_core::duration::error::DurationError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use serde::Serialize;

use crate::model_group_data::errors::{GroupDataError, HttpFailure};

pub const INTERNAL_MESSAGE: &str = "Internal server error";
pub const INTERNAL_KIND: &str = "internal_server_error";

const BODY_LOC: &str = "body";
const MODEL_ATTRIBUTES_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const EXTRA_MESSAGE: &str = "Extra inputs are not permitted";
const STRING_MESSAGE: &str = "Input should be a valid string";
const NUMBER_MESSAGE: &str = "Input should be a valid number";
const GREATER_THAN_OR_EQUAL_MESSAGE: &str = "Input should be greater than or equal to 0";
const REQUIRED_MESSAGE: &str = "Field required";
const JSON_DECODE_MESSAGE: &str = "JSON decode error";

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

// _raise_404_if_model_access_group_missing and the repository both hand back GroupDataError; only its HTTP form is a handled error.
pub fn data_failure(error: GroupDataError) -> BudgetRouteError {
    match error {
        GroupDataError::Http(failure) => BudgetRouteError::Http(failure),
        other @ (GroupDataError::ValueError { .. }
        | GroupDataError::Runtime { .. }
        | GroupDataError::Database(_)
        | GroupDataError::Catalog(_)
        | GroupDataError::Row(_)) => BudgetRouteError::Data(other),
    }
}

// validate_budget_duration raises HTTPException(400, detail={"error": message}); no other guard applies here
pub fn guard_failure(error: ManagementGuardError) -> BudgetRouteError {
    match error {
        ManagementGuardError::BudgetDuration { message, status } => {
            BudgetRouteError::Http(HttpFailure { status, message })
        }
        other @ (ManagementGuardError::NonFiniteSpend { .. }
        | ManagementGuardError::EmptyModelName
        | ManagementGuardError::ModelMaxBudget { .. }
        | ManagementGuardError::ModelBudgetDuration { .. }
        | ManagementGuardError::ModelRateLimit { .. }
        | ManagementGuardError::ServiceAccountAnalytics
        | ManagementGuardError::PassthroughRoutes { .. }
        | ManagementGuardError::PassthroughRoutesMetadata { .. }
        | ManagementGuardError::GuardrailsDisabled { .. }
        | ManagementGuardError::MetadataNotAnObject { .. }) => BudgetRouteError::Guard(other),
    }
}

pub fn issue(kind: &'static str, loc: Vec<String>, msg: &'static str) -> ValidationIssue {
    ValidationIssue { kind, loc, msg }
}

pub fn body_loc_issue(kind: &'static str, msg: &'static str) -> ValidationIssue {
    issue(kind, vec![BODY_LOC.to_owned()], msg)
}

pub fn field_issue(kind: &'static str, field: &str, msg: &'static str) -> ValidationIssue {
    issue(kind, vec![BODY_LOC.to_owned(), field.to_owned()], msg)
}

pub fn missing_body_issue() -> ValidationIssue {
    body_loc_issue("missing", REQUIRED_MESSAGE)
}

pub fn decode_issue() -> ValidationIssue {
    body_loc_issue("json_invalid", JSON_DECODE_MESSAGE)
}

pub fn model_attributes_issue() -> ValidationIssue {
    body_loc_issue("model_attributes_type", MODEL_ATTRIBUTES_MESSAGE)
}

pub fn string_issue(field: &str) -> ValidationIssue {
    field_issue("string_type", field, STRING_MESSAGE)
}

pub fn number_issue(field: &str) -> ValidationIssue {
    field_issue("float_type", field, NUMBER_MESSAGE)
}

pub fn greater_than_issue(field: &str) -> ValidationIssue {
    field_issue("greater_than_equal", field, GREATER_THAN_OR_EQUAL_MESSAGE)
}

pub fn extra_issue(field: &str) -> ValidationIssue {
    field_issue("extra_forbidden", field, EXTRA_MESSAGE)
}

impl BudgetRouteError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Data(_)
            | Self::Table(_)
            | Self::Guard(_)
            | Self::Reset(_)
            | Self::DuplicateBudgetId
            | Self::Unrepresentable
            | Self::MissingBudgetRow => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Http(failure) => failure.status,
        }
    }

    #[must_use]
    pub fn into_body(self) -> BudgetFailureBody {
        match self {
            Self::Validation(body) => BudgetFailureBody::Validation(body),
            Self::Http(failure) => BudgetFailureBody::Detail(DetailBody {
                detail: DetailError {
                    error: failure.message,
                },
            }),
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
