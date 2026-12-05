use axum::http::Error as HttpError;
use axum::http::header::{InvalidHeaderName, InvalidHeaderValue};
use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_config::loader::ConfigError;

use crate::server::error::ChatSetupError;

#[derive(Debug, thiserror::Error)]
pub enum OracleError {
    #[error("oracle configuration failed: {0}")]
    Config(#[source] Box<ConfigError>),
    #[error("oracle server setup failed: {0}")]
    Setup(#[source] Box<ChatSetupError>),
    #[error("oracle shared-state setup failed: {0}")]
    Shared(#[source] Box<ChainError>),
    #[error("the oracle state is shared")]
    SharedState,
    #[error("invalid oracle header name: {0}")]
    HeaderName(#[source] InvalidHeaderName),
    #[error("invalid oracle header value: {0}")]
    HeaderValue(#[source] InvalidHeaderValue),
    #[error("invalid oracle request: {0}")]
    Request(#[source] HttpError),
}
