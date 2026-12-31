use crate::proxy::transport_error::TransportError;
use betterlite_error::envelope::WireField;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("{field_name} is required")]
    Required { field_name: String },
    #[error("{field_name} cannot be a dot path segment")]
    DotSegment { field_name: String },
    #[error("the proxy for this request uses {scheme}://, and only http:// proxies are supported")]
    UnsupportedProxyScheme { scheme: String },
    #[error("the {name} proxy URL is not valid")]
    InvalidProxyUrl { name: String },
    #[error("cannot build the HTTP client")]
    Client(#[source] reqwest::Error),
    #[error("the request failed")]
    Request(#[source] reqwest::Error),
    #[error("the request timed out")]
    Timeout,
    #[error("the response body is larger than {limit} bytes")]
    TooLarge { limit: usize },
}

// Only provider failures can be classified as upstream responses.
#[derive(Debug, Error)]
pub enum StreamReadError {
    #[error("the provider failed the stream")]
    Provider(Box<ProviderFailure>),
    #[error(transparent)]
    Transport(#[from] HttpError),
    #[error(transparent)]
    Connection(#[from] TransportError),
    #[error("the stream chunk could not be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the stream does not support {0}")]
    Unsupported(&'static str),
}

impl StreamReadError {
    // only the provider's own answer carries a status; a broken read has none
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Provider(failure) => failure.status,
            Self::Transport(_) | Self::Connection(_) | Self::Encode(_) | Self::Unsupported(_) => {
                None
            }
        }
    }
}

// what the provider reported, with no status when its SDK error had none; its message only feeds the error mapper and never reaches the client
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    pub status: Option<u16>,
    pub error_type: WireField,
    pub param: WireField,
    pub message: String,
    pub mapping: FailureMapping,
}

// Raw still goes through the gateway's error mapper; Mapped is an exception a mapper already classified, written as it is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureMapping {
    Raw,
    Mapped,
}

mod tests;
