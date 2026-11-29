use axum::http::{HeaderMap, header};
use betterlite_mcp::session_admission::cookie::session_token_cookie;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

const LOGIN_METHODS: [&str; 2] = ["sso", "username_password"];

#[must_use]
// PyJWT's decode with exp and aud off: the login cookie's key, with nbf and iat still checked against now
pub fn decode_session_cookie(
    token: &str,
    master_key: &SecretString,
    now: DateTime<Utc>,
) -> Option<String> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    validation.validate_nbf = true;
    validation.validate_aud = false;
    validation.leeway = 0;
    let key = DecodingKey::from_secret(master_key.expose_secret().as_bytes());
    let decoded = decode::<Json>(token, &key, &validation).ok()?.claims;
    let Json::Object(claims) = decoded else {
        return None;
    };
    login_key(&claims, now.timestamp())
}

// the login claims: a method, string sub and jti, an nbf or iat not after now, and the key
fn login_key(claims: &IndexMap<String, Json>, instant: i64) -> Option<String> {
    let method_claim = claims.get("login_method")?;
    let Json::Text(login_method) = method_claim else {
        return None;
    };
    if !LOGIN_METHODS.contains(&login_method.as_str()) {
        return None;
    }
    // PyJWT still checks the string type of sub and jti when exp and aud checking is off
    for claim in ["sub", "jti"] {
        if let Some(value) = claims.get(claim)
            && !matches!(value, Json::Text(_))
        {
            return None;
        }
    }
    for claim in ["nbf", "iat"] {
        if let Some(value) = claims.get(claim)
            && claim_instant(value).is_none_or(|stamp| stamp > i128::from(instant))
        {
            return None;
        }
    }
    let key_claim = claims.get("key")?;
    if let Json::Text(key) = key_claim
        && !key.is_empty()
    {
        return Some(key.clone());
    }
    None
}

// PyJWT's int() of the claim: an integer passes, and a value int() cannot read fails the decode
fn claim_instant(claim: &Json) -> Option<i128> {
    match claim {
        Json::Number(number) => number_instant(number),
        Json::Text(text) => text.trim().parse::<i128>().ok(),
        Json::Bool(value) => Some(i128::from(u8::from(*value))),
        Json::Null | Json::List(_) | Json::Object(_) => None,
    }
}

fn number_instant(number: &Number) -> Option<i128> {
    if let Some(value) = number.as_i64() {
        return Some(i128::from(value));
    }
    if let Some(value) = number.as_u64() {
        return Some(i128::from(value));
    }
    None
}

// Starlette's request.cookies: every Cookie header latin-1 decoded, each unquoted like http.cookies
pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut token: Option<String> = None;
    for value in headers.get_all(header::COOKIE) {
        let text: String = value.as_bytes().iter().copied().map(char::from).collect();
        token = session_token_cookie(Some(text.as_str())).or(token);
    }
    token
}

mod tests;
