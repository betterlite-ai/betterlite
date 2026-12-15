use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat_choices::endpoint;
use betterlite_openai::openai_base_config::Headers;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName};
use http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize as _;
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
pub(crate) fn is_credential_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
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
    #[source]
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
    let entries = extra
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), value.as_str()));
    insert_entries(headers, entries)
}

pub(crate) fn insert_request_headers(
    headers: &mut HeaderMap,
    request: &ChatRequest,
) -> Result<(), OperationError> {
    let _validated = request.supplied_headers().map_err(supplied_error)?;
    let mut entries = Vec::new();
    for key in ["headers", "extra_headers"] {
        let Some(value) = request.passthrough.get(key) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let supplied: Headers = Headers::deserialize(value).map_err(supplied_error)?;
        for (name, value) in supplied {
            entries.retain(|(existing, _): &(String, String)| existing != &name);
            entries.push((name, value));
        }
    }
    insert_entries(
        headers,
        entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
}

fn insert_entries<'name>(
    headers: &mut HeaderMap,
    entries: impl IntoIterator<Item = (&'name str, &'name str)>,
) -> Result<(), OperationError> {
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
pub(crate) fn chat_headers(
    headers: &mut HeaderMap,
    supplied: Option<&Headers>,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let experimental = is_experimental(deployment);
    if !experimental && let Some(organization) = &deployment.organization {
        headers.insert(
            HeaderName::from_static("openai-organization"),
            header_value(organization, "openai-organization")?,
        );
    }
    insert_headers(headers, supplied)?;
    if experimental {
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        let credential = deployment
            .credential()
            .ok_or(OperationError::MissingApiKey)?;
        headers.insert(
            AUTHORIZATION,
            authorization_value(credential.expose_secret())?,
        );
        return Ok(());
    }
    url_authorization(headers, deployment)?;
    Ok(())
}
pub(crate) fn sdk_headers(
    api_key: Option<&SecretString>,
    supplied: Option<&Headers>,
    stream: bool,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    if let Some(key) = api_key {
        headers.insert(
            AUTHORIZATION,
            authorization_value(&format!("Bearer {}", key.expose_secret()))?,
        );
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if stream {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    }
    insert_headers(&mut headers, supplied)?;
    Ok(headers)
}

pub(crate) fn self_hosted_sdk_headers(
    api_key: Option<&SecretString>,
    supplied: &Headers,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let (key, supplied) = if is_experimental(deployment) {
        (None, endpoint::validate_environment(api_key, supplied))
    } else {
        (api_key, supplied.clone())
    };
    let mut headers = sdk_headers(key, Some(&supplied), stream)?;
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

pub(crate) fn self_hosted_validated_headers(
    supplied: &Headers,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    insert_headers(&mut headers, Some(supplied))?;
    mark_sensitive(&mut headers);
    url_authorization(&mut headers, deployment)?;
    if stream {
        headers
            .entry(ACCEPT)
            .or_insert_with(|| HeaderValue::from_static("text/event-stream"));
    }
    Ok(headers)
}
pub(crate) fn compatible_headers(
    headers: &mut HeaderMap,
    supplied: Option<&Headers>,
    deployment: &Deployment,
    key: Option<&SecretString>,
) -> Result<(), OperationError> {
    insert_headers(headers, supplied)?;
    if is_experimental(deployment)
        && let Some(secret) = key
    {
        headers.insert(
            AUTHORIZATION,
            authorization_value(&format!("Bearer {}", secret.expose_secret()))?,
        );
    }
    url_authorization(headers, deployment)?;
    Ok(())
}
