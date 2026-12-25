use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp};
use crate::transform_retry::TransformRetry;
use betterlite_prompts::arguments::json::Object;
use std::error::Error;
use std::io::Error as IoError;
use url::Url;

use betterlite_models::params::ParameterError;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Headers;
use http::{HeaderMap, Method};

use crate::operation::OperationError;

// A leaf's own error keeps its text but answers as a request error, the way LiteLLM's mappers raise.
pub(super) fn rejected<E>(error: E) -> OperationError
where
    E: Error + Send + Sync + 'static,
{
    OperationError::Parameters {
        source: ParameterError::Encode {
            source: serde_json::Error::io(IoError::other(error)),
        },
    }
}

// The credential is marked sensitive so the Debug text of a prepared request never prints it.
pub(super) fn sensitive(headers: &Headers) -> Result<HeaderMap, OperationError> {
    let mut map = header_map(headers).map_err(|error| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(error)),
    })?;
    if let Some(value) = map.get_mut("authorization") {
        value.set_sensitive(true);
    }
    Ok(map)
}

pub(super) fn prepared(
    deployment: &Deployment,
    client_model: Option<String>,
    url: Url,
    headers: HeaderMap,
    body: &Object,
) -> Result<Box<PreparedChat>, OperationError> {
    let encoded = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    Ok(Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model,
    }))
}

pub(super) fn parse_url(text: &str) -> Result<Url, OperationError> {
    Url::parse(text).map_err(|source| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(source)),
    })
}
