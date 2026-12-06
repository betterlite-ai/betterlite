use axum::http::StatusCode;
use betterlite_models::key_digest::hashing::hash_token;

use super::error::JwtMappingFailure;

pub const TOKEN_HASH_DETAIL: &str = "`token` must be the SHA-256 hash of a virtual key (64 lowercase hex characters). Pass the plaintext as `key` instead.";
pub const EXACTLY_ONE_IDENTIFIER: &str =
    "Provide exactly one of `key` (the plaintext virtual key) or `token` (its SHA-256 hash).";
pub const AT_MOST_ONE_IDENTIFIER: &str =
    "Provide at most one of `key` (the plaintext virtual key) or `token` (its SHA-256 hash).";

fn is_token_hash(text: &str) -> bool {
    if text.len() != 64 {
        return false;
    }
    for byte in text.bytes() {
        let lower_hex = byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        if !lower_hex {
            return false;
        }
    }
    true
}

pub fn validated_token_hash(token: &str) -> Result<String, JwtMappingFailure> {
    if !is_token_hash(token) {
        return Err(JwtMappingFailure {
            status: StatusCode::BAD_REQUEST,
            detail: TOKEN_HASH_DETAIL.to_owned(),
        });
    }
    Ok(token.to_owned())
}

pub fn token_hash_for_create(
    key: Option<&str>,
    token: Option<&str>,
) -> Result<String, JwtMappingFailure> {
    match (key, token) {
        (Some(_), Some(_)) => Err(JwtMappingFailure {
            status: StatusCode::BAD_REQUEST,
            detail: EXACTLY_ONE_IDENTIFIER.to_owned(),
        }),
        (None, Some(token)) => validated_token_hash(token),
        (Some(key), None) => Ok(hash_token(key)),
        (None, None) => Err(JwtMappingFailure {
            status: StatusCode::BAD_REQUEST,
            detail: EXACTLY_ONE_IDENTIFIER.to_owned(),
        }),
    }
}

pub fn token_hash_for_update(
    key: Option<&str>,
    token: Option<&str>,
) -> Result<Option<String>, JwtMappingFailure> {
    match (key, token) {
        (Some(_), Some(_)) => Err(JwtMappingFailure {
            status: StatusCode::BAD_REQUEST,
            detail: AT_MOST_ONE_IDENTIFIER.to_owned(),
        }),
        (None, Some(token)) => Ok(Some(validated_token_hash(token)?)),
        (Some(key), None) => Ok(Some(hash_token(key))),
        (None, None) => Ok(None),
    }
}
