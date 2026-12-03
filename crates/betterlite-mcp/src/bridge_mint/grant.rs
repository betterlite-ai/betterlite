use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, de::IgnoredAny};
use thiserror::Error;

use super::lifetime::{LifetimeValue, UpstreamLifetime, classify_upstream_lifetime};
use crate::envelope::{RefreshCredential, UpstreamTokenGrant};

mod tests;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TokenResponse {
    Fields(Box<TokenFields>),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
pub struct TokenFields {
    pub access_token: Option<TokenText>,
    pub token_type: Option<TextValue>,
    pub scope: Option<TextValue>,
    pub refresh_token: Option<TokenText>,
    pub expires_in: Option<LifetimeValue>,
    pub refresh_expires_in: Option<LifetimeValue>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TokenText {
    Text(SecretString),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TextValue {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum UpstreamGrantRejection {
    #[error("no usable access token")]
    NoAccessToken,
    #[error("upstream access token expired")]
    ExpiredLifetime,
}

pub fn grant_from_token_response(
    response: &TokenResponse,
) -> Result<UpstreamTokenGrant, UpstreamGrantRejection> {
    let TokenResponse::Fields(fields) = response else {
        return Err(UpstreamGrantRejection::NoAccessToken);
    };
    let access_token = nonempty_token(fields.access_token.as_ref())
        .ok_or(UpstreamGrantRejection::NoAccessToken)?;
    let expires_in = match classify_upstream_lifetime(fields.expires_in.as_ref()) {
        UpstreamLifetime::Expired => return Err(UpstreamGrantRejection::ExpiredLifetime),
        UpstreamLifetime::Unspecified => None,
        UpstreamLifetime::Seconds(seconds) => Some(seconds),
    };
    Ok(UpstreamTokenGrant {
        access_token: access_token.clone(),
        token_type: nonempty_text(fields.token_type.as_ref())
            .unwrap_or("Bearer")
            .to_owned(),
        refresh_token: None,
        scope: nonempty_text(fields.scope.as_ref()).map(str::to_owned),
        expires_in,
    })
}

#[must_use]
pub fn upstream_refresh_credential(response: &TokenResponse) -> Option<RefreshCredential> {
    let TokenResponse::Fields(fields) = response else {
        return None;
    };
    let refresh_token = nonempty_token(fields.refresh_token.as_ref())?;
    let expires_in = match classify_upstream_lifetime(fields.refresh_expires_in.as_ref()) {
        UpstreamLifetime::Expired => return None,
        UpstreamLifetime::Unspecified => None,
        UpstreamLifetime::Seconds(seconds) => Some(seconds),
    };
    Some(RefreshCredential {
        refresh_token: refresh_token.clone(),
        scope: nonempty_text(fields.scope.as_ref()).map(str::to_owned),
        expires_in,
    })
}

fn nonempty_token(value: Option<&TokenText>) -> Option<&SecretString> {
    match value {
        Some(TokenText::Text(text)) if !text.expose_secret().is_empty() => Some(text),
        Some(TokenText::Text(_) | TokenText::Other(_)) | None => None,
    }
}

fn nonempty_text(value: Option<&TextValue>) -> Option<&str> {
    match value {
        Some(TextValue::Text(text)) if !text.is_empty() => Some(text),
        Some(TextValue::Text(_) | TextValue::Other(_)) | None => None,
    }
}
