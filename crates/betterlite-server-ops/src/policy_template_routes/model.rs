use std::future::Future;

use futures_util::Stream;
use thiserror::Error;

pub const ROUTER_NOT_INITIALIZED: &str = "LLM router not initialized";

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct ModelClientError {
    pub message: String,
}

impl ModelClientError {
    #[must_use]
    pub fn new(message: &str) -> Self {
        Self {
            message: message.to_owned(),
        }
    }
}

// llm_router.acompletion as the enrich routes reach it: one text answer and a stream of content deltas
pub trait CompetitorModelClient: Sync {
    fn complete(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
    ) -> impl Future<Output = Result<String, ModelClientError>> + Send;

    fn stream_text(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
    ) -> impl Future<
        Output = Result<
            impl Stream<Item = Result<String, ModelClientError>> + Send,
            ModelClientError,
        >,
    > + Send;
}
