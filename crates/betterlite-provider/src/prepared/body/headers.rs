use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName};
use http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use std::{collections::HashSet, error::Error as StdError, io::Error as IoError};
use thiserror::Error;

pub(crate) fn header_value(text: &str, name: &str) -> Result<HeaderValue, OperationError> {
    HeaderValue::try_from(text).map_err(|source| OperationError::InvalidHeader {
        name: name.to_owned(),
        source,
    })
}
// The credential is marked sensitive so the Debug text of a prepared request never prints it
pub(crate) fn authorization_value(text: &str) -> Result<HeaderValue, OperationError> {
    let mut value = header_value(text, "authorization")?;
    value.set_sensitive(true);
    Ok(value)
}
fn is_credential_header(name: &str) -> bool {
    matches!(
        name,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
            | "ocp-apim-subscription-key"
            | "x-auth-token"
            | "x-access-token"
            | "x-id-token"
            | "x-refresh-token"
            | "x-amz-security-token"
    ) || name.contains("api-key")
        || name.contains("access-token")
}
#[derive(Debug, Error)]
#[error("the header name {name} is invalid: {source}")]
struct HeaderNameError {
    name: String,
    source: InvalidHeaderName,
}
fn encode_error<E: StdError + Send + Sync + 'static>(error: E) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(IoError::other(error)),
    }
}
pub(crate) fn mark_sensitive(headers: &mut HeaderMap) {
    for (name, value) in headers.iter_mut() {
        value.set_sensitive(value.is_sensitive() || is_credential_header(name.as_str()));
    }
}
pub(crate) fn header_entries(headers: &Headers) -> Vec<(String, String)> {
    headers.clone().into_iter().collect()
}
pub(crate) fn insert_headers(
    headers: &mut HeaderMap,
    extra: Option<&Headers>,
) -> Result<(), OperationError> {
    let entries = extra
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), value.as_str()));
    insert_entries(headers, entries)
}
pub(crate) fn insert_ordered_headers(
    headers: &mut HeaderMap,
    entries: &[(String, String)],
) -> Result<(), OperationError> {
    let pairs = entries
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()));
    insert_entries(headers, pairs)
}
fn insert_entries<'name, Entries: IntoIterator<Item = (&'name str, &'name str)>>(
    headers: &mut HeaderMap,
    entries: Entries,
) -> Result<(), OperationError> {
    let mut replaced = HashSet::new();
    for (name, value) in entries {
        let field = HeaderName::try_from(name).map_err(|source| {
            encode_error(HeaderNameError {
                name: name.to_owned(),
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
pub(crate) fn set_exact_header(entries: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_entry, existing)) = entries.iter_mut().find(|(entry, _value)| *entry == name) {
        *existing = value.to_owned();
        return;
    }
    entries.push((name.to_owned(), value.to_owned()));
}
pub(crate) fn add_default_content_type(entries: &mut Vec<(String, String)>) {
    let present = entries
        .iter()
        .any(|(name, _)| name == "content-type" || name == "Content-Type");
    if !present {
        entries.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
}
pub(crate) fn validated_entries(
    api_key: Option<&SecretString>,
    entries: &[(String, String)],
) -> Vec<(String, String)> {
    let mut validated = entries.to_vec();
    if let Some(key) = api_key {
        let bearer = format!("Bearer {}", key.expose_secret());
        set_exact_header(&mut validated, "Authorization", &bearer);
    }
    add_default_content_type(&mut validated);
    validated
}
pub(crate) fn merge_header_entries(
    entries: &[(String, String)],
    headers: &Headers,
) -> Vec<(String, String)> {
    let mut merged = entries.to_vec();
    for (name, value) in headers {
        match merged.iter_mut().find(|(key, _v)| key == name) {
            Some((_entry, existing)) => *existing = value.clone(),
            None => merged.push((name.clone(), value.clone())),
        }
    }
    merged
}
pub(crate) fn validation_entries(
    entries: &[(String, String)],
    validated: &Headers,
) -> Vec<(String, String)> {
    let defaults = validated
        .iter()
        .filter(|(key, _value)| !entries.iter().any(|(present, _)| present == key.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()));
    let caller = entries.iter().map(|(name, fallback)| {
        let value = validated.get(name).unwrap_or(fallback);
        (name.clone(), value.clone())
    });
    defaults.chain(caller).collect()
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
fn accept_literal(stream: bool) -> &'static str {
    if stream {
        "text/event-stream"
    } else {
        "application/json"
    }
}
pub(crate) fn experimental_headers(
    deployment: &Deployment,
    accept: Option<&'static str>,
    entries: &[(String, String)],
) -> Result<HeaderMap, OperationError> {
    let credential = deployment.credential();
    let caller_authenticated = entries
        .iter()
        .any(|(name, _value)| name.eq_ignore_ascii_case("authorization"));
    if credential.is_none() && !caller_authenticated {
        return Err(OperationError::MissingApiKey);
    }
    let mut ordered = entries.to_vec();
    if let Some(given) = &credential {
        set_exact_header(&mut ordered, "Authorization", given.expose_secret());
    }
    add_default_content_type(&mut ordered);
    let mut headers = HeaderMap::new();
    if let Some(value) = accept {
        headers.insert(ACCEPT, HeaderValue::from_static(value));
    }
    insert_ordered_headers(&mut headers, &ordered)?;
    if deployment.authorization.is_some() {
        let basic = credential.ok_or(OperationError::MissingApiKey)?;
        headers.insert(AUTHORIZATION, authorization_value(basic.expose_secret())?);
    }
    Ok(headers)
}
pub(crate) fn openai_headers(
    deployment: &Deployment,
    stream: bool,
    request: Option<&ChatRequest>,
) -> Result<HeaderMap, OperationError> {
    let entries = match request {
        Some(chat) => chat.supplied_header_entries().map_err(supplied_error)?,
        None => Vec::new(),
    };
    if is_experimental(deployment) {
        return experimental_headers(deployment, Some(accept_literal(stream)), &entries);
    }
    let credential = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let authorization = authorization_value(credential.expose_secret())?;
    let mut headers = openai_defaults(accept_literal(stream), deployment.organization.as_deref())?;
    insert_ordered_headers(&mut headers, &entries)?;
    // Only the SDK treats a bearer token as a default. URL credentials always take precedence.
    if deployment.authorization.is_some() {
        headers.insert(AUTHORIZATION, authorization);
    } else {
        headers.entry(AUTHORIZATION).or_insert(authorization);
    }
    Ok(headers)
}
pub(crate) fn sdk_headers_from_entries(
    api_key: Option<&SecretString>,
    entries: &[(String, String)],
    stream: bool,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    if let Some(key) = api_key {
        let bearer = format!("Bearer {}", key.expose_secret());
        headers.insert(AUTHORIZATION, authorization_value(&bearer)?);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if stream {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    }
    insert_ordered_headers(&mut headers, entries)?;
    Ok(headers)
}
pub(crate) fn self_hosted_sdk_headers(
    api_key: Option<&SecretString>,
    entries: &[(String, String)],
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
    entries: &[(String, String)],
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
pub(crate) fn openai_defaults(
    accept: &'static str,
    organization: Option<&str>,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(accept));
    if let Some(value) = organization {
        let name = "openai-organization";
        headers.insert(name, header_value(value, name)?);
    }
    Ok(headers)
}
