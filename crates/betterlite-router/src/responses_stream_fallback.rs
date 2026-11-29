pub mod adoption;
pub mod continuation;
pub mod events;
pub mod ports;
mod recovery;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tests;
pub mod usage;
use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::chat_stream_fallback::usage::UsageError;
use crate::fallback_attempts::error::FallbackError;
use crate::router_predicates::JsonMap;
use adoption::{StreamItem, Streamed};
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponseApiUsage;
use continuation::ContinuationError;
use events::{MAX_HELD_PRE_OUTPUT_EVENTS, classify};
use ports::{Arguments, FallbackLauncher, FallbackStream, PrimaryStream, WrapperState};
use std::{collections::VecDeque, mem::take};
use thiserror::Error;
#[derive(Debug, Error)]
pub enum ResponsesStreamFallbackError {
    #[error("the responses stream raised {class:?}")]
    Raised { class: ErrorClass },
    #[error(transparent)]
    Preparation(#[from] FallbackError),
    #[error(transparent)]
    Continuation(#[from] ContinuationError),
    #[error(transparent)]
    Usage(#[from] UsageError),
}
pub struct StreamIdentity<'stream> {
    pub model: &'stream str,
    pub provider: Option<&'stream str>,
    pub hidden_params: &'stream JsonObject,
    pub adopted: bool,
    pub completed_response: Option<&'stream ResponsesAPIStreamingResponse>,
}
impl<'stream> From<&'stream ResponsesStreamFallback> for StreamIdentity<'stream> {
    fn from(stream: &'stream ResponsesStreamFallback) -> Self {
        Self {
            model: &stream.model,
            provider: stream.provider.as_deref(),
            hidden_params: &stream.hidden_params,
            adopted: stream.adopted,
            completed_response: stream.completed_response.as_ref(),
        }
    }
}
pub(super) struct FallbackState {
    pub(super) stream: Box<dyn FallbackStream>,
    pub(super) prepared: PreparedHidden,
    pub(super) usage: Option<ResponseApiUsage>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Primary,
    Fallback,
    Empty,
    Finished,
}
pub struct ResponsesStreamFallback {
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
    adopted: bool,
    completed_response: Option<ResponsesAPIStreamingResponse>,
    primary: Box<dyn PrimaryStream>,
    launcher: Box<dyn FallbackLauncher>,
    held: VecDeque<StreamItem>,
    ready: VecDeque<StreamItem>,
    pending: Option<ResponsesStreamFallbackError>,
    fallback: Option<FallbackState>,
    fallback_yielded: bool,
    phase: Phase,
    arguments: Arguments,
    kwargs: JsonMap,
    finished: bool,
}
impl ResponsesStreamFallback {
    #[must_use]
    pub fn new(
        primary: Box<dyn PrimaryStream>,
        launcher: Box<dyn FallbackLauncher>,
        state: WrapperState,
        arguments: Arguments,
    ) -> Self {
        Self {
            model: state.model,
            provider: state.provider,
            hidden_params: state.hidden_params,
            adopted: false,
            completed_response: None,
            primary,
            launcher,
            held: VecDeque::new(),
            ready: VecDeque::new(),
            pending: None,
            fallback: None,
            fallback_yielded: false,
            phase: Phase::Primary,
            kwargs: arguments.kwargs.clone(),
            arguments,
            finished: false,
        }
    }
    pub async fn next(&mut self) -> Result<Option<Streamed>, ResponsesStreamFallbackError> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Ok(Some(self.deliver(Streamed::Event(Box::new(item)))));
            }
            if let Some(error) = self.pending.take() {
                return Err(error);
            }
            let step = match self.phase {
                Phase::Primary => self.pull_primary().await,
                Phase::Fallback => self.pull_fallback().await,
                Phase::Empty => self.end().await,
                Phase::Finished => Step::End,
            };
            match step {
                Step::Deliver(streamed) => return Ok(Some(self.deliver(streamed))),
                Step::Queued => {}
                Step::End => {
                    self.copy_source_completed();
                    return Ok(None);
                }
                Step::Failed(error) => self.pending = Some(error),
            }
        }
    }
    pub async fn close(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.phase = Phase::Finished;
        if let Some(mut fallback) = self.fallback.take() {
            fallback.stream.close().await;
        }
        self.primary.close().await;
    }
    // Router._aresponses_streaming_iterator's async for over the source.
    async fn pull_primary(&mut self) -> Step {
        loop {
            match self.primary.next_item().await {
                Ok(Some(item)) => {
                    if let Some(step) = self.hold(item) {
                        return step;
                    }
                }
                // The source ending: flush what it held, then close once the queue drains.
                Ok(None) => {
                    return match self.held.pop_front() {
                        Some(item) => {
                            self.ready = take(&mut self.held);
                            self.phase = Phase::Empty;
                            Step::Deliver(Streamed::Event(Box::new(item)))
                        }
                        None => self.end().await,
                    };
                }
                Err(failure) => return self.recover(failure).await,
            }
        }
    }

    // _responses_stream_holds_event: hold a lifecycle event, or flush the hold ahead of real output.
    fn hold(&mut self, item: StreamItem) -> Option<Step> {
        if self.held.len() < MAX_HELD_PRE_OUTPUT_EVENTS && classify(&item.event).pre_output {
            self.held.push_back(item);
            return None;
        }
        if self.held.is_empty() {
            return Some(Step::Deliver(Streamed::Event(Box::new(item))));
        }
        self.ready = take(&mut self.held);
        self.ready.push_back(item);
        Some(Step::Queued)
    }

    // The async for over the fallback stream, with adoption and the partial usage merged per item.
    async fn pull_fallback(&mut self) -> Step {
        let Some(mut fallback) = self.fallback.take() else {
            return self.end().await;
        };
        let outcome = fallback.stream.next_item().await;
        let processed = match outcome {
            Ok(Some(item)) => forward(&fallback, item).map(Some),
            Ok(None) => Ok(None),
            Err(stream_failure) => Err(recovery::raised(&stream_failure)),
        };
        self.fallback = Some(fallback);
        match processed {
            Ok(Some(item)) => {
                self.fallback_yielded = true;
                Step::Deliver(Streamed::Event(Box::new(item)))
            }
            Ok(None) => self.end().await,
            Err(error) => Step::Failed(self.fail_attempt(error).await),
        }
    }
    async fn end(&mut self) -> Step {
        self.close().await;
        Step::End
    }
    fn copy_source_completed(&mut self) {
        if self.completed_response.is_none() {
            self.completed_response = self.primary.completed_response();
        }
    }
    fn deliver(&mut self, streamed: Streamed) -> Streamed {
        if let Streamed::Event(item) = &streamed
            && self.completed_response.is_none()
            && classify(&item.event).terminal
        {
            self.completed_response = Some(item.event.clone());
        }
        streamed
    }
    async fn stop(&mut self, error: ResponsesStreamFallbackError) -> ResponsesStreamFallbackError {
        self.close().await;
        error
    }
    fn adopt(&mut self, prepared: &PreparedHidden) {
        self.hidden_params = adoption::adopted_hidden(prepared);
        self.adopted = true;
    }
}
// The item the fallback yields: the hidden params it adopted, then the usage the first attempt reported.
fn forward(
    fallback: &FallbackState,
    mut item: StreamItem,
) -> Result<StreamItem, ResponsesStreamFallbackError> {
    adoption::apply_to_item(&mut item, &fallback.prepared);
    if let Some(partial) = fallback.usage.as_ref() {
        usage::combine_into_item(&mut item, partial)?;
    }
    Ok(item)
}
enum Step {
    Deliver(Streamed),
    Queued,
    End,
    Failed(ResponsesStreamFallbackError),
}
