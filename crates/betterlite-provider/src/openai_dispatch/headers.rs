use betterlite_openai::openai_base_config::Headers;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::ExposeSecret as _;

use crate::operation::OperationError;
use crate::prepared::body::headers::{
    authorization_value, experimental_headers, insert_headers, insert_ordered_headers,
    openai_defaults,
};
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
    let entries: Vec<(String, String)> = supplied
        .into_iter()
        .flat_map(|map| map.iter())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    chat_headers_entries(deployment, &entries, experimental)
}

pub fn chat_headers_entries(
    deployment: &Deployment,
    entries: &[(String, String)],
    experimental: bool,
) -> Result<HeaderMap, OpenAiProviderError> {
    if experimental {
        return experimental_headers(deployment, None, entries).map_err(OpenAiProviderError::from);
    }
    let authorization = authorization_header(deployment)?;
    // the OpenAI SDK sends JSON for a stream too, and merges the caller's headers over its own
    let mut headers = openai_defaults("application/json", deployment.organization.as_deref())?;
    headers.insert(AUTHORIZATION, authorization.clone());
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    insert_ordered_headers(&mut headers, entries)?;
    if deployment.authorization.is_some() {
        headers.insert(AUTHORIZATION, authorization);
    }
    Ok(headers)
}

fn authorization_header(deployment: &Deployment) -> Result<HeaderValue, OpenAiProviderError> {
    let credential = deployment
        .credential()
        .ok_or(OpenAiProviderError::Operation(
            OperationError::MissingApiKey,
        ))?;
    authorization_value(credential.expose_secret()).map_err(OpenAiProviderError::from)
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
