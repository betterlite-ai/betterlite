use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::ExposeSecret as _;

use crate::operation::OperationError;
use crate::prepared::body::authorization_value;
use crate::prepared::body::headers::{deployment_headers, insert_headers};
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
    deployment_headers(deployment, &entries, experimental, None).map_err(OpenAiProviderError::from)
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
