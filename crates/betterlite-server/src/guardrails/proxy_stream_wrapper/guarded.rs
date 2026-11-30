use std::pin::Pin;
use std::sync::PoisonError;
use std::task::{Context, Poll};

use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use futures_util::Stream;

use super::env::{ItemStream, SharedRequestData};
use super::error::StreamWrapError;
use super::serve_log::{ParkedStreamLogging, discard_for_failure, fire, record_served};

// Whether the served-output record and the deferred logging run; the gate's own failure skips both
#[derive(Clone, Copy)]
pub enum GuardMode {
    Passthrough,
    Guarded,
    Silent,
}

pub fn guarded<'stream>(
    inner: ItemStream<'stream>,
    mode: GuardMode,
    logging: Option<&'stream dyn ParkedStreamLogging>,
    request_data: &'stream mut RequestData,
    shared: Option<SharedRequestData>,
) -> GuardedStream<'stream> {
    GuardedStream {
        inner: Some(inner),
        served: Vec::new(),
        mode,
        finished: false,
        logging,
        request_data,
        shared,
    }
}

// The items on their way to the client, with the served-output record and the deferred logging around them
pub struct GuardedStream<'stream> {
    inner: Option<ItemStream<'stream>>,
    served: Vec<StreamItem>,
    mode: GuardMode,
    finished: bool,
    logging: Option<&'stream dyn ParkedStreamLogging>,
    request_data: &'stream mut RequestData,
    shared: Option<SharedRequestData>,
}

impl GuardedStream<'_> {
    fn finish_after_failure(&mut self, error: &StreamWrapError) {
        if matches!(self.mode, GuardMode::Guarded) {
            record_served(self.logging, &self.served);
        }
        if matches!(self.mode, GuardMode::Guarded | GuardMode::Passthrough)
            && !discard_for_failure(self.logging, error)
        {
            fire(self.logging);
        }
        self.complete();
    }

    fn finish_clean(&mut self) {
        if matches!(self.mode, GuardMode::Guarded) {
            record_served(self.logging, &self.served);
        }
        if matches!(self.mode, GuardMode::Guarded | GuardMode::Passthrough) {
            fire(self.logging);
        }
        self.complete();
    }

    fn complete(&mut self) {
        self.finished = true;
        self.flush_request_data();
    }

    // The inner stages merge their request-data writes when they are dropped, so the inner stream goes first
    fn flush_request_data(&mut self) {
        self.inner = None;
        if let Some(shared) = &self.shared {
            *self.request_data = shared
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
    }
}

impl Stream for GuardedStream<'_> {
    type Item = Result<StreamItem, StreamWrapError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        let polled = match this.inner.as_mut() {
            Some(inner) => inner.as_mut().poll_next(cx),
            None => return Poll::Ready(None),
        };
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(item))) => {
                if matches!(this.mode, GuardMode::Guarded) {
                    this.served.push(item.clone());
                }
                Poll::Ready(Some(Ok(item)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.finish_after_failure(&error);
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finish_clean();
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for GuardedStream<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if matches!(self.mode, GuardMode::Guarded) {
            record_served(self.logging, &self.served);
        }
        self.flush_request_data();
    }
}
