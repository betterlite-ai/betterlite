use axum::http::StatusCode;
use betterlite_models::key_digest::hashing::hash_token;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::JwtMappingFailure;

pub const TOKEN_HASH_DETAIL: &str = "`token` must be the SHA-256 hash of a virtual key (64 lowercase hex characters). Pass the plaintext as `key` instead.";
pub const EXACTLY_ONE_IDENTIFIER: &str =
    "Provide exactly one of `key` (the plaintext virtual key) or `token` (its SHA-256 hash).";
pub const AT_MOST_ONE_IDENTIFIER: &str =
    "Provide at most one of `key` (the plaintext virtual key) or `token` (its SHA-256 hash).";

fn refusal(detail: &str) -> JwtMappingFailure {
    JwtMappingFailure {
        status: StatusCode::BAD_REQUEST,
        detail: detail.to_owned(),
    }
}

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
        return Err(refusal(TOKEN_HASH_DETAIL));
    }
    Ok(token.to_owned())
}

pub fn token_hash_for_create(
    key: Option<&SecretString>,
    token: Option<&str>,
) -> Result<String, JwtMappingFailure> {
    match (key, token) {
        (Some(plaintext), None) => Ok(hash_token(plaintext.expose_secret())),
        (None, Some(hash)) => validated_token_hash(hash),
        (Some(_), Some(_)) | (None, None) => Err(refusal(EXACTLY_ONE_IDENTIFIER)),
    }
}

pub fn token_hash_for_update(
    key: Option<&SecretString>,
    token: Option<&str>,
) -> Result<Option<String>, JwtMappingFailure> {
    if key.is_some() && token.is_some() {
        return Err(refusal(AT_MOST_ONE_IDENTIFIER));
    }
    if let Some(hash) = token {
        return Ok(Some(validated_token_hash(hash)?));
    }
    if let Some(plaintext) = key {
        return Ok(Some(hash_token(plaintext.expose_secret())));
    }
    Ok(None)
}
