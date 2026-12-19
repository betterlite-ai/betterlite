use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use betterlite_http::error::HttpError;
use betterlite_http::passthrough::error_body::ByteStream;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue, StreamWork,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::Admission;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::{Stream, StreamExt as _};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use crate::pass_through_logging::success_completion::exchange::UpstreamExchange;
use crate::pass_through_logging::success_completion::input::CompletionInput;
use crate::pass_through_logging::success_completion::state::PassThroughRequestState;

mod tests;

#[derive(Debug, Error)]
pub enum RelayError {
    #[error("the upstream response body could not be read")]
    Upstream(#[source] HttpError),
}

// _relay_passthrough_response_bytes' arguments, with everything the completion needs to outlive the handler.
pub struct RelayInput {
    pub stream: ByteStream,
    // the upstream response as the success handler sees it; the relay never reads its body
    pub exchange: UpstreamExchange,
    pub request_body: JsonMap,
    pub url_route: String,
    pub start_time: DateTime<FixedOffset>,
    pub logging_obj: Arc<StreamLoggingObject>,
    pub call_log: LoggingState,
    pub custom_llm_provider: Option<String>,
    pub state: PassThroughRequestState,
    pub kwargs: PassThroughLoggingKwargs,
    pub completion: Arc<PassThroughSuccessCompletion>,
    pub queue: Arc<dyn StreamLoggingQueue>,
    pub binder: Arc<dyn ReservationBinder>,
}

pub struct RelayedBody {
    stream: ByteStream,
    relay: Option<RelayCompletion>,
    bytes_relayed: usize,
    ended: bool,
}

struct RelayCompletion {
    completion: Arc<PassThroughSuccessCompletion>,
    logging_obj: Arc<StreamLoggingObject>,
    exchange: UpstreamExchange,
    request_body: JsonMap,
    url_route: String,
    start_time: DateTime<FixedOffset>,
    call_log: LoggingState,
    custom_llm_provider: Option<String>,
    state: PassThroughRequestState,
    kwargs: PassThroughLoggingKwargs,
    queue: Arc<dyn StreamLoggingQueue>,
    binder: Arc<dyn ReservationBinder>,
}

#[must_use]
pub fn relay_response_bytes(input: RelayInput) -> RelayedBody {
    let RelayInput {
        stream,
        exchange,
        request_body,
        url_route,
        start_time,
        logging_obj,
        call_log,
        custom_llm_provider,
        state,
        kwargs,
        completion,
        queue,
        binder,
    } = input;
    RelayedBody {
        stream,
        relay: Some(RelayCompletion {
            completion,
            logging_obj,
            exchange,
            request_body,
            url_route,
            start_time,
            call_log,
            custom_llm_provider,
            state,
            kwargs,
            queue,
            binder,
        }),
        bytes_relayed: 0,
        ended: false,
    }
}

impl Stream for RelayedBody {
    type Item = Result<Bytes, RelayError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        match this.stream.poll_next_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => {
                this.bytes_relayed = this
                    .bytes_relayed
                    .checked_add(chunk.len())
                    .unwrap_or(this.bytes_relayed);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.ended = true;
                this.finish(false);
                Poll::Ready(Some(Err(RelayError::Upstream(error))))
            }
            Poll::Ready(None) => {
                this.ended = true;
                this.finish(true);
                Poll::Ready(None)
            }
        }
    }
}

impl RelayedBody {
    // LiteLLM's finally block: the clean end, a read error and a client drop all land here once.
    fn finish(&mut self, fully_relayed: bool) {
        let Some(relay) = self.relay.take() else {
            return;
        };
        if let Some(warning) =
            incomplete_relay_warning(fully_relayed, &relay.url_route, self.bytes_relayed)
        {
            tracing::warn!("{warning}");
        }
        relay.enqueue();
    }
}

impl Drop for RelayedBody {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.finish(false);
    }
}

impl RelayCompletion {
    // Drop cannot await, so it only submits: the worker runs the completion and the reservation bind gates it.
    fn enqueue(self) {
        let logging_obj = Arc::clone(&self.logging_obj);
        let queue = Arc::clone(&self.queue);
        let binder = Arc::clone(&self.binder);
        let (release, wait) = oneshot::channel();
        let work = self.relay_work(wait);
        let admission = queue.submit(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work,
        });
        if let Admission::Rejected(reason) = admission {
            tracing::error!("Error scheduling pass-through relay logging: {reason:?}");
            return;
        }
        logging_obj.edit(&mut |logging| binder.bind(&mut logging.litellm_params));
        if release.send(()).is_err() {
            tracing::error!("The queued pass-through relay job stopped before reservation binding");
        }
    }

    fn relay_work(self, wait: oneshot::Receiver<()>) -> StreamWork {
        Box::pin(async move {
            if wait.await.is_err() {
                return;
            }
            let mut call_log = self.call_log;
            let mut state = self.state;
            let input = CompletionInput {
                logging_obj: Arc::clone(&self.logging_obj),
                call_log: &mut call_log,
                upstream: &self.exchange,
                response_body: None,
                url_route: &self.url_route,
                result: "",
                start_time: self.start_time,
                end_time: Utc::now().fixed_offset(),
                cache_hit: false,
                request_body: self.request_body,
                custom_llm_provider: self.custom_llm_provider.as_deref(),
                state: &mut state,
                kwargs: self.kwargs,
            };
            if let Err(error) = self.completion.complete(input).await {
                tracing::error!(%error, "the relayed pass-through success handler failed");
            }
        })
    }
}

// The warning for an upstream body the client did not let finish, and None for a clean end.
fn incomplete_relay_warning(
    fully_relayed: bool,
    url_route: &str,
    bytes_relayed: usize,
) -> Option<String> {
    if fully_relayed {
        return None;
    }
    Some(format!(
        "Passthrough stream for {url_route} ended before upstream body was fully relayed; {bytes_relayed} bytes were sent to the client"
    ))
}
