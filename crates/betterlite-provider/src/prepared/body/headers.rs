use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_models::params::ParameterError;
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
#[rustfmt::skip]
const SECRETS: [&str; 4] = ["authorization", "proxy-authorization", "x-api-key", "api-key"];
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
        value.set_sensitive(SECRETS.contains(&name.as_str()));
    }
}
pub(crate) fn insert_headers(
    headers: &mut HeaderMap,
    extra: Option<&Headers>,
) -> Result<(), OperationError> {
    let mut replaced = HashSet::new();
    for (name, value) in extra.into_iter().flatten() {
        let field = HeaderName::try_from(name.as_str()).map_err(|source| {
            encode_error(HeaderNameError {
                name: name.clone(),
                source,
            })
        })?;
        let mut parsed = header_value(value, name)?;
        parsed.set_sensitive(SECRETS.contains(&field.as_str()));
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
        return Ok(());
    }
    if let Some(basic) = &deployment.authorization {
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
