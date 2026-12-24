use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, InvalidHeaderName, InvalidHeaderValue, ToStrError};
use axum::http::status::InvalidStatusCode;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PartsError {
    #[error("the reply header name {name} is not a valid header name")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the reply header {name} has a value that is not a valid header value")]
    HeaderValue {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the reply header {name} has a value that is not visible ASCII text")]
    HeaderText {
        name: String,
        #[source]
        source: ToStrError,
    },
    #[error("the upstream status {status} is not a valid HTTP status")]
    Status {
        status: u16,
        #[source]
        source: InvalidStatusCode,
    },
    #[error("the request data or the key could not be read as guardrail values")]
    Values(#[source] serde_json::Error),
}

// the request data and the key as B3678's de-anonymize hook reads them
pub struct HookMaps {
    pub key: BTreeMap<String, GuardrailValue>,
    pub data: BTreeMap<String, GuardrailValue>,
}

impl HookMaps {
    pub fn read(data: &JsonMap, key: &UserAPIKeyAuth) -> Result<Self, PartsError> {
        let key_values = serde_json::to_value(key)
            .and_then(serde_json::from_value)
            .map_err(PartsError::Values)?;
        let data_values =
            serde_json::from_value(JsonValue::Object(data.clone())).map_err(PartsError::Values)?;
        Ok(Self {
            key: key_values,
            data: data_values,
        })
    }
}

// httpx's headers.get: a name matches in any case and a repeated header's values join with ", "
#[must_use]
pub fn header_text(headers: &[(String, String)], name: &str) -> String {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect();
    values.join(", ")
}

pub fn header_map(pairs: &[(String, String)]) -> Result<HeaderMap, PartsError> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let header =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| PartsError::HeaderName {
                name: name.clone(),
                source,
            })?;
        let text = HeaderValue::from_str(value).map_err(|source| PartsError::HeaderValue {
            name: name.clone(),
            source,
        })?;
        headers.append(header, text);
    }
    Ok(headers)
}

pub fn header_pairs(headers: &HeaderMap) -> Result<Vec<(String, String)>, PartsError> {
    let mut pairs = Vec::new();
    for (name, value) in headers {
        let text = value.to_str().map_err(|source| PartsError::HeaderText {
            name: name.as_str().to_owned(),
            source,
        })?;
        pairs.push((name.as_str().to_owned(), text.to_owned()));
    }
    Ok(pairs)
}

// Starlette's Response: the media type becomes the content type only when the headers carry none
pub fn reply(
    status: u16,
    body: Body,
    media: Option<&str>,
    mut headers: HeaderMap,
) -> Result<Response, PartsError> {
    let code =
        StatusCode::from_u16(status).map_err(|source| PartsError::Status { status, source })?;
    if let Some(media_type) = media
        && !headers.contains_key(CONTENT_TYPE)
    {
        let value =
            HeaderValue::from_str(media_type).map_err(|source| PartsError::HeaderValue {
                name: CONTENT_TYPE.as_str().to_owned(),
                source,
            })?;
        headers.insert(CONTENT_TYPE, value);
    }
    let mut response = Response::new(body);
    *response.status_mut() = code;
    *response.headers_mut() = headers;
    Ok(response)
}
