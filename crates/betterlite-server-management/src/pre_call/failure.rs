use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::rate_limit::ProxyRateLimitError;
use serde_json::{Map, Value};
use thiserror::Error;

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum PreCallFailure {
    #[error("proxy exception {}: {}", .0.error_type, .0.message)]
    Proxy(Box<ProxyException>),
    #[error("rate limited: {}", .0.message)]
    RateLimited(Box<ProxyRateLimitError>),
    #[error("http exception {status}: {detail}")]
    Http { status: u16, detail: Value },
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("the pre-call step failed")]
pub struct PreCallError {
    #[source]
    pub failure: PreCallFailure,
    pub data: Map<String, Value>,
}
