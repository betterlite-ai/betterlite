use std::fmt;
use std::io::Error as IoError;

use betterlite_models::decisions::{Extra, Json};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize as _;
use serde::de::Error as _;
use serde::ser::{SerializeMap as _, Serializer};
use serde_json::Value;

use crate::chat::{ChatRequest, RequestError};
use crate::embedding::{EmbeddingRequest, EncodingFormat};
use crate::openai_base_config::Headers;

mod tests;

pub type HeaderEntries = IndexMap<String, String>;

// The proxy-only routing override LiteLLM pops before provider dispatch; the untrusted root controls it strips live in betterlite-core's UNTRUSTED_ROOT_CONTROL_FIELDS.
pub const ROUTER_SETTINGS_OVERRIDE_FIELD: &str = "router_settings_override";

// LiteLLM reads these request keys itself and never forwards them; a request destination stays B052's 400
const LITELLM_REQUEST_KEYS: &str = "api_base api_key api_version base_url caching context_window_fallback_dict max_retries mock_delay mock_timeout num_retries stream_timeout timeout";
const MAX_SUPPLIED_HEADERS: usize = 1024;
const MAX_SUPPLIED_HEADER_BYTES: usize = 0x0000_F000;
const CREDENTIAL_HEADERS: &str = "authorization proxy-authorization cookie set-cookie ocp-apim-subscription-key x-auth-token x-id-token x-refresh-token x-amz-security-token x-databricks-token x-mcp-auth";

#[derive(serde::Deserialize)]
struct HeaderFields {
    headers: Option<HeaderEntries>,
    extra_headers: Option<HeaderEntries>,
}

// main.py types encoding_format as text, so a value other than float or base64 waits in the passthrough
#[derive(serde::Deserialize)]
#[serde(untagged, expecting = "encoding_format as text")]
enum ClientFormat {
    Typed(EncodingFormat),
    Text(String),
}

#[derive(serde::Deserialize)]
struct EmbeddingFields {
    encoding_format: Option<ClientFormat>,
    #[serde(flatten)]
    request: EmbeddingRequest,
}

pub fn embedding_request(bytes: &[u8]) -> Result<EmbeddingRequest, serde_json::Error> {
    let fields: EmbeddingFields = serde_json::from_slice(bytes)?;
    let mut request = fields.request;
    match fields.encoding_format {
        Some(ClientFormat::Text(text)) => {
            let name = String::from("encoding_format");
            request.passthrough.insert(name, Value::String(text));
        }
        Some(ClientFormat::Typed(format)) => request.encoding_format = Some(format),
        None => {}
    }
    Ok(request)
}

// The model_list entry's embedding options; router.py spreads them under the call's kwargs, so a key the call sent wins.
#[serde_with::skip_serializing_none]
#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct EmbeddingRow {
    #[serde(skip_serializing)]
    pub dimensions: Option<i64>,
    #[serde(skip_serializing)]
    pub encoding_format: Option<String>,
    #[serde(skip_serializing)]
    pub user: Option<String>,
    pub allowed_openai_params: Option<Vec<String>>,
    #[serde(skip_serializing)]
    pub default_headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub extra_headers: Option<Headers>,
    pub api_version: Option<String>,
    pub max_retries: Option<u32>,
    pub extra_body: Option<Json>,
    #[serde(skip)]
    pub azure_ad_token: Option<SecretString>,
    // The config section already typed the remaining provider defaults, including input_type and truncate.
    #[serde(flatten)]
    pub passthrough: Extra,
}

// The row's typed fields under the call's; a format text the typed field cannot hold, such as none, still reaches main.py's format resolution.
impl EmbeddingRow {
    pub fn fill_defaults(&self, merged: &mut EmbeddingRequest) -> Result<(), serde_json::Error> {
        // router.py spreads the call over the row before anything reads it, so a row value the call replaced is never checked
        if merged.dimensions.is_none()
            && let Some(value) = self.dimensions
        {
            let sized = u32::try_from(value).map_err(|_error| {
                serde_json::Error::custom(format!("invalid model_list dimensions {value}"))
            })?;
            merged.dimensions = Some(sized);
        }
        merged.user = merged.user.take().or_else(|| self.user.clone());
        if merged.encoding_format.is_none()
            && !merged.passthrough.contains_key("encoding_format")
            && let Some(text) = self.encoding_format.as_deref()
        {
            merged.encoding_format = match text {
                "float" => Some(EncodingFormat::Float),
                "base64" => Some(EncodingFormat::Base64),
                other => {
                    let name = String::from("encoding_format");
                    merged.passthrough.insert(name, Value::from(other));
                    None
                }
            };
        }
        let defaults = IndexMap::<String, Value>::deserialize(serde_json::to_value(self)?)?;
        for (name, value) in defaults {
            let current = merged.passthrough.entry(name).or_default();
            if current.is_null() {
                *current = value;
            }
        }
        Ok(())
    }
}

impl From<serde_json::Error> for RequestError {
    fn from(source: serde_json::Error) -> Self {
        Self::Body { source }
    }
}

impl fmt::Debug for ChatRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatRequest").finish_non_exhaustive()
    }
}

// Incoming headers and Azure credentials are still in the passthrough before deployment selection.
impl fmt::Debug for EmbeddingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddingRequest")
            .field("passthrough", &self.passthrough.keys())
            .finish_non_exhaustive()
    }
}

fn validate_supplied(headers: &HeaderEntries) -> Result<(), serde_json::Error> {
    let bytes = headers.iter().fold(0_usize, |total, (name, value)| {
        total.saturating_add(name.len()).saturating_add(value.len())
    });
    if headers.len() > MAX_SUPPLIED_HEADERS || bytes > MAX_SUPPLIED_HEADER_BYTES {
        return Err(serde_json::Error::io(IoError::other(
            "the request headers exceed the size limit",
        )));
    }
    Ok(())
}

// A multi-entry header map keeps its JSON text in the passthrough value so the order read from the source survives without serde_json's preserve_order feature; serializing writes it back as a map.
pub(crate) fn serialize_passthrough<S>(
    passthrough: &IndexMap<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut map = serializer.serialize_map(Some(passthrough.len()))?;
    for (name, value) in passthrough {
        if matches!(name.as_str(), "headers" | "extra_headers")
            && let Value::String(text) = value
            && let Ok(entries) = serde_json::from_str::<HeaderEntries>(text)
        {
            map.serialize_entry(name, &entries)?;
        } else {
            map.serialize_entry(name, value)?;
        }
    }
    map.end()
}

impl ChatRequest {
    fn parse_body(bytes: &[u8]) -> Result<Self, RequestError> {
        let mut request: Self = serde_json::from_slice(bytes)?;
        let raw: HeaderFields = serde_json::from_slice(bytes)?;
        let passthrough = &mut request.passthrough;
        passthrough.shift_remove(ROUTER_SETTINGS_OVERRIDE_FIELD);
        for (name, entries) in [
            ("headers", raw.headers),
            ("extra_headers", raw.extra_headers),
        ] {
            if let Some(multiple) = entries.as_ref().filter(|map| map.len() > 1) {
                let text = serde_json::to_string(multiple)?;
                passthrough.insert(name.to_owned(), Value::String(text));
            }
        }
        request.supplied_headers()?;
        Ok(request)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, RequestError> {
        let mut request = Self::parse_body(bytes)?;
        request.consume_tag_filtering()?;
        request.reject_unsupported()?;
        Ok(request)
    }

    fn header_entries(&self, name: &str) -> Result<Option<HeaderEntries>, serde_json::Error> {
        match self.passthrough.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => serde_json::from_str(text).map(Some),
            Some(given) => HeaderEntries::deserialize(given).map(Some),
        }
    }

    pub fn extra_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        let extra = self.header_entries("extra_headers")?;
        extra.as_ref().map_or(Ok(()), validate_supplied)?;
        Ok(extra.map(|entries| entries.into_iter().collect()))
    }

    pub fn supplied_header_entries(&self) -> Result<HeaderEntries, serde_json::Error> {
        let mut merged = self.header_entries("headers")?.unwrap_or_default();
        merged.extend(self.header_entries("extra_headers")?.unwrap_or_default());
        validate_supplied(&merged)?;
        Ok(merged)
    }

    pub fn supplied_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        if ["headers", "extra_headers"]
            .iter()
            .all(|key| self.passthrough.get(*key).is_none_or(Value::is_null))
        {
            return Ok(None);
        }
        Ok(Some(self.supplied_header_entries()?.into_iter().collect()))
    }

    // the key leaves the request here, so no body, log or Debug print of the request can carry it
    pub fn parse_with_api_key(bytes: &[u8]) -> Result<(Self, Option<SecretString>), RequestError> {
        let mut request = Self::parse_body(bytes)?;
        let key = match request.passthrough.shift_remove("api_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(SecretString::from(text)),
            Some(_) => return Err(RequestError::FieldType { name: "api_key" }),
        };
        request.consume_tag_filtering()?;
        request.reject_unsupported()?;
        Ok((request, key))
    }

    // route_llm_request pops enable_tag_filtering: a caller cannot switch tag routing on or off, and the proxy re-adds it from key/team overrides only.
    fn consume_tag_filtering(&mut self) -> Result<(), RequestError> {
        match self.passthrough.shift_remove("enable_tag_filtering") {
            None | Some(Value::Null | Value::Bool(_)) => Ok(()),
            Some(Value::String(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
                Err(RequestError::FieldType {
                    name: "enable_tag_filtering",
                })
            }
        }
    }

    fn reject_unsupported(&self) -> Result<(), RequestError> {
        for name in self.passthrough.keys() {
            if LITELLM_REQUEST_KEYS
                .split(' ')
                .any(|known| known == name.as_str())
            {
                return Err(RequestError::Unsupported { name: name.clone() });
            }
        }
        Ok(())
    }
}

// A call replaces each map independently before extra_headers wins over headers and the client defaults.
pub fn passthrough_headers(
    passthrough: &IndexMap<String, Value>,
    defaults: Option<Headers>,
    maps: [Option<Headers>; 2],
) -> Result<Headers, serde_json::Error> {
    let mut merged: HeaderEntries = defaults.unwrap_or_default().into_iter().collect();
    for (name, fallback) in ["headers", "extra_headers"].into_iter().zip(maps) {
        match passthrough.get(name) {
            None | Some(Value::Null) => merged.extend(fallback.unwrap_or_default()),
            Some(value) => merged.extend(HeaderEntries::deserialize(value)?),
        }
    }
    validate_supplied(&merged)?;
    Ok(merged.into_iter().collect())
}

#[must_use]
pub fn is_credential_header(name: &str) -> bool {
    CREDENTIAL_HEADERS.split(' ').any(|known| known == name)
        || name.contains("api-key")
        || name.contains("access-token")
}
