use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::oauth_identity_binding::BindingDenied;
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::mcp::oauth_routes::ports::FlowError;

// The upstream token endpoint's modeled fields; a body that is not a JSON object has none of them.
#[derive(Clone, Deserialize)]
pub(crate) struct TokenFields {
    #[serde(default)]
    pub(crate) access_token: Option<TokenText>,
    #[serde(default)]
    pub(crate) token_type: Option<TextValue>,
    #[serde(default)]
    pub(crate) expires_in: Option<ExpiresIn>,
    #[serde(default)]
    pub(crate) refresh_token: Option<TokenText>,
    #[serde(default)]
    pub(crate) scope: Option<TextValue>,
}

// The 2xx body in the three shapes the flows read: typed fields, the whole body as stored JSON, the mint input.
pub(crate) struct UpstreamToken {
    pub(crate) fields: Option<TokenFields>,
    pub(crate) raw: JsonValue,
    pub(crate) mint: MintTokenResponse,
}

impl UpstreamToken {
    pub(crate) fn parse(body: &str) -> Result<Self, serde_json::Error> {
        let raw = serde_json::from_str::<JsonValue>(body)?;
        let (fields, mint) = match &raw {
            JsonValue::Object(_) => {
                // a serde struct also reads a JSON array positionally, so the field parse needs the object gate
                let fields = serde_json::from_str::<TokenFields>(body)?;
                let mint = serde_json::from_str::<MintTokenResponse>(body)?;
                (Some(fields), mint)
            }
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_) => (None, MintTokenResponse::Other(IgnoredAny)),
        };
        Ok(Self { fields, raw, mint })
    }
}

// A bearer or refresh token: a text stays a SecretString, any other JSON type is not a token.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum TokenText {
    Text(SecretString),
    Other(IgnoredAny),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum TextValue {
    Text(String),
    Other(IgnoredAny),
}

// expires_in as LiteLLM's int(raw_expires) reads it; the plain reply echoes the value it was sent.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum ExpiresIn {
    Flag(bool),
    Text(String),
    Number(Number),
    Other(IgnoredAny),
}

impl TokenText {
    pub(crate) fn secret_non_empty(&self) -> Option<&SecretString> {
        match self {
            Self::Text(text) if !text.expose_secret().is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl TextValue {
    pub(crate) fn text_non_empty(&self) -> Option<&str> {
        match self {
            Self::Text(text) if !text.is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl ExpiresIn {
    // int(raw_expires): the integer value, a numeric text, or None where Python's int() raises.
    pub(crate) fn seconds(&self) -> Option<i64> {
        match self {
            Self::Number(number) => number.as_i64(),
            Self::Text(text) => text.trim().parse::<i64>().ok(),
            Self::Flag(_) | Self::Other(_) => None,
        }
    }
}

// _validate_token_response's 403 detail (L595-L615).
pub(super) fn validation_rejection(failure: TokenValidationFailure) -> FlowError {
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text("token_validation_failed".to_owned()),
    );
    detail.insert("server_id".to_owned(), Json::Text(failure.server_id));
    detail.insert("field".to_owned(), Json::Text(failure.field));
    detail.insert("message".to_owned(), Json::Text(failure.message));
    FlowError {
        status: StatusCode::FORBIDDEN,
        detail: Json::Object(detail),
    }
}

// B10066's five-key detail: the identity-binding refusal reaches the client with nothing stored.
pub(super) fn binding_rejection(denied: BindingDenied) -> FlowError {
    let denial = denied.detail();
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text(denial.error.as_str().to_owned()),
    );
    detail.insert(
        "error_description".to_owned(),
        Json::Text(denial.error_description.to_owned()),
    );
    detail.insert(
        "server_id".to_owned(),
        Json::Text(denial.server_id.to_owned()),
    );
    detail.insert(
        "credential_owner".to_owned(),
        Json::Text(denial.credential_owner.to_owned()),
    );
    detail.insert(
        "credential_stored".to_owned(),
        Json::Bool(denial.credential_stored),
    );
    FlowError {
        status: denied.status(),
        detail: Json::Object(detail),
    }
}

mod tests;
