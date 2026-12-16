use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::Error as IoError;

use betterlite_models::params::ParameterError;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::{HeaderEntries, is_credential_header};
use http::header::InvalidHeaderName;
use http::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use thiserror::Error;

use crate::operation::OperationError;
use crate::prepared::body::header_value;

#[derive(Debug, Error)]
#[error("the header name {name} is invalid: {source}")]
struct HeaderNameError {
    name: String,
    source: InvalidHeaderName,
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
        let sources: OrderedHeaders<'_> = map
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    HeaderSource::Text(Cow::Borrowed(value.as_str())),
                )
            })
            .collect();
        insert_sources(headers, sources)?;
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) enum HeaderSource<'text> {
    Text(Cow<'text, str>),
    Secret(SecretString),
}

pub(crate) type OrderedHeaders<'text> = IndexMap<String, HeaderSource<'text>>;

pub(crate) fn generated_sources(headers: Headers) -> OrderedHeaders<'static> {
    headers
        .into_iter()
        .map(|(name, value)| {
            let source = if is_credential_header(&name.to_ascii_lowercase()) {
                HeaderSource::Secret(SecretString::from(value))
            } else {
                HeaderSource::Text(Cow::Owned(value))
            };
            (name, source)
        })
        .collect()
}

pub(crate) fn merged_sources(defaults: Headers, extra: &HeaderEntries) -> OrderedHeaders<'_> {
    let mut ordered: OrderedHeaders<'_> = OrderedHeaders::new();
    for (name, source) in generated_sources(defaults) {
        ordered.insert(name, source);
    }
    ordered.extend(extra.iter().map(|(name, value)| {
        (
            name.clone(),
            HeaderSource::Text(Cow::Borrowed(value.as_str())),
        )
    }));
    ordered
}

fn header_field(name: &str) -> Result<HeaderName, OperationError> {
    HeaderName::try_from(name).map_err(|source| OperationError::Encode {
        source: JsonError::io(IoError::other(HeaderNameError {
            name: name.to_owned(),
            source,
        })),
    })
}

fn source_value(source: &HeaderSource<'_>, name: &str) -> Result<HeaderValue, OperationError> {
    match source {
        HeaderSource::Text(text) => header_value(text.as_ref(), name),
        HeaderSource::Secret(secret) => header_value(secret.expose_secret(), name),
    }
}

pub(crate) fn insert_sources(
    headers: &mut HeaderMap,
    sources: OrderedHeaders<'_>,
) -> Result<(), OperationError> {
    let mut replaced = HashSet::new();
    for (name, source) in sources {
        let field = header_field(name.as_str())?;
        let mut parsed = source_value(&source, name.as_str())?;
        let already_sensitive = headers.get(&field).is_some_and(HeaderValue::is_sensitive);
        parsed.set_sensitive(already_sensitive || is_credential_header(field.as_str()));
        if replaced.insert(field.clone()) {
            headers.remove(&field);
        }
        headers
            .try_append(field, parsed)
            .map_err(|error| supplied_error(JsonError::io(IoError::other(error))))?;
    }
    Ok(())
}

pub(crate) fn insert_ordered_secret_defaults(
    headers: &mut HeaderMap,
    entries: &HeaderEntries,
    defaults: BTreeMap<String, SecretString>,
) -> Result<(), OperationError> {
    let mut ordered: OrderedHeaders<'_> = merged_sources(Headers::new(), entries);
    for (name, value) in defaults {
        ordered.insert(name, HeaderSource::Secret(value));
    }
    insert_sources(headers, ordered)
}

pub(crate) fn validated_sources<'text>(
    api_key: Option<&SecretString>,
    supplied: OrderedHeaders<'text>,
) -> OrderedHeaders<'text> {
    let mut validated = supplied;
    if let Some(key) = api_key {
        let bearer = SecretString::from(format!("Bearer {}", key.expose_secret()));
        validated.insert(String::from("Authorization"), HeaderSource::Secret(bearer));
    }
    if !validated.contains_key("content-type") && !validated.contains_key("Content-Type") {
        validated.insert(
            String::from("Content-Type"),
            HeaderSource::Text(Cow::Borrowed("application/json")),
        );
    }
    validated
}

pub(crate) fn merge_header_entries(entries: &HeaderEntries, headers: &Headers) -> HeaderEntries {
    let mut merged = entries.clone();
    merged.extend(headers.clone());
    merged
}

pub(crate) const fn supplied_error(source: JsonError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Encode { source },
    }
}
