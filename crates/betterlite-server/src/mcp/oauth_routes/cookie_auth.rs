use std::collections::{BTreeMap, VecDeque};

use axum::http::{HeaderMap, header};
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

pub const TOKEN_COOKIE: &str = "token";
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
            && claim_instant(value).is_none_or(|value| value > i128::from(instant))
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

// Starlette's request.cookies: every Cookie header, split at ';', each value unquoted like http.cookies
pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut cookies = BTreeMap::new();
    for value in headers.get_all(header::COOKIE) {
        let text: String = value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect();
        parse_cookie_header(&text, &mut cookies);
    }
    cookies.remove(TOKEN_COOKIE)
}

fn parse_cookie_header(header: &str, cookies: &mut BTreeMap<String, String>) {
    for chunk in header.split(';') {
        let (key, value) = match chunk.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => ("", chunk.trim()),
        };
        if !key.is_empty() || !value.is_empty() {
            cookies.insert(key.to_owned(), unquote(value));
        }
    }
}

// http.cookies._unquote: the value only loses its surrounding quotes when it has both
fn unquote(value: &str) -> String {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return value.to_owned();
    };
    let mut pending: VecDeque<char> = inner.chars().collect();
    let mut decoded = String::with_capacity(inner.len());
    while let Some(letter) = pending.pop_front() {
        if letter != '\\' {
            decoded.push(letter);
            continue;
        }
        let Some(first) = pending.pop_front() else {
            decoded.push(letter);
            break;
        };
        let second = pending.pop_front();
        let third = pending.pop_front();
        match second
            .zip(third)
            .and_then(|(second, third)| octal_escape(first, second, third))
        {
            Some(octal) => decoded.push(octal),
            None => {
                decoded.push(first);
                if let Some(third) = third {
                    pending.push_front(third);
                }
                if let Some(second) = second {
                    pending.push_front(second);
                }
            }
        }
    }
    decoded
}

// the \ooo form of _OctalPatt, whose first digit stays within 0-3
fn octal_escape(first: char, second: char, third: char) -> Option<char> {
    let first_digit = first.to_digit(8)?;
    if first_digit > 3 {
        return None;
    }
    let second_digit = second.to_digit(8)?;
    let third_digit = third.to_digit(8)?;
    let value = first_digit
        .checked_mul(64)?
        .checked_add(second_digit.checked_mul(8)?)?
        .checked_add(third_digit)?;
    char::from_u32(value)
}

mod tests;
