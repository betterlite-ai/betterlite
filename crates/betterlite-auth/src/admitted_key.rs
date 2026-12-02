use crate::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::key::Expiry;
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;

mod tests;

pub struct KeyIdentity<'key> {
    pub token_hash: Option<&'key str>,
    pub user_id: Option<&'key str>,
    pub mcp_admitted_user_subject: bool,
}

#[must_use]
pub fn admitted_key_is_active(key: &UserAPIKeyAuth, now: DateTime<Utc>) -> bool {
    if key.view.token.blocked.is_some_and(|blocked| blocked.0) {
        return false;
    }
    match &key.view.token.expires {
        None => true,
        Some(Expiry::DateTime(expiry)) => *expiry >= now,
        Some(Expiry::Text(text)) => decode_billed_at(text).is_some_and(|expiry| expiry >= now),
    }
}

#[must_use]
pub fn key_identity(key: &UserAPIKeyAuth) -> KeyIdentity<'_> {
    KeyIdentity {
        token_hash: key
            .view
            .token
            .token
            .as_ref()
            .map(|secret| secret.expose_secret()),
        user_id: key.view.token.user_id.as_deref(),
        mcp_admitted_user_subject: key.extra.mcp_access.mcp_admitted_user_subject,
    }
}

// ast-grep-ignore: no-one-line-functions - required cross-crate setter for the crate-private reservation
pub fn clear_budget_reservation(key: &mut UserAPIKeyAuth) {
    key.extra.budget_reservation = None;
}
