use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_stream::retention::RetentionBudget;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::passthrough_stream_lifecycle::partial_usage::AnthropicPartialUsage;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::super::GatewayParts;
use super::super::bridge::logging::BridgeLogging;
use super::super::host::logging_state;
use super::NativeRequest;
use crate::app::inference::failure_logging::{FailureExit, call_exception};

// the wrapper's except branch for the native call, and a native stream that logs its own upstream error
pub(super) async fn logged(
    request: &NativeRequest,
    parts: &GatewayParts,
    input: &MessagesDispatchInput,
    answered: Result<MessagesNativeCallResult, MessagesDispatchError>,
) -> Result<MessagesNativeCallResult, MessagesDispatchError> {
    let services = parts
        .polyfill
        .as_ref()
        .ok()
        .and_then(|polyfill| polyfill.logging.as_ref());
    let (Some(state), Some(bridge)) = (request.logging.as_ref(), services) else {
        return answered;
    };
    match answered {
        Err(error) => {
            let bound = input.request.as_ref();
            let context = FailureContext {
                model: bound.map_or("", |native| native.model.as_str()),
                provider: bound.and_then(|native| native.custom_llm_provider.as_deref()),
                redactor: &request.host.anthropic.redactor,
            };
            let failed = context.dispatch(&error);
            let exception = failure_facts(&failed.class, failed.message, failed.status);
            bridge.log_failure(state, exception).await;
            Err(error)
        }
        Ok(MessagesNativeCallResult::Native(result)) => {
            let entry = match *result {
                MessagesEntryResult::Stream(inner) => MessagesEntryResult::Stream(Box::new(
                    logged_stream(request, bridge, state, inner),
                )),
                other @ (MessagesEntryResult::Response(_) | MessagesEntryResult::None) => other,
            };
            Ok(MessagesNativeCallResult::Native(Box::new(entry)))
        }
        Ok(
            other @ (MessagesNativeCallResult::Mock(_)
            | MessagesNativeCallResult::Mcp(_)
            | MessagesNativeCallResult::Responses(_)
            | MessagesNativeCallResult::Chat(_)),
        ) => Ok(other),
    }
}

// the stream's own copy of its chunks, since HostSseStream drops its log when the upstream breaks
pub(in super::super) fn logged_stream(
    request: &NativeRequest,
    bridge: &BridgeLogging,
    state: &Arc<Mutex<LoggingState>>,
    inner: Box<dyn MessagesExecuteStream>,
) -> FailureLoggedStream {
    let partial_usage = request
        .shared
        .upgrade()
        .and_then(|shared| shared.pass_through_logging.get().cloned())
        .map(|runtime| Arc::clone(&runtime.streaming.partial_usage));
    let limits = ApiLimits::default();
    FailureLoggedStream {
        inner,
        log: Some(StreamFailureLog {
            state: Arc::clone(state),
            bridge: BridgeFailure {
                exit: Arc::clone(&bridge.failure),
                success: Arc::clone(&bridge.success.handler),
            },
            partial_usage,
            redactor: request.host.anthropic.redactor.clone(),
            chunks: Vec::new(),
            budget: Some(RetentionBudget {
                max_bytes: limits.max_json_bytes,
                max_chunks: limits.max_items,
                bytes: 0,
                chunks: 0,
            }),
        }),
    }
}

pub(in super::super) struct FailureLoggedStream {
    inner: Box<dyn MessagesExecuteStream>,
    // taken by the first upstream error, so a stream logs its failure once
    log: Option<StreamFailureLog>,
}

struct BridgeFailure {
    exit: Arc<FailureExit>,
    success: Arc<OwnedSuccessHandler>,
}

struct StreamFailureLog {
    state: Arc<Mutex<LoggingState>>,
    bridge: BridgeFailure,
    // None when the server built no pass-through logging runtime
    partial_usage: Option<Arc<dyn AnthropicPartialUsage>>,
    redactor: Redactor,
    chunks: Vec<Vec<u8>>,
    budget: Option<RetentionBudget>,
}

#[async_trait]
impl MessagesExecuteStream for FailureLoggedStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next_chunk().await {
            Ok(Some(bytes)) => {
                if let Some(log) = self.log.as_mut() {
                    log.collect(&bytes);
                }
                Ok(Some(bytes))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if let Some(log) = self.log.take() {
                    log.fail(&error).await;
                }
                Err(error)
            }
        }
    }
}

impl StreamFailureLog {
    fn collect(&mut self, bytes: &[u8]) {
        let Some(budget) = self.budget.as_mut() else {
            return;
        };
        if budget.accept(bytes.len()).is_err() {
            tracing::warn!(
                "only the retained prefix of the failed messages stream bills its usage"
            );
            self.budget = None;
            return;
        }
        self.chunks.push(bytes.to_vec());
    }

    // schedule_stream_failure_logging: the chunks seen so far record their usage, then the failure handlers run
    async fn fail(self, error: &MessagesExecuteError) {
        let failed_at = self.bridge.success.clock.now();
        if let Some(usage) = &self.partial_usage {
            self.record_partial(usage.as_ref(), failed_at);
        }
        let report = FailureReport {
            exception: Arc::new(raised_facts(error)),
            traceback: String::new(),
            start_time: None,
            end_time: Some(failed_at),
        };
        self.bridge.exit.log_call(&self.state, report).await;
    }

    // the partial usage handler writes through a logging object's slot, so the request's state sits there until it returns
    fn record_partial(&self, usage: &dyn AnthropicPartialUsage, failed_at: DateTime<FixedOffset>) {
        let placeholder = match logging_state(&self.redactor, failed_at) {
            Ok(placeholder) => placeholder,
            Err(error) => {
                tracing::warn!(%error, "the failed messages stream's partial usage was not recorded");
                return;
            }
        };
        let mut held = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let body = held
            .upstream_request
            .as_ref()
            .and_then(|sent| serde_json::from_slice::<IndexMap<String, Json>>(&sent.body).ok())
            .unwrap_or_default();
        let object = StreamLoggingObject {
            slot: Mutex::new(Some(StreamLoggingState {
                logging: mem::replace(&mut *held, placeholder),
                correlation: CorrelationContext::default(),
            })),
            dispatch: Arc::new(SuccessHandlerDispatch {
                callbacks: Arc::clone(&self.bridge.success),
            }),
        };
        usage.record_partial_usage(&object, &Json::Object(body), &self.chunks);
        let restored = object
            .slot
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(recorded) = restored {
            *held = recorded.logging;
        }
    }
}

// the exception the stream raised, as the failure handlers classify it
fn raised_facts(error: &MessagesExecuteError) -> ExceptionFacts {
    if let MessagesExecuteError::Raised(raised) = error {
        return failure_facts(&raised.class, raised.message.clone(), raised.status);
    }
    call_exception(&error.to_string(), None, &[])
}
