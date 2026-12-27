use std::str::from_utf8;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::PortError;

pub(super) struct HostSseStream {
    pub(super) inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}

#[async_trait]
impl MessagesExecuteStream for HostSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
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

pub(super) async fn answer<F>(
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
    logging: Option<&Mutex<LoggingState>>,
    classify: F,
) -> Result<MessagesEntryResult, PortError>
where
    F: FnOnce(u16, &str) -> NativeMessagesFailure + Send,
{
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
        return Err(Box::new(classify(
            status,
            from_utf8(&upstream.body).unwrap_or(""),
        )));
    }
    if let Some(state) = logging {
        let head = UpstreamResponse {
            status,
            headers: response.response.headers().clone(),
            body: Vec::new(),
        };
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .httpx_response = Some(head);
    }
    Ok(MessagesEntryResult::Stream(Box::new(HostSseStream {
        inner: response.body_stream(),
    })))
}
