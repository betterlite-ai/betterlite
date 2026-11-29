pub mod adoption;
pub mod continuation;
pub mod error;
pub mod events;
pub mod identity;
pub mod ports;
mod recovery;
mod state;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod usage;

mod tests;

use std::collections::VecDeque;

use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponseApiUsage;

use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::chat_stream_fallback::ports::StreamFailure;
use crate::chat_stream_fallback::responses_usage::partial_responses_usage;
use crate::router_predicates::JsonMap;

use adoption::{StreamItem, Streamed};
use error::ResponsesStreamFallbackError;
use events::MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS;
use ports::{Arguments, FallbackLauncher, PrimaryStream, WrapperState};
use state::{FallbackState, Phase};

// Router._aresponses_streaming_iterator: the first attempt's iterator, repointed when a fallback takes over.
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

    // FallbackResponsesStreamWrapper.__anext__ over stream_with_fallbacks' generator.
    pub async fn next(&mut self) -> Result<Option<Streamed>, ResponsesStreamFallbackError> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Ok(Some(self.deliver(Streamed::Event(Box::new(item)))));
            }
            if let Some(error) = self.pending.take() {
                return Err(error);
            }
            match self.pull().await {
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

    // FallbackResponsesStreamWrapper.aclose on a client disconnect: the generator's finally, run once.
    pub async fn close(&mut self) {
        self.finish().await;
    }

    async fn pull(&mut self) -> Step {
        match self.phase {
            Phase::Primary => self.pull_primary().await,
            Phase::Fallback => self.pull_fallback().await,
            Phase::Empty => self.end().await,
            Phase::Finished => Step::End,
        }
    }

    // The async for over the source iterator, with the lifecycle events of a response nobody has started yet held back.
    async fn pull_primary(&mut self) -> Step {
        loop {
            match self.primary.next_item().await {
                Ok(Some(item)) => {
                    if self.holds_event(&item) {
                        self.held.push_back(item);
                        continue;
                    }
                    if self.held.is_empty() {
                        return Step::Deliver(Streamed::Event(Box::new(item)));
                    }
                    self.ready = std::mem::take(&mut self.held);
                    self.ready.push_back(item);
                    return Step::Queued;
                }
                Ok(None) => {
                    if let Some(item) = self.held.pop_front() {
                        self.ready = std::mem::take(&mut self.held);
                        self.phase = Phase::Empty;
                        return Step::Deliver(Streamed::Event(Box::new(item)));
                    }
                    return self.end().await;
                }
                Err(failure) => return self.recover(failure).await,
            }
        }
    }

    // The async for over the fallback iterator; every item carries the adopted hidden params and the merged usage.
    async fn pull_fallback(&mut self) -> Step {
        let Some(mut fallback) = self.fallback.take() else {
            return self.end().await;
        };
        let outcome = fallback.stream.next_item().await;
        match outcome {
            Ok(Some(mut item)) => {
                adoption::apply_to_item(&mut item, &fallback.prepared);
                let combined = fallback.usage.as_ref().map_or(Ok(()), |partial| {
                    usage::combine_into_item(&mut item, partial)
                });
                self.fallback = Some(fallback);
                match combined {
                    Ok(()) => {
                        self.fallback_yielded = true;
                        Step::Deliver(Streamed::Event(Box::new(item)))
                    }
                    Err(error) => Step::Failed(
                        self.fail_attempt(ResponsesStreamFallbackError::Usage(error))
                            .await,
                    ),
                }
            }
            Ok(None) => {
                self.fallback = Some(fallback);
                self.end().await
            }
            Err(stream_failure) => {
                let error = recovery::raised(&stream_failure);
                self.fallback = Some(fallback);
                Step::Failed(self.fail_attempt(error).await)
            }
        }
    }

    async fn end(&mut self) -> Step {
        self.finish().await;
        Step::End
    }

    // stream_with_fallbacks' shielded finally: the attempt closes the fallback stream, then the source.
    async fn finish(&mut self) {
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

    // __anext__'s StopAsyncIteration arm: the iterator's own latched terminal event, when none was sniffed.
    fn copy_source_completed(&mut self) {
        if self.completed_response.is_none() {
            self.completed_response = self.primary.completed_response();
        }
    }

    // __anext__'s terminal sniff: the first terminal event the wrapper forwards is the completed_response.
    fn deliver(&mut self, streamed: Streamed) -> Streamed {
        if let Streamed::Event(item) = &streamed {
            if self.completed_response.is_none() && events::is_terminal(&item.event) {
                self.completed_response = Some(item.event.clone());
            }
        }
        streamed
    }

    // _responses_stream_holds_event: only a lifecycle event, and only while the buffer has room.
    fn holds_event(&self, item: &StreamItem) -> bool {
        self.held.len() < MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS && events::is_pre_output(&item.event)
    }

    async fn stop(&mut self, error: ResponsesStreamFallbackError) -> ResponsesStreamFallbackError {
        self.finish().await;
        error
    }

    fn replay_held(&mut self) {
        self.ready.append(&mut self.held);
    }

    fn partial_usage(&self) -> Option<ResponseApiUsage> {
        partial_responses_usage(
            &self.primary.collected_chunks(),
            self.primary.completed_response().as_ref(),
        )
    }

    fn adopt(&mut self, prepared: &PreparedHidden) {
        self.hidden_params = adoption::adopted_hidden(prepared);
        self.adopted = true;
    }
}

// One step of the generator the wrapper drives: an event, the queued ones ahead of it, the end, or the error.
enum Step {
    Deliver(Streamed),
    Queued,
    End,
    Failed(ResponsesStreamFallbackError),
}
