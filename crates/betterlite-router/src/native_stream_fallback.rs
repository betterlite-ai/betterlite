pub mod adoption;
pub mod events;
pub mod ports;
mod recovery;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tests;

use std::collections::VecDeque;
use std::mem::take;

// ast-grep-ignore: no-long-names
use betterlite_core::api::messages_agentic_stream::is_server_fulfilled_tool_leak_error;
use betterlite_core::api::messages_sse_events::render::ResponseEventsError;
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::chat_stream_fallback::ports::StreamFailure;
use crate::fallback_attempts::error::FallbackError;
use crate::router_predicates::JsonMap;
use ports::{Arguments, FallbackLauncher, FallbackStream, PrimaryStream, WrapperState};

// Router builds every Anthropic fallback exception with this provider name
pub(crate) const PROVIDER: &str = "anthropic";

#[derive(Debug, Error)]
pub enum NativeStreamFallbackError {
    #[error("the messages stream raised {class:?}")]
    Raised { class: ErrorClass },
    #[error(transparent)]
    Preparation(#[from] FallbackError),
    #[error("the non-streaming fallback could not be rendered: {0}")]
    ResponseEvents(#[from] ResponseEventsError),
}

// FallbackAwareAnthropicMessagesStream's readers: the adopted source's identity, not the failed attempt's.
pub struct StreamIdentity<'stream> {
    pub model: Option<&'stream str>,
    pub hidden_params: &'stream JsonObject,
    pub adopted: bool,
}

impl<'stream> From<&'stream NativeStreamFallback> for StreamIdentity<'stream> {
    fn from(stream: &'stream NativeStreamFallback) -> Self {
        Self {
            model: stream.source_model.as_deref(),
            hidden_params: &stream.hidden_params,
            adopted: matches!(stream.adoption, Adoption::Fallback),
        }
    }
}

pub(super) struct FallbackState {
    pub(super) stream: Box<dyn FallbackStream>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Primary,
    Fallback,
    Empty,
    Finished,
}

pub(super) enum Step {
    Deliver(Vec<u8>),
    Queued,
    End,
    Failed(NativeStreamFallbackError),
}

// Router._aanthropic_messages_streaming_iterator: hold the primary's lifecycle frames until it commits.
pub struct NativeStreamFallback {
    primary: Box<dyn PrimaryStream>,
    launcher: Box<dyn FallbackLauncher>,
    source_model: Option<String>,
    hidden_params: JsonObject,
    adoption: Adoption,
    held: Vec<Vec<u8>>,
    ready: VecDeque<Vec<u8>>,
    pending: Option<NativeStreamFallbackError>,
    fallback: Option<FallbackState>,
    phase: Phase,
    done: bool,
    has_generated_content: bool,
    arguments: Arguments,
    kwargs: JsonMap,
}

impl NativeStreamFallback {
    #[must_use]
    pub fn new(
        primary: Box<dyn PrimaryStream>,
        launcher: Box<dyn FallbackLauncher>,
        state: WrapperState,
        arguments: Arguments,
    ) -> Self {
        let source_model = primary.model();
        let has_generated_content = !arguments.can_fall_back;
        Self {
            primary,
            launcher,
            source_model,
            hidden_params: state.hidden_params,
            adoption: Adoption::Attempt,
            held: Vec::new(),
            ready: VecDeque::new(),
            pending: None,
            fallback: None,
            phase: Phase::Primary,
            done: false,
            has_generated_content,
            kwargs: arguments.kwargs.clone(),
            arguments,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, NativeStreamFallbackError> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(frame));
            }
            if let Some(error) = self.pending.take() {
                self.done = true;
                return Err(error);
            }
            // a raised error closes the iterator: every later call ends it, as an exhausted generator does
            if self.done {
                return Ok(None);
            }
            let step = match self.phase {
                Phase::Primary => self.pull_primary().await,
                Phase::Fallback => self.pull_fallback().await,
                Phase::Empty => self.end().await,
                Phase::Finished => Step::End,
            };
            match step {
                Step::Deliver(frame) => return Ok(Some(frame)),
                Step::Queued => {}
                Step::End => {
                    self.phase = Phase::Finished;
                    return Ok(None);
                }
                Step::Failed(error) => self.pending = Some(error),
            }
        }
    }

    pub async fn close(&mut self) {
        if self.phase == Phase::Finished {
            return;
        }
        self.phase = Phase::Finished;
        if let Some(mut fallback) = self.fallback.take() {
            fallback.stream.close().await;
        }
        self.primary.close().await;
    }

    // The async for over the first attempt, with each chunk classified before it reaches the client.
    async fn pull_primary(&mut self) -> Step {
        loop {
            let chunk = match self.primary.next_chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => return self.finish_primary().await,
                Err(failure) => return recovery::recover(self, failure).await,
            };
            match self.classify(chunk) {
                ChunkOutcome::Forward(frame) => return Step::Deliver(frame),
                ChunkOutcome::Queued => return Step::Queued,
                ChunkOutcome::Hold => {}
                ChunkOutcome::Failed(failure) => return recovery::recover(self, failure).await,
            }
        }
    }

    // A ping passes live behind held lifecycle frames; content, the cap, or a finished error flushes them.
    fn classify(&mut self, chunk: Vec<u8>) -> ChunkOutcome {
        if events::is_ping_chunk(&chunk) && !self.has_generated_content {
            return ChunkOutcome::Forward(chunk);
        }
        if events::commits_now(&chunk, self.has_generated_content, self.held.len()) {
            self.has_generated_content = true;
        }
        let window = if self.has_generated_content {
            None
        } else {
            let mut window = Vec::new();
            for held in &self.held {
                window.extend_from_slice(held);
            }
            window.extend_from_slice(&chunk);
            Some(window)
        };
        let error_event = window.as_deref().and_then(events::error_event);
        let retriable_pending_error = error_event.as_ref().is_some_and(|event| {
            let retriable = event.status == 429 || event.status >= 500;
            // ast-grep-ignore: no-long-names
            retriable && !is_server_fulfilled_tool_leak_error(&chunk)
        });
        if let Some(failure) = self.refusal(window.as_deref(), error_event.is_some()) {
            return ChunkOutcome::Failed(failure);
        }
        if !self.has_generated_content && !retriable_pending_error && error_event.is_none() {
            self.held.push(chunk);
            return ChunkOutcome::Hold;
        }
        if retriable_pending_error && let Some(event) = error_event {
            return ChunkOutcome::Failed(recovery::detected_error(
                &event,
                &self.arguments.model_group,
            ));
        }
        self.ready.extend(take(&mut self.held));
        self.ready.push_back(chunk);
        ChunkOutcome::Queued
    }

    // A safeguard refusal before any error event falls back only when a content-policy target exists.
    fn refusal(&self, window: Option<&[u8]>, saw_error: bool) -> Option<StreamFailure> {
        if self.has_generated_content || saw_error || !self.arguments.refusal_fallback_available {
            return None;
        }
        let details = events::refusal_stop_details(window?)?;
        recovery::detected_refusal(&details, &self.arguments.model_group)
    }

    // The source ending: flush what it held, then close once the queue drains.
    async fn finish_primary(&mut self) -> Step {
        if self.held.is_empty() {
            return self.end().await;
        }
        self.ready.extend(take(&mut self.held));
        self.phase = Phase::Empty;
        Step::Queued
    }

    async fn pull_fallback(&mut self) -> Step {
        let Some(mut fallback) = self.fallback.take() else {
            return self.end().await;
        };
        let outcome = fallback.stream.next_chunk().await;
        self.fallback = Some(fallback);
        match outcome {
            Ok(Some(frame)) => Step::Deliver(frame),
            Ok(None) => self.end().await,
            Err(failure) => {
                let error = recovery::raised(&failure);
                Step::Failed(self.stop(error).await)
            }
        }
    }

    async fn end(&mut self) -> Step {
        self.close().await;
        Step::End
    }

    async fn stop(&mut self, error: NativeStreamFallbackError) -> NativeStreamFallbackError {
        self.close().await;
        error
    }

    // FallbackAwareAnthropicMessagesStream.adopt_fallback_source and its hidden-params merge.
    fn merge_hidden(&mut self, prepared: &PreparedHidden) {
        self.hidden_params = adoption::merged(&self.hidden_params, prepared);
        self.adoption = Adoption::Fallback;
    }
}

enum ChunkOutcome {
    Forward(Vec<u8>),
    Hold,
    Queued,
    Failed(StreamFailure),
}

// Which source's identity the wrapper exposes: the failed attempt's, or an adopted fallback's.
#[derive(Clone, Copy)]
enum Adoption {
    Attempt,
    Fallback,
}
