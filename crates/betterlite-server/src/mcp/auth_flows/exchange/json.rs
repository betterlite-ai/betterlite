use std::collections::BTreeMap;
use std::fmt;
use std::io::Error as IoError;

use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::{JsonValue, MAX_STORED_BYTES};
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::oauth_identity_binding::BindingDenied;
use betterlite_mcp::oauth_state::token_rules::{
    TokenValidationFailure, TokenValidationInput, TokenValidationValue,
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Number;

use crate::mcp::oauth_routes::ports::FlowError;

// The body keys betterlite models; every other key is a provider extension a validation rule may name.
const MODELED_KEYS: [&str; 6] = [
    "access_token",
    "id_token",
    "token_type",
    "expires_in",
    "refresh_token",
    "scope",
];

// The upstream token endpoint's modeled fields; a body that is not a JSON object has none of them.
#[derive(Clone, Deserialize)]
pub(crate) struct TokenFields {
    #[serde(default)]
    pub(crate) access_token: Option<TokenText>,
    #[serde(default)]
    pub(crate) id_token: Option<TokenText>,
    #[serde(default)]
    pub(crate) token_type: Option<TextValue>,
    #[serde(default)]
    pub(crate) expires_in: Option<ExpiresIn>,
    #[serde(default)]
    pub(crate) refresh_token: Option<TokenText>,
    #[serde(default)]
    pub(crate) scope: Option<TextValue>,
}

// The 2xx body in the shapes the flows read; tokens live only in the SecretString-backed typed fields.
pub(crate) struct UpstreamToken {
    pub(crate) fields: Option<TokenFields>,
    // The provider's own keys, which betterlite does not model, as the bounded stored-JSON value.
    #[expect(clippy::disallowed_types, reason = "MCP JSON passthrough")]
    provider_fields: BTreeMap<String, JsonValue>,
    pub(crate) mint: MintTokenResponse,
}

impl UpstreamToken {
    pub(crate) fn parse(body: &str) -> Result<Self, serde_json::Error> {
        if body.len() > MAX_STORED_BYTES {
            return Err(serde_json::Error::io(IoError::other(
                "the token response exceeds the stored size limit",
            )));
        }
        if !body.trim_start().starts_with('{') {
            // A non-object body has no field a rule can name; the parse still faults invalid JSON and bounds depth.
            serde_json::from_str::<JsonValue>(body)?;
            return Ok(Self {
                fields: None,
                provider_fields: BTreeMap::new(),
                mint: MintTokenResponse::Other(IgnoredAny),
            });
        }
        // a serde struct also reads a JSON array positionally, so the typed parse sits behind the object gate
        let fields = serde_json::from_str::<TokenFields>(body)?;
        let provider_fields = serde_json::from_str::<ProviderFields>(body)?.0;
        let mint = serde_json::from_str::<MintTokenResponse>(body)?;
        Ok(Self {
            fields: Some(fields),
            provider_fields,
            mint,
        })
    }

    pub(crate) fn validation_input(&self) -> TokenValidationInput<'_> {
        let fields = self.fields.as_ref();
        TokenValidationInput {
            access_token: fields
                .and_then(|fields| fields.access_token.as_ref().and_then(TokenText::secret)),
            refresh_token: fields
                .and_then(|fields| fields.refresh_token.as_ref().and_then(TokenText::secret)),
            id_token: fields
                .and_then(|fields| fields.id_token.as_ref().and_then(TokenText::secret)),
            token_type: fields.and_then(|fields| {
                fields
                    .token_type
                    .as_ref()
                    .and_then(TextValue::validation_text)
            }),
            scope: fields
                .and_then(|fields| fields.scope.as_ref().and_then(TextValue::validation_text)),
            expires_in: fields.and_then(|fields| {
                fields
                    .expires_in
                    .as_ref()
                    .and_then(ExpiresIn::validation_value)
            }),
            extensions: &self.provider_fields,
        }
    }
}

// The provider extension keys as bounded stored JSON; a modeled key's value is skipped unread.
struct ProviderFields(BTreeMap<String, JsonValue>);

// ast-grep-ignore: no-custom-serde
impl<'de> Deserialize<'de> for ProviderFields {
    // ast-grep-ignore: no-custom-serde
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(ProviderFieldsVisitor)
    }
}

struct ProviderFieldsVisitor;

// ast-grep-ignore: no-custom-serde
impl<'de> Visitor<'de> for ProviderFieldsVisitor {
    type Value = ProviderFields;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the token endpoint's JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<ProviderFields, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut fields = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            if MODELED_KEYS.contains(&key.as_str()) {
                map.next_value::<IgnoredAny>()?;
            } else {
                fields.insert(key, map.next_value::<JsonValue>()?);
            }
        }
        Ok(ProviderFields(fields))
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
    pub(crate) fn secret(&self) -> Option<&SecretString> {
        match self {
            Self::Text(text) => Some(text),
            Self::Other(_) => None,
        }
    }

    pub(crate) fn secret_non_empty(&self) -> Option<&SecretString> {
        match self {
            Self::Text(text) if !text.expose_secret().is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl TextValue {
    pub(crate) fn validation_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Other(_) => None,
        }
    }

    pub(crate) fn text_non_empty(&self) -> Option<&str> {
        match self {
            Self::Text(text) if !text.is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl ExpiresIn {
    pub(crate) fn validation_value(&self) -> Option<TokenValidationValue<'_>> {
        match self {
            Self::Flag(flag) => Some(TokenValidationValue::Bool(*flag)),
            Self::Text(text) => Some(TokenValidationValue::Text(text)),
            Self::Number(number) => Some(TokenValidationValue::Number(number)),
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
