use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::ExposeSecret as _;

use crate::operation::OperationError;
use crate::prepared::body::authorization_value;
use crate::prepared::body::headers::{experimental_headers, insert_headers, sdk_chat_headers};
use crate::prepared::deployment::Deployment;

use super::call::Composition;
use super::error::OpenAiProviderError;

// completion() takes the supplied headers or else the extra headers, then litellm.headers, and the extra headers win a shared name.
#[must_use]
pub fn resolved_headers(
    composition: &Composition,
    supplied: Option<&Headers>,
    extra: Option<&Headers>,
) -> Option<Headers> {
    let base = supplied
        .filter(|map| !map.is_empty())
        .or_else(|| extra.filter(|map| !map.is_empty()))
        .or_else(|| {
            composition
                .globals_headers
                .as_ref()
                .filter(|map| !map.is_empty())
        });
    merge_headers(base, extra)
}

// The first map is the base and the second wins a shared name; an absent map keeps the other one as it is.
#[must_use]
pub fn merge_headers(base: Option<&Headers>, over: Option<&Headers>) -> Option<Headers> {
    let mut merged = base.cloned();
    if let Some(overrides) = over {
        merged.get_or_insert_default().extend(overrides.clone());
    }
    merged
}

pub fn chat_headers(
    deployment: &Deployment,
    supplied: Option<&Headers>,
    experimental: bool,
) -> Result<HeaderMap, OpenAiProviderError> {
    let entries: HeaderEntries = supplied
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    chat_headers_entries(deployment, &entries, experimental)
}

pub fn chat_headers_entries(
    deployment: &Deployment,
    entries: &HeaderEntries,
    experimental: bool,
) -> Result<HeaderMap, OpenAiProviderError> {
    if experimental {
        return experimental_headers(deployment, None, entries).map_err(OpenAiProviderError::from);
    }
    let mut headers = sdk_chat_headers(deployment, "application/json", entries)?;
    headers
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
    Ok(headers)
}

pub fn embedding_headers(
    deployment: &Deployment,
    extra: Option<&Headers>,
) -> Result<HeaderMap, OpenAiProviderError> {
    let authorization = deployment
        .credential()
        .ok_or(OpenAiProviderError::Operation(
            OperationError::MissingApiKey,
        ))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(authorization.expose_secret())?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    insert_headers(&mut headers, extra)?;
    Ok(headers)
}

#[must_use]
pub const fn present_text(value: Option<&str>) -> Option<&str> {
    match value {
        Some(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}
