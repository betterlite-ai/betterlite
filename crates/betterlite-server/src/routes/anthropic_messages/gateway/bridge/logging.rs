use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use super::super::GatewayParts;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::messages_call::CONTEXT_CLASS;
use uuid::Uuid;

use super::super::host::{self, GatewayHost};
use super::super::port::stream::StreamServices;
use super::super::render;
use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::MessagesCallError;

pub(in super::super) struct BridgeLogging {
    pub(in super::super) streams: Arc<StreamServices>,
    pub(in super::super) success: SuccessExit,
    // the wrapper's except branch: a failed call logs on the request's state, a failed summary on its own
    pub(in super::super) failure: Arc<FailureExit>,
    pub(super) loggers: Arc<dyn LoggerResolver>,
    pub(super) redactor: Arc<Redactor>,
    pub(super) next_id: fn() -> Uuid,
}

impl BridgeLogging {
    // the @client wrapper's except branch, with end_time the moment the call failed
    pub(in super::super) async fn log_failure(
        &self,
        state: &Arc<Mutex<LoggingState>>,
        exception: ExceptionFacts,
    ) {
        let report = FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: None,
            end_time: Some(self.success.handler.clock.now()),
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

impl GatewayParts {
    pub(in super::super) async fn log_native_error(
        &self,
        state: &Arc<Mutex<LoggingState>>,
        failed: &MessagesFailure,
    ) {
        if let Ok(polyfill) = &self.polyfill
            && let Some(logging) = &polyfill.logging
        {
            let facts = failure_facts(&failed.class, failed.message.clone(), failed.status);
            logging.log_failure(state, facts).await;
        }
    }

    pub(in super::super) async fn log_error(
        &self,
        state: &Arc<Mutex<LoggingState>>,
        error: &MessagesCallError,
    ) {
        if let Ok(polyfill) = &self.polyfill
            && let Some(logging) = &polyfill.logging
        {
            let exception = message_exception(error);
            logging.log_failure(state, exception).await;
        }
    }
}

fn message_exception(error: &MessagesCallError) -> ExceptionFacts {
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
