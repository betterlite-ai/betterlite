use std::str::from_utf8;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::super::stream_logging::StreamLog;
use super::{NativeRequest, PortError};

// The upstream bytes as received; the log is taken by whichever of the clean end and the drop comes first.
pub(in super::super) struct HostSseStream {
    pub(in super::super) inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(in super::super) log: Option<StreamLog>,
}

#[async_trait]
impl MessagesExecuteStream for HostSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => {
                if let Some(log) = self.log.take() {
                    let _logged = log.logging.bill_collected_chunks(log.chunks, false);
                }
                Ok(None)
            }
            Some(Ok(bytes)) => {
                if let Some(log) = &mut self.log {
                    log.collect(&bytes);
                }
                Ok(Some(bytes))
            }
            Some(Err(error)) => {
                // B10355 owns the failure log; a broken stream logs no success
                self.log = None;
                Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                    class: "InternalServerError".to_owned(),
                    message: error.to_string(),
                    status: Some(500_u16),
                    kind: None,
                    param: None,
                    code: None,
                })))
            }
        }
    }
}

// A client that leaves first is still billed from what was collected
impl Drop for HostSseStream {
    fn drop(&mut self) {
        // A primary replaced by a fallback also drops before EOF. Only the live source owns the bill.
        if let Some(log) = self.log.take()
            && !log.superseded.load(Ordering::Acquire)
        {
            let _billed = log.logging.bill_collected_chunks(log.chunks, true);
        }
    }
}

pub(super) async fn answer<F>(
    response: StreamResponse,
    request: &NativeRequest,
    context: &FailureContext<'_>,
    classify: F,
) -> Result<MessagesEntryResult, PortError>
where
    F: FnOnce(u16, &str) -> NativeMessagesFailure + Send,
{
    let limits = &request.host.anthropic.client.limits;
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
    if let Some(state) = &request.logging {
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
        log: StreamLog::start(request),
    })))
}
