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

// a failed stream read: the provider's own error answer, or a broken transport
#[derive(Debug, Error)]
pub enum StreamReadError {
    #[error("the provider failed the stream with status {}", .0.status)]
    Provider(Box<ProviderFailure>),
    #[error(transparent)]
    Transport(#[from] HttpError),
}

// what the provider reported; its message only feeds the error mapper and never reaches the client
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    pub status: u16,
    pub error_type: WireField,
    pub param: WireField,
    pub message: String,
    pub mapping: FailureMapping,
}

impl ProviderFailure {
    // a provider error the gateway's mapper still classifies, with no type or param of its own
    #[must_use]
    pub const fn raw(status: u16, message: String) -> Self {
        Self {
            status,
            error_type: WireField::MISSING,
            param: WireField::MISSING,
            message,
            mapping: FailureMapping::Raw,
        }
    }
}

// Raw still goes through the gateway's error mapper; Mapped is an exception a mapper already classified, written as it is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureMapping {
    Raw,
    Mapped,
}
