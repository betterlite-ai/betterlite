use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::batch_limit_descriptors::{BatchLimitError, input::BatchLimitPrincipal};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_rate_limit::fail_closed::RateLimitUnverifiableError;
use betterlite_rate_limit::request_scopes::key_scopes::KeyScopesError;
use betterlite_rate_limit::settlement_and_rollback::SettlementError;
use std::collections::BTreeMap;
use std::convert::Infallible;
pub mod cache;
pub mod files;
pub mod inputs;
pub mod limiter;
pub mod stash;
#[derive(Debug, thiserror::Error)]
pub enum LimiterPortError {
    #[error(transparent)]
    Scopes(#[from] KeyScopesError),
    #[error(transparent)]
    Settlement(#[from] SettlementError),
    #[error("the batch limit descriptor service failed")]
    Descriptors(#[source] Box<BatchLimitError<LimiterPortError, Infallible>>),
    #[error("the batch counter limiter returned an unexpected answer")]
    UnexpectedAnswer,
    #[error("the batch counter limiter returned the unknown code `{0}`")]
    UnknownCode(String),
    #[error("the batch caller could not be serialized")]
    Principal(#[source] serde_json::Error),
}
impl LimiterPortError {
    #[must_use]
    pub fn unverifiable(&self) -> Option<&RateLimitUnverifiableError> {
        if let Self::Settlement(SettlementError::Unverifiable(error)) = self {
            return Some(error);
        }
        let Self::Descriptors(error) = self else {
            return None;
        };
        if let BatchLimitError::Limits(inner) = error.as_ref() {
            return inner.unverifiable();
        }
        None
    }
}
#[must_use]
pub fn principal_from_auth(auth: &UserAPIKeyAuth) -> Result<BatchLimitPrincipal, LimiterPortError> {
    let text = serde_json::to_string(auth).map_err(LimiterPortError::Principal)?;
    let mut fields: BTreeMap<String, JsonData> =
        serde_json::from_str(&text).map_err(LimiterPortError::Principal)?;
    fields.retain(|_, value| !matches!(value, JsonData::Null));
    Ok(BatchLimitPrincipal(fields))
}
