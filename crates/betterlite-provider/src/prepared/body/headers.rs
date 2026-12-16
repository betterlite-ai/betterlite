use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::{HeaderEntries, is_credential_header};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName};
use http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use std::{collections::HashSet, error::Error as StdError, io::Error as IoError};
use thiserror::Error;

use super::{authorization_value, header_value};

#[derive(Debug, Error)]
#[error("the header name {name} is invalid: {source}")]
struct HeaderNameError {
    name: String,
    source: InvalidHeaderName,
}
fn encode_error<E>(error: E) -> OperationError
where
    E: StdError + Send + Sync + 'static,
{
    OperationError::Encode {
        source: JsonError::io(IoError::other(error)),
    }
}
pub(crate) fn mark_sensitive(headers: &mut HeaderMap) {
    for (name, value) in headers.iter_mut() {
        value.set_sensitive(value.is_sensitive() || is_credential_header(name.as_str()));
    }
}
pub(crate) fn insert_headers(
    headers: &mut HeaderMap,
    extra: Option<&Headers>,
) -> Result<(), OperationError> {
    if let Some(map) = extra {
        insert_ordered_headers(headers, map)?;
    }
    Ok(())
}
pub(crate) fn insert_ordered_headers<'name, Entries>(
    headers: &mut HeaderMap,
    entries: Entries,
) -> Result<(), OperationError>
where
    Entries: IntoIterator<Item = (&'name String, &'name String)>,
{
    let mut replaced = HashSet::new();
    for (name, value) in entries {
        let field = HeaderName::try_from(name.as_str()).map_err(|source| {
            encode_error(HeaderNameError {
                name: name.clone(),
                source,
            })
        })?;
        let mut parsed = header_value(value, name)?;
        let already_sensitive = headers.get(&field).is_some_and(HeaderValue::is_sensitive);
        parsed.set_sensitive(already_sensitive || is_credential_header(field.as_str()));
        if replaced.insert(field.clone()) {
            headers.remove(&field);
        }
        let _appended = headers
            .try_append(field, parsed)
            .map_err(|error| supplied_error(JsonError::io(IoError::other(error))))?;
    }
    Ok(())
}
pub(crate) fn validated_entries(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
) -> HeaderEntries {
    let mut validated = entries.clone();
    if let Some(key) = api_key {
        validated.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if !validated.contains_key("content-type") && !validated.contains_key("Content-Type") {
        validated.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
    }
    validated
}

pub(crate) fn merge_header_entries(entries: &HeaderEntries, headers: &Headers) -> HeaderEntries {
    let mut merged = entries.clone();
    merged.extend(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    merged
}

pub(crate) const fn supplied_error(source: JsonError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Encode { source },
    }
}
pub(crate) fn is_experimental(deployment: &Deployment) -> bool {
    deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler)
}
pub(crate) fn url_authorization(
    headers: &mut HeaderMap,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    if let Some(basic) = &deployment.authorization {
        headers.insert(AUTHORIZATION, authorization_value(basic.expose_secret())?);
    }
    Ok(())
}
const fn accept_literal(stream: bool) -> &'static str {
    if stream {
        "text/event-stream"
    } else {
        "application/json"
    }
}
pub(crate) fn openai_headers(
    deployment: &Deployment,
    stream: bool,
    request: Option<&ChatRequest>,
) -> Result<HeaderMap, OperationError> {
    let entries = match request {
        Some(chat) => chat.supplied_header_entries().map_err(supplied_error)?,
        None => HeaderEntries::new(),
    };
    deployment_headers(
        deployment,
        &entries,
        is_experimental(deployment),
        Some(accept_literal(stream)),
    )
}

// The adapter sets Accept for each call. The SDK composition uses JSON even on a stream.
pub(crate) fn deployment_headers(
    deployment: &Deployment,
    entries: &HeaderEntries,
    experimental: bool,
    accept: Option<&'static str>,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    let ordered = if experimental {
        if let Some(value) = accept {
            headers.insert(ACCEPT, HeaderValue::from_static(value));
        }
        validated_entries(deployment.api_key.as_ref(), entries)
    } else {
        let credential = deployment
            .credential()
            .ok_or(OperationError::MissingApiKey)?;
        let bearer = credential.expose_secret().to_owned();
        let sdk_accept = accept.unwrap_or("application/json").to_owned();
        let mut defaults = HeaderEntries::from([
            (String::from("Authorization"), bearer),
            (String::from("Accept"), sdk_accept),
        ]);
        if let Some(org) = &deployment.organization {
            defaults.insert(String::from("OpenAI-Organization"), org.clone());
        }
        if accept.is_none() {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        defaults.extend(entries.clone());
        defaults
    };
    insert_ordered_headers(&mut headers, &ordered)?;
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

pub(crate) fn sdk_headers_from_entries(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    stream: bool,
) -> Result<HeaderMap, OperationError> {
    let mut ordered = HeaderEntries::new();
    if let Some(key) = api_key {
        ordered.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if stream {
        ordered.insert(String::from("Accept"), String::from("text/event-stream"));
    }
    ordered.extend(entries.clone());
    let mut headers = HeaderMap::new();
    insert_ordered_headers(&mut headers, &ordered)?;
    headers
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
    Ok(headers)
}

pub(crate) fn compatible_headers(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let mut headers = if is_experimental(deployment) {
        let validated = validated_entries(api_key, entries);
        sdk_headers_from_entries(None, &validated, stream)?
    } else {
        sdk_headers_from_entries(api_key, entries, stream)?
    };
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}
pub(crate) fn self_hosted_validated_headers(
    entries: &HeaderEntries,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    insert_ordered_headers(&mut headers, entries)?;
    mark_sensitive(&mut headers);
    url_authorization(&mut headers, deployment)?;
    if stream {
        headers
            .entry(ACCEPT)
            .or_insert_with(|| HeaderValue::from_static("text/event-stream"));
    }
    Ok(headers)
}

pub(crate) fn validated_wire_headers(
    key: &SecretString,
    entries: &HeaderEntries,
) -> Result<HeaderMap, OperationError> {
    let validated = validated_entries(Some(key), entries);
    let mut headers = HeaderMap::new();
    insert_ordered_headers(&mut headers, &validated)?;
    Ok(headers)
}
