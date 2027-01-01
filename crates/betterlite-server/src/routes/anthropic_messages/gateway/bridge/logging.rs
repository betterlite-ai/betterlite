use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use super::super::GatewayParts;
use super::super::chat::{GatewayChatCompletion, GatewayChatError};
use super::super::chunk_source::GatewayChunkSource;
use async_trait::async_trait;
use betterlite_core::api::messages_chat_call::records::CompletionArguments;
use betterlite_core::api::messages_chat_call::seams::ChatCompletion;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_failure::{FailureReport, FailureTiming};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::LoggingState;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::messages_call::CONTEXT_CLASS;
use chrono::{DateTime, FixedOffset};
use tokio::sync::OnceCell;

use super::super::host::{self, GatewayHost};
use super::super::port::stream::StreamServices;
use super::super::render;
use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::MessagesCallError;

pub(in super::super) struct BridgeLogging {
    pub(in super::super) clock: host::Clock,
    pub(in super::super) streams: Arc<StreamServices>,
    pub(in super::super) success: SuccessExit,
    // the wrapper's except branch: a failed call logs on the request's state, a failed summary on its own
    pub(in super::super) failure: Arc<FailureExit>,
    pub(super) loggers: Arc<dyn LoggerResolver>,
    pub(super) redactor: Arc<Redactor>,
}

impl BridgeLogging {
    // the @client wrapper's except branch, with end_time the moment the call failed
    pub(in super::super) async fn log_failure(
        &self,
        state: &Arc<Mutex<LoggingState>>,
        exception: ExceptionFacts,
        timing: FailureTiming,
    ) {
        let report = FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: Some(timing.start_time),
            end_time: Some(timing.end_time),
        };
        self.failure.log_call(state, report).await;
    }
}

pub(super) struct HandlerState<'request> {
    slot: &'request Mutex<LoggingState>,
    pub(super) state: LoggingState,
}

impl<'request> HandlerState<'request> {
    pub(super) fn take(
        slot: &'request Mutex<LoggingState>,
        host: &GatewayHost,
    ) -> Result<Self, MessagesCallError> {
        let state = host::logging_state(&host.anthropic.redactor, (host.clock)())
            .map_err(|error| render::plain(error.to_string()))?;
        let mut borrowed = Self { slot, state };
        borrowed.exchange();
        Ok(borrowed)
    }

    fn exchange(&mut self) {
        let mut shared = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        mem::swap(&mut *shared, &mut self.state);
        // The adapter writes call_type, stream_options and message id. xAI still posts errors to the shared details.
        mem::swap(
            &mut shared.model_call_details,
            &mut self.state.model_call_details,
        );
    }
}

impl Drop for HandlerState<'_> {
    fn drop(&mut self) {
        self.exchange();
    }
}

pub(in super::super) struct ChatLog {
    pub(in super::super) state: Arc<Mutex<LoggingState>>,
    pub(in super::super) exit: Option<SuccessExit>,
    pub(in super::super) failure: Option<Arc<FailureExit>>,
    pub(in super::super) reply: Mutex<Option<FullReply>>,
}

impl ChatLog {
    pub(super) fn finish(self) {
        let Some(exit) = self.exit else {
            return;
        };
        let Some(reply) = self
            .reply
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return;
        };
        let deferred = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred
            .defer_async_logging;
        // Only the route's outer exit can wait for post-call guardrails.
        if !deferred {
            exit.log_full_reply(&self.state, reply);
        }
    }
}

pub(in super::super) fn message_exception(error: &MessagesCallError) -> ExceptionFacts {
    if let MessagesCallError::Context(context) = error {
        return failure_facts(CONTEXT_CLASS, context.message.clone(), Some(context.status));
    }
    if let MessagesCallError::Call(failure) = error
        && let Some(class) = &failure.error_type
        && class.starts_with(char::is_uppercase)
    {
        return failure_facts(class, failure.message.clone(), failure.status);
    }
    call_exception(&error.to_string(), Some(error.status()), &[])
}

pub(in super::super) struct Attempt<'call> {
    pub(in super::super) log: &'call BridgeLogging,
    state: Arc<Mutex<LoggingState>>,
    started: DateTime<FixedOffset>,
    inner: OnceCell<(DateTime<FixedOffset>, String)>,
    // the @client wrapper also raises hook rejections, and those carry no provider
    wrapper: bool,
    pub(in super::super) failed_at: Option<DateTime<FixedOffset>>,
}

pub(in super::super) async fn finish<T>(
    attempt: Option<Attempt<'_>>,
    outcome: Result<T, MessagesCallError>,
) -> Result<T, MessagesCallError>
where
    T: Send,
{
    let Err(error) = outcome else {
        return outcome;
    };
    if let Some(record) = attempt {
        record.report(&error).await;
    }
    Err(error)
}

impl<'call> Attempt<'call> {
    pub(in super::super) fn start(
        parts: &'call GatewayParts,
        state: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Option<Self> {
        let log = parts.polyfill.as_ref().ok()?.logging.as_ref()?;
        Some(Self {
            log,
            state: Arc::clone(state?),
            started: (log.clock)(),
            inner: OnceCell::new(),
            wrapper: false,
            failed_at: None,
        })
    }

    pub(in super::super) const fn of_wrapper(mut self) -> Self {
        self.wrapper = true;
        self
    }

    pub(in super::super) async fn report(&self, error: &MessagesCallError) {
        let end_time = self.failed_at.unwrap_or_else(|| (self.log.clock)());
        let mut exception = message_exception(error);
        let start_time = if let Some((started, provider)) = self.inner.get() {
            exception.llm_provider = Some(provider.clone());
            *started
        } else {
            // a wrapper's failed_at is set only when the send itself failed
            if !self.wrapper || self.failed_at.is_some() {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                exception
                    .llm_provider
                    .clone_from(&state.custom_llm_provider);
            }
            self.started
        };
        if exception.class_name == "RateLimitError" {
            exception.category = Some("vendor_rate_limit".to_owned());
        }
        let timing = FailureTiming {
            start_time,
            end_time,
        };
        self.log.log_failure(&self.state, exception, timing).await;
    }
}

// Context preparation can run a separate summary before the inner completion starts.
pub(super) struct TimedChat<'call> {
    pub(super) chat: GatewayChatCompletion,
    pub(super) attempt: Option<&'call Attempt<'call>>,
    pub(super) provider: &'call str,
}

impl TimedChat<'_> {
    async fn timed<Call, Reply>(&self, call: Call) -> Result<Reply, GatewayChatError>
    where
        Call: Future<Output = Result<Reply, GatewayChatError>> + Send,
    {
        let Some(attempt) = self.attempt else {
            return call.await;
        };
        let started = (attempt.log.clock)();
        call.await.inspect_err(|_| {
            let _recorded = attempt.inner.set((started, self.provider.to_owned()));
        })
    }
}

#[async_trait]
impl ChatCompletion for TimedChat<'_> {
    type Source = GatewayChunkSource;
    type Error = GatewayChatError;

    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, Self::Error> {
        self.timed(self.chat.complete(arguments)).await
    }

    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error> {
        self.timed(self.chat.stream(arguments)).await
    }
}
