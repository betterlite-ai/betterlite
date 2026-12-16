#[rustfmt::skip] use crate::{operation::OperationError, prepared::deployment::Deployment};
#[rustfmt::skip] use betterlite_models::params::ParameterError;
#[rustfmt::skip] use betterlite_openai::{chat::ChatRequest, openai_base_config::Headers, request::{HeaderEntries, is_credential_header}};
#[rustfmt::skip] use http::{header::{ACCEPT, AUTHORIZATION, InvalidHeaderName}, HeaderMap, HeaderName, HeaderValue};
#[rustfmt::skip] use indexmap::IndexMap;
#[rustfmt::skip] use secrecy::{ExposeSecret as _, SecretString};
#[rustfmt::skip] use serde_json::Error as JsonError;
#[rustfmt::skip] use std::{collections::{BTreeMap, HashSet}, io::Error as IoError};
#[rustfmt::skip] use thiserror::Error;
#[rustfmt::skip] use super::{authorization_value, header_value};

#[derive(Debug, Error)]
#[error("the header name {name} is invalid: {source}")]
struct HeaderNameError {
    name: String,
    source: InvalidHeaderName,
}

#[rustfmt::skip]
pub(crate) fn mark_sensitive(headers: &mut HeaderMap) {
    for (name, value) in headers.iter_mut() { value.set_sensitive(value.is_sensitive() || is_credential_header(name.as_str())); }
}

#[rustfmt::skip]
pub(crate) fn insert_headers(headers: &mut HeaderMap, extra: Option<&Headers>) -> Result<(), OperationError> {
    if let Some(map) = extra { insert_ordered_headers(headers, map)?; }
    Ok(())
}

#[derive(Clone)]
#[rustfmt::skip] pub(crate) enum HeaderSource { Text(String), Secret(SecretString) }

impl HeaderSource {
    #[rustfmt::skip]    fn parse(&self, name: &str) -> Result<HeaderValue, OperationError> {
        match self { Self::Text(text) => header_value(text, name), Self::Secret(secret) => header_value(secret.expose_secret(), name) }
    }
}

pub(crate) type OrderedHeaders = IndexMap<String, HeaderSource>;

#[rustfmt::skip]
fn insert_sources<Sources>(headers: &mut HeaderMap, sources: Sources) -> Result<(), OperationError>
where Sources: IntoIterator<Item = (String, HeaderSource)> {
    let mut replaced = HashSet::new();
    for (name, source) in sources {
        let field = HeaderName::try_from(name.as_str()).map_err(|error| OperationError::Encode { source: JsonError::io(IoError::other(HeaderNameError { name: name.clone(), source: error })) })?;
        let mut parsed = source.parse(name.as_str())?;
        let already_sensitive = headers.get(&field).is_some_and(HeaderValue::is_sensitive);
        parsed.set_sensitive(already_sensitive || is_credential_header(field.as_str()));
        if replaced.insert(field.clone()) { headers.remove(&field); }
        headers.try_append(field, parsed).map_err(|error| supplied_error(JsonError::io(IoError::other(error))))?;
    }
    Ok(())
}

#[rustfmt::skip]
pub(crate) fn insert_ordered_headers<'name, Entries>(headers: &mut HeaderMap, entries: Entries) -> Result<(), OperationError>
where Entries: IntoIterator<Item = (&'name String, &'name String)> {
    insert_sources(
        headers, entries.into_iter().map(|(name, value)| (name.clone(), HeaderSource::Text(value.clone()))))
}

#[rustfmt::skip]
pub(crate) fn insert_ordered_secret_defaults(headers: &mut HeaderMap, entries: &HeaderEntries, defaults: BTreeMap<String, SecretString>) -> Result<(), OperationError> {
    let mut ordered: OrderedHeaders = entries.iter().map(|(name, value)| (name.clone(), HeaderSource::Text(value.clone()))).collect();
    ordered.extend(defaults.into_iter().map(|(name, value)| (name, HeaderSource::Secret(value))));
    insert_sources(headers, ordered)
}

#[rustfmt::skip]
pub(crate) fn validated_entries(api_key: Option<&SecretString>, entries: &HeaderEntries) -> OrderedHeaders {
    let mut validated: OrderedHeaders = entries.iter().map(|(name, value)| (name.clone(), HeaderSource::Text(value.clone()))).collect();
    if let Some(key) = api_key { let bearer = SecretString::from(format!("Bearer {}", key.expose_secret())); validated.insert(String::from("Authorization"), HeaderSource::Secret(bearer)); }
    if !validated.contains_key("content-type") && !validated.contains_key("Content-Type") { validated.insert(String::from("Content-Type"), HeaderSource::Text(String::from("application/json"))); }
    validated
}

#[rustfmt::skip]
pub(crate) fn merge_header_entries(entries: &HeaderEntries, headers: &Headers) -> HeaderEntries {
    let mut merged = entries.clone();
    merged.extend(headers.iter().map(|(name, value)| (name.clone(), value.clone())));
    merged
}

#[rustfmt::skip]
pub(crate) const fn supplied_error(source: JsonError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Encode { source } }
}

#[rustfmt::skip]
pub(crate) fn is_experimental(deployment: &Deployment) -> bool {
    deployment
        .regional.as_deref().is_some_and(|runtime| runtime.hosted.experimental_handler)
}

#[rustfmt::skip]
pub(crate) fn url_authorization(headers: &mut HeaderMap, deployment: &Deployment) -> Result<(), OperationError> {
    if let Some(basic) = &deployment.authorization { headers.insert(AUTHORIZATION, authorization_value(basic.expose_secret())?); }
    Ok(())
}

#[rustfmt::skip]
const fn accept_literal(stream: bool) -> &'static str {
    if stream { "text/event-stream" } else { "application/json" }
}

#[rustfmt::skip]
pub(crate) fn openai_headers(deployment: &Deployment, stream: bool, request: Option<&ChatRequest>) -> Result<HeaderMap, OperationError> {
    let entries = match request { Some(chat) => chat.supplied_header_entries().map_err(supplied_error)?, None => HeaderEntries::new() };
    deployment_headers(
        deployment, &entries, request.is_some() && is_experimental(deployment), Some(accept_literal(stream)))
}

#[rustfmt::skip]
fn sdk_defaults(deployment: &Deployment, entries: &HeaderEntries, accept: &str) -> Result<OrderedHeaders, OperationError> {
    let credential = deployment.credential().ok_or(OperationError::MissingApiKey)?; let mut defaults: OrderedHeaders = OrderedHeaders::new();
    defaults.insert(String::from("Authorization"), HeaderSource::Secret(credential));
    defaults.insert(String::from("Accept"), HeaderSource::Text(accept.to_owned())); defaults.insert(String::from("Content-Type"), HeaderSource::Text(String::from("application/json")));
    if let Some(org) = &deployment.organization { defaults.insert(String::from("OpenAI-Organization"), HeaderSource::Text(org.clone())); }
    defaults.extend(entries.iter().map(|(name, value)| (name.clone(), HeaderSource::Text(value.clone()))));
    Ok(defaults)
}

// The adapter sets Accept for each call. The SDK composition uses JSON even on a stream.
#[rustfmt::skip]
pub(crate) fn deployment_headers(deployment: &Deployment, entries: &HeaderEntries, experimental: bool, accept: Option<&'static str>) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    let ordered = if experimental {
        if let Some(value) = accept { headers.insert(ACCEPT, HeaderValue::from_static(value)); }
        validated_entries(deployment.api_key.as_ref(), entries)
    } else { sdk_defaults(deployment, entries, accept.unwrap_or("application/json"))? };
    insert_sources(&mut headers, ordered)?;
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

#[rustfmt::skip]
pub(crate) fn sdk_headers_from_entries(api_key: Option<&SecretString>, entries: &HeaderEntries, stream: bool) -> Result<HeaderMap, OperationError> {
    let mut ordered: OrderedHeaders = OrderedHeaders::new();
    if let Some(key) = api_key { let bearer = SecretString::from(format!("Bearer {}", key.expose_secret())); ordered.insert(String::from("Authorization"), HeaderSource::Secret(bearer)); }
    if stream { ordered.insert(String::from("Accept"), HeaderSource::Text(String::from("text/event-stream"))); }
    ordered.insert(String::from("Content-Type"), HeaderSource::Text(String::from("application/json")));
    ordered.extend(entries.iter().map(|(name, value)| (name.clone(), HeaderSource::Text(value.clone()))));
    let mut headers = HeaderMap::new(); insert_sources(&mut headers, ordered)?; Ok(headers)
}

#[rustfmt::skip]
fn experimental_headers(api_key: Option<&SecretString>, entries: &HeaderEntries, stream: bool) -> Result<HeaderMap, OperationError> {
    let validated = validated_entries(api_key, entries);
    let mut ordered: OrderedHeaders = OrderedHeaders::new();
    if stream { ordered.insert(String::from("Accept"), HeaderSource::Text(String::from("text/event-stream"))); }
    ordered.extend(validated);
    let mut mapped = HeaderMap::new(); insert_sources(&mut mapped, ordered)?; Ok(mapped)
}

#[rustfmt::skip]
pub(crate) fn compatible_headers(api_key: Option<&SecretString>, entries: &HeaderEntries, stream: bool, deployment: &Deployment) -> Result<HeaderMap, OperationError> {
    let mut headers = if is_experimental(deployment) { experimental_headers(api_key, entries, stream)? } else { sdk_headers_from_entries(api_key, entries, stream)? };
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

#[rustfmt::skip]
fn self_hosted_finish(headers: &mut HeaderMap, stream: bool, deployment: &Deployment) -> Result<(), OperationError> {
    mark_sensitive(headers); url_authorization(headers, deployment)?;
    if stream { headers.entry(ACCEPT).or_insert_with(|| HeaderValue::from_static("text/event-stream")); }
    Ok(())
}

#[rustfmt::skip]
pub(crate) fn self_hosted_validated_headers(entries: &HeaderEntries, stream: bool, deployment: &Deployment) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new(); insert_ordered_headers(&mut headers, entries)?;
    self_hosted_finish(&mut headers, stream, deployment)?;
    Ok(headers)
}

#[rustfmt::skip]
pub(crate) fn self_hosted_keyed_headers(api_key: Option<&SecretString>, entries: &HeaderEntries, stream: bool, deployment: &Deployment) -> Result<HeaderMap, OperationError> {
    let validated = validated_entries(api_key, entries); let mut headers = HeaderMap::new();
    insert_sources(&mut headers, validated)?;
    self_hosted_finish(&mut headers, stream, deployment)?;
    Ok(headers)
}

#[rustfmt::skip]
pub(crate) fn validated_wire_headers(key: &SecretString, entries: &HeaderEntries) -> Result<HeaderMap, OperationError> {
    let validated = validated_entries(Some(key), entries); let mut headers = HeaderMap::new();
    insert_sources(&mut headers, validated)?;
    Ok(headers)
}
