use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::key::Expiry;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_context_sources::sso::abbreviate_api_key;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::{EndUserParams, update_end_user_token};
use crate::budget_primitives::window_start::coerce_datetime;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::user_roles::UserRole;

use super::errors;
use super::request::{CachedSessionDependencies, CachedSessionRequest};

// litellm.constants.MINIMUM_CUSTOM_KEY_LENGTH, the default abbreviate_api_key uses
const MINIMUM_CUSTOM_KEY_LENGTH: i64 = 16;

#[must_use]
pub const fn is_proxy_admin(token: &UserAPIKeyAuth) -> bool {
    matches!(token.extra.user_role, Some(UserRole::ProxyAdmin))
}

#[must_use]
pub fn is_expired_key(failure: &AuthFailure) -> bool {
    matches!(
        failure,
        AuthFailure::Proxy { exception, .. }
            if exception.error_type == ProxyErrorTypes::ExpiredKey.to_string()
    )
}

pub fn check_presented_admin_expiry(
    token: &UserAPIKeyAuth,
    presented: &SecretString,
    now: DateTime<FixedOffset>,
) -> Result<(), Box<AuthFailure>> {
    if !is_proxy_admin(token) {
        return Ok(());
    }
    let Some(expires) = token.view.token.expires.as_ref() else {
        return Ok(());
    };
    let expiry_time = expiry_moment(expires)?;
    if expiry_time >= now {
        return Ok(());
    }
    let message = format!(
        "Authentication Error - Expired Key. Key Expiry time {} and current time {}",
        display_datetime(expiry_time),
        display_datetime(now)
    );
    let param = abbreviate_api_key(presented, MINIMUM_CUSTOM_KEY_LENGTH);
    Err(Box::new(errors::expired_key(&message, param)))
}

// LiteLLM's cached_session returns an accepted admin before the team refresh and the master compare
pub(super) async fn admit(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
    token: &mut UserAPIKeyAuth,
    params: &EndUserParams,
    object: Option<&LiteLLMEndUserTable>,
) -> Result<(), Box<AuthFailure>> {
    if let Err(failure) = check_presented_admin_expiry(token, request.api_key, request.now) {
        if is_expired_key(&failure) {
            deps.tokens.evict_key(request.api_key).await;
        }
        return Err(failure);
    }
    update_end_user_token(token, params);
    token.extra.parent_otel_span = request.parent_otel_span.cloned();
    if let Some(object) = object {
        token
            .extra
            .end_user_object_permission
            .clone_from(&object.object_permission);
    }
    Ok(())
}

// datetime.fromisoformat: an aware spelling keeps its offset, and a naive one becomes UTC
fn expiry_moment(expires: &Expiry) -> Result<DateTime<FixedOffset>, Box<AuthFailure>> {
    match expires {
        Expiry::DateTime(at) => Ok(*at),
        Expiry::Text(text) => coerce_datetime(Some(&JsonData::String(text.clone())))
            .ok_or_else(|| Box::new(errors::other(format!("Invalid isoformat string: '{text}'")))),
    }
}

// the f-string's datetime text: a space separator, microseconds only when nonzero, and a numeric offset
fn display_datetime(at: DateTime<FixedOffset>) -> String {
    let base = at.format("%Y-%m-%d %H:%M:%S").to_string();
    let micros = at.timestamp_subsec_micros();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    let offset = at.format("%:z");
    format!("{base}{fraction}{offset}")
}
