use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;

use crate::key_persistence::error::KeyPersistenceError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::key_access::error::{DetailShape, KeyAccessError};
use betterlite_server_management::key_delegation::error::{DelegationDetail, DelegationError};
use betterlite_server_management::key_limit_policy::error::{KeyLimitError, Rejection};
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use betterlite_server_management::key_policy_fields::generate::GenerateError;
use betterlite_server_management::key_policy_fields::hooks::HookPolicyError;
use betterlite_server_management::key_policy_fields::unique_alias::AliasUniquenessError;
use betterlite_server_management::key_reassignment::error::KeyReassignmentError;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use betterlite_server_management::resource_delegation::denial::Denial;
use betterlite_server_management::resource_delegation::gates::GateError;
use betterlite_server_management::team_parent_limits::error::RejectionDetail;

// The failures _common_key_generation_helper raises or passes through, each keeping its source status.
#[derive(Debug, thiserror::Error)]
pub enum KeyCreateError {
    #[error(transparent)]
    Access(#[from] KeyAccessError),
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error(transparent)]
    Limits(#[from] KeyLimitError),
    #[error(transparent)]
    Delegation(#[from] DelegationError),
    #[error(transparent)]
    Estimate(#[from] AuthLimitInputsError),
    #[error(transparent)]
    Budget(#[from] Box<KeyReassignmentError>),
    #[error(transparent)]
    Policy(#[from] HookPolicyError),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Alias(#[from] Box<ProxyException>),
    #[error(transparent)]
    AliasUniqueness(#[from] AliasUniquenessError),
    #[error(transparent)]
    Persistence(#[from] KeyPersistenceError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    // an HTTPException the source raises inline, such as the custom-key format and delegation guards
    #[error("{message}")]
    Http {
        status: u16,
        detail: JsonData,
        message: String,
    },
    #[error("{message}")]
    Internal { message: String },
    #[error("{field} carries a value this component cannot store")]
    WrongType { field: &'static str },
    #[error("the soft-budget row came back without a budget_id")]
    MissingBudgetId,
}

impl KeyCreateError {
    // the status and detail LiteLLM's HTTPException carries; None keeps the failure type for the route mapper
    #[must_use]
    pub fn failure(&self) -> Option<(u16, JsonData)> {
        match self {
            Self::Access(error) => shaped(&error.to_string(), error.response()),
            Self::Guard(error) => error
                .status_code()
                .map(|status| (u16::from(status), error_detail(&error.to_string()))),
            Self::Limits(KeyLimitError::Rejected(rejection)) => {
                Some((rejection.status(), rejection_detail(rejection)))
            }
            Self::Delegation(error) => {
                let detail = match error.detail() {
                    DelegationDetail::Message(text) => JsonData::String(text),
                    DelegationDetail::Error(text) => error_detail(&text),
                };
                Some((u16::from(error.status_code()), detail))
            }
            Self::Estimate(error @ AuthLimitInputsError::LimitOverflow { .. }) => {
                Some((500, error_detail(&error.to_string())))
            }
            Self::Estimate(error) => Some((403, error_detail(&error.to_string()))),
            Self::Budget(error) => shaped(&error.to_string(), error.response()),
            Self::Policy(HookPolicyError::Denied { message }) => {
                Some((403, JsonData::String(message.clone())))
            }
            Self::Permission(error) => error
                .status_code()
                .map(|status| (u16::from(status), error_detail(&error.to_string()))),
            Self::Alias(error) => Some((400, error_detail(&error.to_string()))),
            Self::AliasUniqueness(AliasUniquenessError::Duplicate(error)) => {
                Some((400, error_detail(&error.to_string())))
            }
            Self::Persistence(error) => shaped(&error.to_string(), error.response()),
            Self::Limits(_)
            | Self::Policy(_)
            | Self::AliasUniqueness(AliasUniquenessError::Database(_))
            | Self::Decode(_)
            | Self::WrongType { .. } => None,
            Self::Http { status, detail, .. } => Some((*status, detail.clone())),
            Self::Internal { message } => Some((500, error_detail(message))),
            Self::MissingBudgetId => Some((500, error_detail(&self.to_string()))),
        }
    }

    #[must_use]
    pub fn response(&self) -> (Option<u16>, Option<DetailShape>) {
        match self.failure() {
            Some((status, detail)) => (Some(status), Some(shape_of(&detail))),
            None => (None, None),
        }
    }

    #[must_use]
    pub fn http(status: u16, message: String) -> Self {
        let detail = error_detail(&message);
        Self::Http {
            status,
            detail,
            message,
        }
    }

    #[must_use]
    pub fn text(status: u16, detail: String) -> Self {
        Self::Http {
            status,
            detail: JsonData::String(detail.clone()),
            message: detail,
        }
    }
}

// a table failure is a fault inside the proxy, so it keeps no caller status and surfaces as a 500
impl From<TableError> for KeyCreateError {
    fn from(error: TableError) -> Self {
        Self::Internal {
            message: error.to_string(),
        }
    }
}

const fn shape_of(detail: &JsonData) -> DetailShape {
    match detail {
        JsonData::String(_) => DetailShape::Text,
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => DetailShape::Error,
    }
}

fn error_detail(message: &str) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "error".to_owned(),
        JsonData::String(message.to_owned()),
    )]))
}

fn rejection_detail(rejection: &Rejection) -> JsonData {
    match rejection.detail() {
        RejectionDetail::Error { error } => error_detail(&error),
        RejectionDetail::Text(text) => JsonData::String(text),
    }
}

fn shaped(message: &str, response: (Option<u16>, Option<DetailShape>)) -> Option<(u16, JsonData)> {
    let (status, shape) = response;
    let code = status?;
    let detail = match shape {
        Some(DetailShape::Text) => JsonData::String(message.to_owned()),
        Some(DetailShape::Error) => error_detail(message),
        None => return None,
    };
    Some((code, detail))
}

// a generate policy request is built only after the hook proved to be a coroutine, so this runs inside the closure
pub(super) fn policy_failure(error: GenerateError) -> DecodeError {
    match error {
        GenerateError::Decode(decode) => decode,
        other @ (GenerateError::Column(_) | GenerateError::Clock(_)) => {
            DecodeError::Document(serde_json::Error::io(IoError::other(other.to_string())))
        }
    }
}

pub(super) fn gate_failure(error: GateError) -> KeyCreateError {
    match error {
        GateError::Denied(denial) => KeyCreateError::http(Denial::STATUS_CODE, denial.detail),
        GateError::Requested(cause) => KeyCreateError::Internal {
            message: cause.to_string(),
        },
    }
}

// A ProxyException keeps its wire type, param and code through LiteLLM's catch; everything else becomes an HTTPException.
impl From<KeyCreateError> for CaughtFailure {
    fn from(error: KeyCreateError) -> Self {
        match error {
            KeyCreateError::Access(access) => Self::from(access),
            KeyCreateError::Guard(guard) => Self::from(guard),
            KeyCreateError::Delegation(delegation) => Self::from(delegation),
            KeyCreateError::Policy(policy) => Self::from(policy),
            KeyCreateError::Alias(proxy) => Self::Proxy(proxy),
            KeyCreateError::AliasUniqueness(AliasUniquenessError::Duplicate(proxy)) => {
                Self::Proxy(proxy)
            }
            other @ (KeyCreateError::Limits(_)
            | KeyCreateError::Estimate(_)
            | KeyCreateError::Budget(_)
            | KeyCreateError::Permission(_)
            | KeyCreateError::AliasUniqueness(AliasUniquenessError::Database(_))
            | KeyCreateError::Persistence(_)
            | KeyCreateError::Decode(_)
            | KeyCreateError::Http { .. }
            | KeyCreateError::Internal { .. }
            | KeyCreateError::WrongType { .. }
            | KeyCreateError::MissingBudgetId) => status_failure(&other),
        }
    }
}

fn status_failure(error: &KeyCreateError) -> CaughtFailure {
    match error.failure() {
        Some((status, detail)) => CaughtFailure::Http {
            status,
            detail: detail_value(detail, &error.to_string()),
        },
        None => CaughtFailure::Failure {
            class: "Exception",
            message: error.to_string(),
        },
    }
}

// The detail is the HTTPException's string or its {"error": message} mapping; anything else keeps the message B773 built.
fn detail_value(detail: JsonData, fallback: &str) -> DetailValue {
    match detail {
        JsonData::Object(fields) => match fields.get("error") {
            Some(JsonData::String(text)) => DetailValue::Error(text.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => DetailValue::Error(fallback.to_owned()),
        },
        JsonData::String(text) => DetailValue::Text(text),
        JsonData::Null | JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) => {
            DetailValue::Error(fallback.to_owned())
        }
    }
}
