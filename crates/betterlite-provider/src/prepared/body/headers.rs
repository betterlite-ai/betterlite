use crate::operation::OperationError;
use crate::prepared::body::{authorization_value, header_value};
use crate::prepared::deployment::Deployment;
use betterlite_models::params::ParameterError;
use betterlite_openai::{chat::ChatRequest, openai_base_config::Headers};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName};
use http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use std::{collections::BTreeSet, error::Error as StdError, io::Error as IoError};
use thiserror::Error;
#[rustfmt::skip]
const SECRETS: [&str; 4] = ["authorization", "proxy-authorization", "x-api-key", "api-key"];
#[derive(Debug, Error)]
pub(crate) enum HeaderError {
    #[error("the header name {0} is invalid: {1}")]
    InvalidName(String, #[source] InvalidHeaderName),
}
fn encode_error<E: StdError + Send + Sync + 'static>(error: E) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(IoError::other(error)),
    }
}
pub(crate) fn mark_sensitive(headers: &mut HeaderMap) {
    for (name, value) in headers.iter_mut() {
        if SECRETS.contains(&name.as_str()) {
            value.set_sensitive(true);
        }
    }
}
pub(crate) fn insert_headers(
    headers: &mut HeaderMap,
    extra: Option<&Headers>,
) -> Result<(), OperationError> {
    let mut replaced = BTreeSet::new();
    for (name, value) in extra.into_iter().flatten() {
        let field = HeaderName::try_from(name.as_str())
            .map_err(|source| encode_error(HeaderError::InvalidName(name.clone(), source)))?;
        let mut parsed = header_value(value, name)?;
        if SECRETS.contains(&field.as_str()) {
            parsed.set_sensitive(true);
        }
        if replaced.insert(field.clone()) {
            headers.remove(&field);
        }
        let _appended = headers.try_append(field, parsed).map_err(encode_error)?;
    }
    Ok(())
}
pub(crate) fn supplied_error(source: JsonError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Encode { source },
    }
}
pub(crate) fn supplied_headers(request: &ChatRequest) -> Result<Option<Headers>, OperationError> {
    match request.supplied_headers() {
        Ok(headers) => Ok(headers),
        Err(source) => Err(supplied_error(source)),
    }
}
fn is_experimental(deployment: &Deployment) -> bool {
    deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler)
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
    } else if let Some(basic) = &deployment.authorization {
        headers.insert(AUTHORIZATION, authorization_value(basic.expose_secret())?);
    }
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
    insert_headers(&mut headers, supplied)?;
    if stream {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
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
    Ok(())
}
