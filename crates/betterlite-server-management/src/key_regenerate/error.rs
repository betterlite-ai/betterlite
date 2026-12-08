use std::collections::BTreeMap;

use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::team_access::error::TeamAccessError;

use super::ports::KeyRowError;
use crate::key_access::error::DetailShape;
use crate::key_delegation::error::DelegationError;
use crate::key_limit_policy::error::{KeyLimitError, Rejection};
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_reassignment::error::KeyReassignmentError;
use crate::key_rotation_write::error::{RotationError, TokenError};
use crate::team_parent_limits::error::RejectionDetail;

pub const NOT_AUTHORIZED: &str = "You are not authorized to regenerate this key";
pub const NO_KEY_PASSED: &str = "No key passed in.";
pub const NO_DATABASE: &str = "DB not connected. prisma_client is None";
pub const NEW_MASTER_REQUIRED: &str = "New master key is required.";
pub const REDACTED_KEY: &str = "[REDACTED]";

pub fn missing_key(key: &str) -> CaughtFailure {
    let shown = if key.contains("sk") {
        REDACTED_KEY
    } else {
        key
    };
    http_error(404, format!("Key {shown} not found."))
}

pub fn http_error(status: u16, message: String) -> CaughtFailure {
    CaughtFailure::Http {
        status,
        detail: DetailValue::Error(message),
    }
}

pub fn exception(message: String) -> CaughtFailure {
    CaughtFailure::Failure {
        class: "Exception",
        message,
    }
}

// get_team_object answers 404 for a missing and for an unreadable team; only a missing database is a plain exception
pub fn team_failure(error: &TeamLookupError) -> CaughtFailure {
    match error {
        TeamLookupError::NoDatabase | TeamLookupError::CacheRead(_) => exception(error.to_string()),
        TeamLookupError::NotInCache { .. }
        | TeamLookupError::TeamNotFound { .. }
        | TeamLookupError::TeamUnavailable { .. }
        | TeamLookupError::AliasNotFound { .. }
        | TeamLookupError::AliasAmbiguous { .. }
        | TeamLookupError::AliasFailure { .. } => http_error(404, error.to_string()),
    }
}

// TeamAccessError keeps its ProxyException for the 401 member checks and its string detail for the 403 gates.
pub fn team_access_failure(error: &TeamAccessError) -> CaughtFailure {
    if let Some(proxy) = error.proxy_exception() {
        return CaughtFailure::Proxy(Box::new(proxy));
    }
    match error {
        TeamAccessError::Denied
        | TeamAccessError::PersonalKeyGroups { .. }
        | TeamAccessError::GroupOptIn { .. } => CaughtFailure::Http {
            status: 403,
            detail: DetailValue::Text(error.to_string()),
        },
        TeamAccessError::TeamLookup(cause) => team_failure(cause),
        TeamAccessError::NotTeamMember { .. }
        | TeamAccessError::MemberRoute { .. }
        | TeamAccessError::UnknownPermission { .. }
        | TeamAccessError::OrgRoles(_)
        | TeamAccessError::Caller(_) => exception(error.to_string()),
    }
}

// The status and detail an HTTPException carried, keeping the {"error": ...} or string shape.
fn detail_failure(status: u16, detail: JsonData, fallback: &str) -> CaughtFailure {
    match detail {
        JsonData::Object(fields) => match fields.get("error") {
            Some(JsonData::String(text)) => CaughtFailure::Http {
                status,
                detail: DetailValue::Error(text.clone()),
            },
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => http_error(status, fallback.to_owned()),
        },
        JsonData::String(text) => CaughtFailure::Http {
            status,
            detail: DetailValue::Text(text),
        },
        JsonData::Null | JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) => {
            http_error(status, fallback.to_owned())
        }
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

// a key limit or budget error keeps its status and detail shape
fn shaped(message: &str, response: (Option<u16>, Option<DetailShape>)) -> CaughtFailure {
    let (status, shape) = response;
    match (status, shape) {
        (Some(code), Some(DetailShape::Text)) => CaughtFailure::Http {
            status: code,
            detail: DetailValue::Text(message.to_owned()),
        },
        (Some(code), Some(DetailShape::Error)) => http_error(code, message.to_owned()),
        (Some(_), None) | (None, _) => exception(message.to_owned()),
    }
}

impl From<RotationError> for CaughtFailure {
    fn from(error: RotationError) -> Self {
        match error {
            RotationError::Ownership(delegation) => CaughtFailure::from(delegation),
            RotationError::Limits(KeyLimitError::Rejected(rejection)) => detail_failure(
                rejection.status(),
                rejection_detail(&rejection),
                &rejection.to_string(),
            ),
            RotationError::Budget(budget) => shaped(&budget.to_string(), budget.response()),
            RotationError::Caller(access) => team_access_failure(&access),
            RotationError::Token(token) => token_failure(&token),
            RotationError::Hook(hook) => CaughtFailure::from(hook),
            RotationError::Prepare(patch) => CaughtFailure::from(patch),
            RotationError::Alias(proxy) => CaughtFailure::Proxy(proxy),
            RotationError::Permission(permission) => match permission.status_code() {
                Some(status) => http_error(u16::from(status), permission.to_string()),
                None => exception(permission.to_string()),
            },
            error @ RotationError::Estimate(AuthLimitInputsError::LimitOverflow { .. }) => {
                http_error(500, error.to_string())
            }
            error @ (RotationError::Estimate(AuthLimitInputsError::EstimateAdminOnly {
                ..
            })
            | RotationError::Estimate(AuthLimitInputsError::BatchLimitAdminOnly {
                ..
            })) => http_error(403, error.to_string()),
            other @ (RotationError::Limits(_)
            | RotationError::Columns(_)
            | RotationError::Jwt(_)
            | RotationError::Groups(_)
            | RotationError::Decode(_)
            | RotationError::Grace(_)
            | RotationError::Writes(_)
            | RotationError::MissingTokenId
            | RotationError::Effect { .. }) => exception(other.to_string()),
        }
    }
}

fn token_failure(token: &TokenError) -> CaughtFailure {
    match token.http_failure() {
        Some(failure) => {
            detail_failure(failure.status.as_u16(), failure.detail, &token.to_string())
        }
        None => exception(token.to_string()),
    }
}

impl From<KeyRowError> for CaughtFailure {
    fn from(error: KeyRowError) -> Self {
        exception(error.to_string())
    }
}

impl From<DecodeError> for CaughtFailure {
    fn from(error: DecodeError) -> Self {
        exception(error.to_string())
    }
}

impl From<TokenDecodeError> for CaughtFailure {
    fn from(error: TokenDecodeError) -> Self {
        exception(error.to_string())
    }
}

impl From<KeyReassignmentError> for CaughtFailure {
    fn from(error: KeyReassignmentError) -> Self {
        exception(error.to_string())
    }
}

impl From<ProxyException> for CaughtFailure {
    fn from(proxy: ProxyException) -> Self {
        Self::Proxy(Box::new(proxy))
    }
}
