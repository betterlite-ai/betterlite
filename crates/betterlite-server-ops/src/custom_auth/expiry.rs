use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::budget_primitives::window_start::coerce_datetime;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::Expiry;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use super::Failure;

const UNAUTHORIZED: i64 = 401;

// Check 2 of the post-custom sequence: an expiry exactly now still passes, one before it is rejected
pub fn check_expiry(
    expires: Option<&Expiry>,
    token: Option<&SecretString>,
    minimum_custom_key_length: i64,
    now: DateTime<FixedOffset>,
) -> Result<(), Failure> {
    let Some(expiry) = expires else {
        return Ok(());
    };
    let expiry_time = moment(expiry)?;
    if expiry_time >= now {
        return Ok(());
    }
    let param = token.map_or_else(String::new, |key| {
        abbreviate_api_key(key, minimum_custom_key_length)
    });
    Err(Box::new(AuthFailure::Proxy {
        exception: ProxyException::new(ProxyExceptionInit {
            message: format!(
                "Authentication Error - Expired Key. Key Expiry time {} and current time {}",
                display_datetime(expiry_time),
                display_datetime(now)
            ),
            error_type: ProxyErrorTypes::ExpiredKey.to_string(),
            param: Some(param),
            code: ExceptionCode::Status(UNAUTHORIZED),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
        invalid_virtual_key: false,
    }))
}

// datetime.fromisoformat: a naive timestamp assumes UTC, a fractional second keeps its microseconds
fn moment(expires: &Expiry) -> Result<DateTime<FixedOffset>, Failure> {
    match expires {
        Expiry::DateTime(at) => Ok(*at),
        Expiry::Text(text) => coerce_datetime(Some(&JsonData::String(text.clone())))
            .ok_or_else(|| Box::new(invalid_isoformat(text))),
    }
}

// a value Python's fromisoformat rejects reads like a plain exception and answers 401
fn invalid_isoformat(text: &str) -> AuthFailure {
    AuthFailure::Other {
        message: format!("Invalid isoformat string: '{text}'"),
        param: None,
    }
}

// str(datetime): a space separator, micros only when nonzero, and a numeric offset
fn display_datetime(at: DateTime<FixedOffset>) -> String {
    let micros = at.timestamp_subsec_micros();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!(
        "{}{fraction}{}",
        at.format("%Y-%m-%d %H:%M:%S"),
        at.format("%:z")
    )
}
