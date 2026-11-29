use std::collections::BTreeMap;
use std::error::Error;

use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_core::duration::error::DurationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::access_group_sync::key::KeySyncError;
use crate::key_access::error::KeyAccessError;
use crate::key_delegation::error::DelegationError;
use crate::key_fields::error::DecodeError;
use crate::key_limit_policy::error::KeyLimitError;
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_policy_fields::columns::ColumnError;
use crate::key_policy_fields::hooks::HookPolicyError;
use crate::key_reassignment::error::KeyReassignmentError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::team_access::error::TeamAccessError;

use super::writes::WriteError;

pub type BoxError = Box<dyn Error + Send + Sync>;

// get_new_token's caller-visible failures: the two 400s and the 403 carry {"error": message}
#[derive(Debug, Error)]
pub enum TokenError {
    #[error(
        "Custom API key values are disabled by your administrator. Keys must be auto-generated."
    )]
    CustomKeyDisabled,
    #[error(
        "New key must start with 'sk-'. This is to distinguish a key hash (used by litellm for logging / internal logic) from the actual key."
    )]
    MissingPrefix,
    #[error("New key must be at least {minimum} characters long.")]
    TooShort { minimum: i64 },
    #[error("the generated key length {length} is not a byte count")]
    GeneratedLength { length: i64 },
    #[error("the operating system's entropy source failed")]
    Random(#[source] getrandom::Error),
    #[error(transparent)]
    Policy(#[source] Box<KeyAccessError>),
}

pub struct HttpFailure {
    pub status: StatusCode,
    pub detail: JsonData,
}

impl TokenError {
    // the HTTPException get_new_token raises; an entropy or length failure is the route handler's 500
    #[must_use]
    pub fn http_failure(&self) -> Option<HttpFailure> {
        let status = match self {
            Self::CustomKeyDisabled => StatusCode::FORBIDDEN,
            Self::MissingPrefix | Self::TooShort { .. } => StatusCode::BAD_REQUEST,
            Self::GeneratedLength { .. } | Self::Random(_) | Self::Policy(_) => return None,
        };
        let detail = BTreeMap::from([(String::from("error"), JsonData::String(self.to_string()))]);
        Some(HttpFailure {
            status,
            detail: JsonData::Object(detail),
        })
    }
}

#[derive(Debug, Error)]
pub enum RotationError {
    #[error(transparent)]
    Ownership(#[from] DelegationError),
    #[error(transparent)]
    Limits(#[from] KeyLimitError),
    #[error(transparent)]
    Estimate(#[from] AuthLimitInputsError),
    #[error(transparent)]
    Budget(#[source] Box<KeyReassignmentError>),
    #[error(transparent)]
    Caller(#[from] TeamAccessError),
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error(transparent)]
    Hook(#[from] HookPolicyError),
    #[error(transparent)]
    Prepare(#[from] KeyPatchError),
    #[error(transparent)]
    Columns(#[from] ColumnError),
    #[error(transparent)]
    Alias(#[from] Box<ProxyException>),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Jwt(#[from] JwtError),
    #[error(transparent)]
    Groups(#[from] KeySyncError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Grace(#[from] DurationError),
    #[error(transparent)]
    Writes(#[from] WriteError),
    #[error("the rotated key update returned no row, so the response has no token")]
    MissingTokenId,
    #[error("the {effect} effect failed")]
    Effect {
        effect: &'static str,
        #[source]
        source: BoxError,
    },
}

impl RotationError {
    #[must_use]
    pub const fn effect(effect: &'static str, source: BoxError) -> Self {
        Self::Effect { effect, source }
    }
}
