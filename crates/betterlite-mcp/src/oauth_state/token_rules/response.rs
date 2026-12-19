use std::collections::BTreeMap;
use std::fmt;
use std::io::Error as IoError;

use betterlite_db::mcp_stored_contracts::{JsonValue, MAX_STORED_BYTES};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Number;

use super::TokenValidationInput;
use super::TokenValidationValue;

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
pub struct TokenFields {
    #[serde(default)]
    pub access_token: Option<TokenText>,
    #[serde(default)]
    pub id_token: Option<TokenText>,
    #[serde(default)]
    pub token_type: Option<TextValue>,
    #[serde(default)]
    pub expires_in: Option<ExpiresIn>,
    #[serde(default)]
    pub refresh_token: Option<TokenText>,
    #[serde(default)]
    pub scope: Option<TextValue>,
}

pub struct ParsedTokenResponse {
    pub fields: Option<TokenFields>,
    pub extensions: BTreeMap<String, JsonValue>,
}

pub fn parse_token_response(body: &str) -> Result<ParsedTokenResponse, serde_json::Error> {
    if body.len() > MAX_STORED_BYTES {
        return Err(serde_json::Error::io(IoError::other(
            "the token response exceeds the stored size limit",
        )));
    }
    if !body.trim_start().starts_with('{') {
        // A non-object body has no field a rule can name; parsing still bounds depth and validates JSON.
        serde_json::from_str::<JsonValue>(body)?;
        return Ok(ParsedTokenResponse {
            fields: None,
            extensions: BTreeMap::new(),
        });
    }
    // A serde struct also reads a JSON array positionally, so the typed parse sits behind the object gate.
    let fields = serde_json::from_str::<TokenFields>(body)?;
    let provider_fields = serde_json::from_str::<ProviderFields>(body)?.0;
    Ok(ParsedTokenResponse {
        fields: Some(fields),
        extensions: provider_fields,
    })
}

impl ParsedTokenResponse {
    #[must_use]
    pub fn validation_input(&self) -> TokenValidationInput<'_> {
        let modeled_fields = self.fields.as_ref();
        TokenValidationInput {
            access_token: modeled_fields.and_then(|token_fields| {
                token_fields
                    .access_token
                    .as_ref()
                    .and_then(TokenText::secret)
            }),
            refresh_token: modeled_fields.and_then(|token_fields| {
                token_fields
                    .refresh_token
                    .as_ref()
                    .and_then(TokenText::secret)
            }),
            id_token: modeled_fields.and_then(|token_fields| {
                token_fields.id_token.as_ref().and_then(TokenText::secret)
            }),
            token_type: modeled_fields.and_then(|token_fields| {
                token_fields
                    .token_type
                    .as_ref()
                    .and_then(TextValue::validation_text)
            }),
            scope: modeled_fields.and_then(|token_fields| {
                token_fields
                    .scope
                    .as_ref()
                    .and_then(TextValue::validation_text)
            }),
            expires_in: modeled_fields.and_then(|token_fields| {
                token_fields
                    .expires_in
                    .as_ref()
                    .and_then(ExpiresIn::validation_value)
            }),
            extensions: &self.extensions,
        }
    }
}

// Provider extension keys as bounded stored JSON; a modeled key's value is skipped unread.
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

// A bearer or refresh token: text stays a SecretString; any other JSON type is not a token.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TokenText {
    Text(SecretString),
    Other(IgnoredAny),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TextValue {
    Text(String),
    Other(IgnoredAny),
}

// expires_in as LiteLLM's int(raw_expires) reads it; the plain reply echoes the original value.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ExpiresIn {
    Flag(bool),
    Text(String),
    Number(Number),
    Other(IgnoredAny),
}

impl TokenText {
    #[must_use]
    pub const fn secret(&self) -> Option<&SecretString> {
        match self {
            Self::Text(text) => Some(text),
            Self::Other(_) => None,
        }
    }

    #[must_use]
    pub fn secret_non_empty(&self) -> Option<&SecretString> {
        match self {
            Self::Text(text) if !text.expose_secret().is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl TextValue {
    #[must_use]
    pub fn validation_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Other(_) => None,
        }
    }

    #[must_use]
    pub fn text_non_empty(&self) -> Option<&str> {
        match self {
            Self::Text(text) if !text.is_empty() => Some(text),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

impl ExpiresIn {
    #[must_use]
    pub fn validation_value(&self) -> Option<TokenValidationValue<'_>> {
        match self {
            Self::Flag(flag) => Some(TokenValidationValue::Bool(*flag)),
            Self::Text(text) => Some(TokenValidationValue::Text(text)),
            Self::Number(number) => Some(TokenValidationValue::Number(number)),
            Self::Other(_) => None,
        }
    }

    // int(raw_expires): integer value, numeric text, or None where Python's int() raises.
    #[must_use]
    pub fn seconds(&self) -> Option<i64> {
        match self {
            Self::Number(number) => number.as_i64(),
            Self::Text(text) => text.trim().parse::<i64>().ok(),
            Self::Flag(_) | Self::Other(_) => None,
        }
    }
}

mod tests;
