use std::fmt::Display;
use std::str::from_utf8;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::error::PrePostError;
use thiserror::Error;

use super::config::VideoErrorClasses;
use super::records::Headers;

// LiteLLM's BaseLLMException: the provider's own error class, with the status and headers it carries
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct BaseLlmException {
    pub status_code: u16,
    pub message: String,
    pub headers: Headers,
    pub status_code_is_synthesized: bool,
}

// A provider transform's failure: str(e), plus the status and headers the exception carries when it has them
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ProviderFailure {
    pub message: String,
    pub status_code: Option<u16>,
    pub headers: Option<Headers>,
}

// The caught exception the shared converter reads
#[derive(Debug, Clone, Copy)]
pub enum StatusFailure<'failure> {
    Send(&'failure TransportError),
    Transform(&'failure ProviderFailure),
}

// B2402's shared _handle_error: it reads the failure's facts and asks the provider config for its error class
pub trait ErrorConverter: Send + Sync {
    fn convert(
        &self,
        config: &dyn VideoErrorClasses,
        failure: StatusFailure<'_>,
    ) -> BaseLlmException;
}

#[derive(Debug, Error)]
pub enum VideoStatusError {
    #[error(transparent)]
    Converted(#[from] BaseLlmException),
    #[error(transparent)]
    Unconverted(#[from] ProviderFailure),
    #[error(transparent)]
    Client(#[from] PoolError),
    #[error(transparent)]
    Logging(#[from] PrePostError),
    #[error("unknown video provider {provider}")]
    UnknownProvider { provider: String },
    #[error("the {field} parameter must be {expected}")]
    FieldType {
        field: &'static str,
        expected: &'static str,
    },
    #[error("the blocking status call waited on a client that never answered")]
    Suspended,
}

// B2402's shared _handle_error: the failure's facts, then the provider's own error class
pub struct StatusConverter;

impl ErrorConverter for StatusConverter {
    fn convert(
        &self,
        config: &dyn VideoErrorClasses,
        failure: StatusFailure<'_>,
    ) -> BaseLlmException {
        let (message, status, headers) = match failure {
            StatusFailure::Send(error) => (error.to_string(), None, Headers::new()),
            StatusFailure::Transform(error) => (
                error.message.clone(),
                error.status_code,
                error.headers.clone().unwrap_or_default(),
            ),
        };
        let synthesized = status.is_none();
        let mut class = config.get_error_class(&message, status.unwrap_or(500_u16), &headers);
        class.status_code_is_synthesized = synthesized;
        class
    }
}

// a transform's failure as the status trait reports it: its text, with no status of its own
#[must_use]
pub fn provider_failure<E>(error: E) -> ProviderFailure
where
    E: Display,
{
    ProviderFailure {
        message: error.to_string(),
        status_code: None,
        headers: None,
    }
}

// GET transports preserve every status; reject failed replies before decoding video content.
pub fn check_response(response: &UpstreamResponse) -> Result<(), ProviderFailure> {
    if (200..=299).contains(&response.status) {
        return Ok(());
    }
    let headers = response
        .headers
        .iter()
        .map(|(name, value)| {
            let text = from_utf8(value.as_bytes()).map_or_else(
                |_| format!("{} bytes that are not UTF-8", value.as_bytes().len()),
                ToOwned::to_owned,
            );
            (name.as_str().to_owned(), text)
        })
        .collect();
    Err(ProviderFailure {
        message: from_utf8(&response.body).map_or_else(
            |_| format!("{} bytes that are not UTF-8", response.body.len()),
            ToOwned::to_owned,
        ),
        status_code: Some(response.status),
        headers: Some(headers),
    })
}
