use std::collections::BTreeMap;
use std::fmt;
use std::io::Error as IoError;

use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::{JsonValue, MAX_STORED_BYTES};
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::oauth_identity_binding::{BindingDenied, JsonFields};
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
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

// The 2xx body in the shapes the flows read: the typed fields, the provider extensions a validation
// rule may name, and the mint input. The tokens live only in the SecretString-backed typed fields.
pub(crate) struct UpstreamToken {
    pub(crate) fields: Option<TokenFields>,
    // The provider's own keys, which betterlite does not model, as the bounded stored-JSON value.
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
            // A non-object body has no field a rule can name; the stored-JSON parse still faults
            // invalid JSON and bounds the value's depth.
            serde_json::from_str::<JsonValue>(body)?;
            return Ok(Self {
                fields: None,
                provider_fields: BTreeMap::new(),
                mint: MintTokenResponse::Other(IgnoredAny),
            });
        }
        // a serde struct also reads a JSON array positionally, so the typed parse sits behind the object gate
        let fields = serde_json::from_str::<TokenFields>(body)?;
        let provider_fields = extension_fields(body)?;
        let mint = serde_json::from_str::<MintTokenResponse>(body)?;
        Ok(Self {
            fields: Some(fields),
            provider_fields,
            mint,
        })
    }

    // _validate_token_response's input: the provider extensions plus the modeled non-secret
    // fields a rule may name. The tokens stay SecretString and never enter it.
    pub(crate) fn validation_input(&self) -> JsonValue {
        let Some(fields) = self.fields.as_ref() else {
            return JsonValue::Null;
        };
        let mut view = self.provider_fields.clone();
        if let Some(TextValue::Text(text)) = &fields.token_type {
            view.insert("token_type".to_owned(), JsonValue::String(text.clone()));
        }
        if let Some(TextValue::Text(text)) = &fields.scope {
            view.insert("scope".to_owned(), JsonValue::String(text.clone()));
        }
        if let Some(value) = fields.expires_in.as_ref().and_then(expires_in_value) {
            view.insert("expires_in".to_owned(), value);
        }
        JsonValue::Object(view)
    }
}

impl TokenFields {
    // The identity binding port reads only id_token from the response, so only id_token is handed over.
    pub(crate) fn binding_fields(&self) -> JsonFields {
        let mut fields = JsonFields::new();
        if let Some(id_token) = self.id_token.as_ref().and_then(TokenText::secret_non_empty) {
            fields.insert(
                "id_token".to_owned(),
                JsonValue::String(id_token.expose_secret().clone()),
            );
        }
        fields
    }
}

// The body's provider extension keys, each the bounded stored-JSON value. A modeled key's value is
// skipped unread, so a token's text never becomes a plain string on the way to the validation view.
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

fn extension_fields(body: &str) -> Result<BTreeMap<String, JsonValue>, serde_json::Error> {
    Ok(serde_json::from_str::<ProviderFields>(body)?.0)
}

fn expires_in_value(value: &ExpiresIn) -> Option<JsonValue> {
    match value {
        ExpiresIn::Flag(flag) => Some(JsonValue::Bool(*flag)),
        ExpiresIn::Text(text) => Some(JsonValue::String(text.clone())),
        ExpiresIn::Number(number) => Some(JsonValue::Number(number.clone())),
        ExpiresIn::Other(_) => None,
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
