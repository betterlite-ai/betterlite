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
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub message: String,
}
