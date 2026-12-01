use std::str::from_utf8;

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::limits::TransportLimits;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::failure::{FailureContext, MessagesFailure};

// The provider's server-sent event bytes as B1134 hands them to the caller.
pub(super) struct SseStream {
    pub(super) inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}

#[async_trait]
impl MessagesExecuteStream for SseStream {
    #[cfg_attr(test, mutants::skip)]
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
            // a body read that fails mid-stream surfaces as the 500 LiteLLM's httpx read raises
            Some(Err(error)) => Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                class: "InternalServerError".to_owned(),
                message: error.to_string(),
                status: Some(500_u16),
                kind: None,
                param: None,
                code: None,
            }))),
        }
    }
}

// A stream answer: the error status is read before any chunk is handed to the caller.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn stream_answer(
    limits: &TransportLimits,
    response: StreamResponse,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error))?;
        let text = from_utf8(&upstream.body).unwrap_or("");
        return Err(context.status(status, text));
    }
    Ok(MessagesEntryResult::Stream(Box::new(SseStream {
        inner: response.body_stream(),
    })))
}
