use std::str::Utf8Error;

use axum::http::HeaderValue;
use axum::http::header::ToStrError;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use thiserror::Error;

const BASIC_PREFIX: &str = "Basic ";

#[derive(Debug, Error)]
pub enum BasicAuthError {
    #[error("the Langfuse authorization header is missing")]
    Missing,
    #[error("the Langfuse authorization header is not readable text")]
    Text(#[source] ToStrError),
    #[error("the Langfuse authorization header is not valid Base64")]
    Decode(#[source] base64::DecodeError),
    #[error("the decoded Langfuse authorization header is not UTF-8")]
    Utf8(#[source] Utf8Error),
    #[error("the Langfuse authorization header has no piece after its first colon")]
    NoKey,
}

// the Langfuse secret key from the Basic value, assuming the key is passed as the second piece, as LiteLLM does
pub fn gateway_key(authorization: Option<&HeaderValue>) -> Result<String, BasicAuthError> {
    let Some(header) = authorization else {
        return Err(BasicAuthError::Missing);
    };
    let text = header.to_str().map_err(BasicAuthError::Text)?;
    let decoded = STANDARD
        .decode(text.replace(BASIC_PREFIX, "").as_bytes())
        .map_err(BasicAuthError::Decode)?;
    let credential =
        String::from_utf8(decoded).map_err(|error| BasicAuthError::Utf8(error.utf8_error()))?;
    credential
        .split(':')
        .nth(1)
        .map(str::to_owned)
        .ok_or(BasicAuthError::NoKey)
}

mod tests;
