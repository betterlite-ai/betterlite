use std::collections::BTreeMap;

use axum::extract::Request;
use axum::http::header::CONTENT_LENGTH;
use betterlite_auth::saml_assertion::decode::{MAX_POST_BYTES, decode_saml_post};
use betterlite_auth::saml_assertion::error::SamlAssertionError;
use futures_util::StreamExt as _;

use super::error::AcsError;

// SAMLAuthHandler.read_acs_post_data: a declared length over the cap is refused unread, and the stream stops once it passes it
pub(super) async fn read_acs_post_data(
    request: Request,
) -> Result<BTreeMap<String, String>, AcsError> {
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok());
    if declared.is_some_and(declared_too_large) {
        return Err(AcsError::Assertion(SamlAssertionError::TooLarge));
    }
    let mut chunks = request.into_body().into_data_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = chunks.next().await {
        body.extend_from_slice(&chunk.map_err(AcsError::Body)?);
        if body.len() > MAX_POST_BYTES {
            return Err(AcsError::Assertion(SamlAssertionError::TooLarge));
        }
    }
    decode_saml_post(&body).map_err(AcsError::Assertion)
}

// declared.isdigit() and int(declared) > _SAML_MAX_POST_BYTES; a length past usize is past the cap too
fn declared_too_large(declared: &str) -> bool {
    !declared.is_empty()
        && declared.bytes().all(|byte| byte.is_ascii_digit())
        && declared
            .parse::<usize>()
            .ok()
            .is_none_or(|length| length > MAX_POST_BYTES)
}
