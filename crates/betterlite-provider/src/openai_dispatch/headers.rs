use betterlite_openai::openai_base_config::Headers;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use crate::operation::OperationError;
use crate::prepared::body::authorization_value;
use crate::prepared::body::headers::{deployment_source_headers, insert_headers, merged_sources};
use crate::prepared::deployment::Deployment;

use super::call::{Composition, Resolved};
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
    let entries = supplied.cloned().unwrap_or_default().into_iter().collect();
    let sources = merged_sources(Headers::new(), &entries);
    let headers = deployment_source_headers(deployment, sources, experimental);
    headers.map_err(OpenAiProviderError::from)
}

pub fn embedding_headers(
    deployment: &Deployment,
    extra: Option<&Headers>,
) -> Result<HeaderMap, OperationError> {
    let authorization = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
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

// main.py logs the map completion() resolved; the experimental branch logs the map validate_environment wrote instead.
#[must_use]
pub fn logged_chat_headers(
    composition: &Composition,
    credentials: &Resolved,
    headers: Option<&Headers>,
) -> Option<Headers> {
    if composition.provider.experimental_handler {
        return experiment_logged_headers(headers, credentials.api_key.as_ref());
    }
    headers.cloned()
}

// B504's validate_environment writes the key and the content type into the map it was handed, which main.py then logs.
fn experiment_logged_headers(
    headers: Option<&Headers>,
    api_key: Option<&SecretString>,
) -> Option<Headers> {
    // a call without caller headers passed None, and validate_environment mutated its own fresh map instead
    let mut logged = headers.cloned()?;
    if let Some(key) = api_key {
        logged.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if !logged
        .keys()
        .any(|name| name.as_str() == "content-type" || name.as_str() == "Content-Type")
    {
        logged.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
    }
    Some(logged)
}
