use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::systemone::DecisionsResponse;
use indexmap::IndexMap;
use secrecy::SecretString;
use thiserror::Error;

use crate::classifier_verdict::call::RequestKwargs;

use super::wire::{JevChoiceQuestion, JevSystemOneRequest};

pub mod decisions;
pub mod http;

#[cfg(test)]
mod tests;

// RouterJevClassifierClient.evaluate's adecisions arguments, already resolved from the parent request
#[derive(Debug)]
pub struct JevDispatch {
    pub model: String,
    pub state: String,
    pub questions: IndexMap<String, JevChoiceQuestion>,
    pub timeout: Duration,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

// HttpJevClassifierClient.evaluate's POST, with the bearer header kept in a SecretString
#[derive(Debug)]
pub struct JevHttpCall {
    pub url: String,
    pub authorization: SecretString,
    pub request: JevSystemOneRequest,
    pub body: Vec<u8>,
    pub timeout: Duration,
}

#[derive(Debug)]
pub struct JevHttpReply {
    pub status: u16,
    pub body: Vec<u8>,
    pub url: String,
}

// one transport call; a client serves the branch its configuration built
#[derive(Debug, Clone, Copy)]
pub enum JevCall<'call> {
    Decisions(&'call JevDispatch),
    Http(&'call JevHttpCall),
}

// the reply the transport seam carries back; the service owns every interpretation of it
#[derive(Debug)]
pub enum JevReply {
    Decisions(Box<DecisionsResponse>),
    Http(Box<JevHttpReply>),
}

#[derive(Debug, Error)]
pub enum JevTransportError {
    #[error("the Jev request timed out")]
    Timeout,
    #[error("the Jev transport failed: {message}")]
    Failed { message: String },
    #[error("this transport serves no {kind} calls")]
    Unsupported { kind: &'static str },
}

// the one primitive both concrete clients implement; the call and reply types differ by branch
#[async_trait]
pub trait JevTransport: Send + Sync {
    async fn call(&mut self, call: JevCall<'_>) -> Result<JevReply, JevTransportError>;
}
