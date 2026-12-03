use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::oauth_identity_binding::{BindingDenied, JsonFields};
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::mcp::oauth_routes::ports::FlowError;

// The upstream token endpoint's 2xx body: the RFC 6749 5.1 fields, or a body that is not a JSON object.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum TokenResponse {
    Fields(Box<TokenFields>),
    Other(IgnoredAny),
}

// The fields the flows read; provider_fields carries the rest for the token_validation rules.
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
    #[serde(flatten)]
    pub(crate) provider_fields: IndexMap<String, Json>,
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

impl TokenResponse {
    pub(crate) fn fields(&self) -> Option<&TokenFields> {
        match self {
            Self::Fields(fields) => Some(fields.as_ref()),
            Self::Other(_) => None,
        }
    }

    // The body the store and bridge ports read; a non-object body has no token fields at all.
    pub(crate) fn to_json(&self) -> Json {
        match self {
            Self::Fields(fields) => Json::Object(fields.wire_fields()),
            Self::Other(_) => Json::Null,
        }
    }

    // _validate_token_response reads every provider key, and a non-object body has none of them.
    pub(crate) fn validation_value(&self) -> JsonValue {
        match self {
            Self::Fields(fields) => stored_value(&Json::Object(fields.wire_fields())),
            Self::Other(_) => JsonValue::Null,
        }
    }
}

impl TokenFields {
    // The upstream object as the ports receive it: the modeled fields, then the provider's own keys.
    pub(crate) fn wire_fields(&self) -> IndexMap<String, Json> {
        let mut fields = IndexMap::new();
        if let Some(TokenText::Text(text)) = &self.access_token {
            fields.insert(
                "access_token".to_owned(),
                Json::Text(text.expose_secret().clone()),
            );
        }
        if let Some(TextValue::Text(text)) = &self.token_type {
            fields.insert("token_type".to_owned(), Json::Text(text.clone()));
        }
        if let Some(expires_in) = self.expires_in.as_ref().and_then(ExpiresIn::to_json) {
            fields.insert("expires_in".to_owned(), expires_in);
        }
        if let Some(TokenText::Text(text)) = &self.refresh_token {
            fields.insert(
                "refresh_token".to_owned(),
                Json::Text(text.expose_secret().clone()),
            );
        }
        if let Some(TextValue::Text(text)) = &self.scope {
            fields.insert("scope".to_owned(), Json::Text(text.clone()));
        }
        for (key, value) in &self.provider_fields {
            fields.insert(key.clone(), value.clone());
        }
        fields
    }

    // enforce_oauth_identity_binding reads the same keys off a plain map.
    pub(crate) fn json_fields(&self) -> JsonFields {
        let mut fields = JsonFields::new();
        for (key, value) in self.wire_fields() {
            fields.insert(key, stored_value(&value));
        }
        fields
    }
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
    pub(crate) fn to_json(&self) -> Option<Json> {
        match self {
            Self::Flag(flag) => Some(Json::Bool(*flag)),
            Self::Text(text) => Some(Json::Text(text.clone())),
            Self::Number(number) => Some(Json::Number(number.clone())),
            Self::Other(_) => None,
        }
    }

    // int(raw_expires): the integer value, a numeric text, or None where Python's int() raises.
    pub(crate) fn seconds(&self) -> Option<i64> {
        match self {
            Self::Number(number) => number.as_i64(),
            Self::Text(text) => text.trim().parse::<i64>().ok(),
            Self::Flag(_) | Self::Other(_) => None,
        }
    }
}

// The upstream body as the crates that compare and persist it read it.
pub(super) fn stored_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(stored_value).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), stored_value(value)))
                .collect(),
        ),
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
