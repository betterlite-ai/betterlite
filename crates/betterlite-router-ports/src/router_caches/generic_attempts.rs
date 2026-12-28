use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_sse_events::decode_messages_sse_value;
use betterlite_core::api::passthrough_call::PassthroughCallError as Passthrough;
use betterlite_error::error::ErrorClass;
use betterlite_error::facts::ResponseFacts;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::stream::SseParser;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesStreamSource,
};

use super::attempts::{Attempt, Callbacks, total_tokens, usage_fields, usage_tokens};
use crate::completion_ports::routing::generic_failure_router;

pub type MessagesCallbacks = Callbacks<dyn MessagesCall>;
pub type ExecutorCallbacks = Callbacks<dyn GenericCallExecutor>;

impl<T: ?Sized> Callbacks<T> {
    // Generic calls reserve metadata for the provider and stamp the router's group in litellm_metadata.
    fn generic(&self, name: &str, request: &RequestMap) -> Attempt {
        let mut attempt = self.begin(name, request);
        if let Some(Json::Object(internal)) = request.get("litellm_metadata")
            && internal.contains_key("model_group")
        {
            let params = &mut attempt.params;
            if let Some(Json::Object(fields)) = params.get_mut("metadata") {
                fields.extend(internal.clone());
            } else {
                params.insert("metadata".to_owned(), Json::Object(internal.clone()));
            }
        }
        attempt
    }
}

#[async_trait]
impl<T: MessagesCall + ?Sized> MessagesCall for Callbacks<T> {
    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        let attempt = self.generic(ANTHROPIC_MESSAGES, &input.forwarded);
        let mut result = match self.inner.call(input).await {
            Ok(answer) => answer,
            Err(error) => {
                attempt.generic_failure(&error).await;
                return Err(error);
            }
        };
        result.answer = match result.answer {
            MessagesEntryResult::Response(body) => {
                attempt.success(total_tokens(&body));
                MessagesEntryResult::Response(body)
            }
            MessagesEntryResult::None => MessagesEntryResult::None,
            MessagesEntryResult::Stream(inner) => {
                MessagesEntryResult::Stream(Box::new(MessagesStream {
                    inner,
                    source: Arc::clone(&result.source),
                    monitor: Monitor::from(attempt),
                }))
            }
        };
        Ok(result)
    }
}

#[async_trait]
impl<T: GenericCallExecutor + ?Sized> GenericCallExecutor for Callbacks<T> {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let attempt = self.generic(&request.call_type, &request.args);
        match self.inner.call(request).await {
            Ok(GenericOutcome::Stream(inner)) => {
                Ok(GenericOutcome::Stream(Box::new(ExecutorStream {
                    inner,
                    monitor: Monitor::from(attempt),
                })))
            }
            Ok(GenericOutcome::Json(body)) => {
                attempt.success(total_tokens(&body));
                Ok(GenericOutcome::Json(body))
            }
            Ok(reply @ (GenericOutcome::Bytes(_) | GenericOutcome::Http(_))) => {
                attempt.success(0);
                Ok(reply)
            }
            Err(error) => {
                attempt.generic_failure(&error).await;
                Err(error)
            }
        }
    }
}

impl Attempt {
    async fn generic_failure(&self, error: &GenericError) {
        let GenericError::Failed(failure) = error else {
            return;
        };
        if matches!(failure.cause, FailureCause::Argument { .. }) {
            return;
        }
        let mut report = generic_failure_router(failure);
        // The retry bridge keeps the raw upstream exception. Cooldown also needs the provider's status.
        if let FailureCause::Passthrough(cause) = &failure.cause {
            let status = match cause {
                Passthrough::UpstreamStatus { status, .. }
                | Passthrough::Routing { status, .. } => Some(*status),
                Passthrough::Mapped(provider) => Some(provider.status_code),
                Passthrough::Resolution(_) | Passthrough::MantleEndpoint(_) => Some(400),
                Passthrough::ProviderNotFound(_) | Passthrough::Transport(_) => None,
            };
            report.class = provider_class(status, &cause.to_string());
        }
        self.failure(&report.class, report.response_headers.as_deref())
            .await;
    }
}

fn provider_class(status: Option<u16>, message: &str) -> ErrorClass {
    let mut facts = extract_facts(message.as_bytes(), status);
    facts.response = ResponseFacts::base_llm_exception(status);
    status_error_class(&facts, message, "provider", None, None)
        .unwrap_or_else(|| plain_error(message))
}

fn message_class(error: &MessagesExecuteError) -> ErrorClass {
    let status = match error {
        MessagesExecuteError::Classified(class) => return (**class).clone(),
        MessagesExecuteError::Raised(raised) => Some(raised.status.unwrap_or(500)),
        MessagesExecuteError::Transform(transform) => Some(transform.status_code()),
        MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. } => None,
    };
    provider_class(status, &error.to_string())
}

enum FailedChunk<'error> {
    Messages(&'error MessagesExecuteError),
    Executor(&'error GenericError),
}

struct Monitor {
    attempt: Option<Attempt>,
    parser: Option<SseParser>,
    usage: RequestMap,
}

impl From<Attempt> for Monitor {
    fn from(attempt: Attempt) -> Self {
        Self {
            attempt: Some(attempt),
            parser: None,
            usage: RequestMap::new(),
        }
    }
}

impl Monitor {
    // The endpoint relay yields JSON payloads, while native messages can split an SSE event over reads.
    fn events(&mut self, bytes: Option<&[u8]>) -> Vec<Json> {
        if self.parser.is_none()
            && let Some(part) = bytes
            && part.len() <= ApiLimits::default().max_event_bytes
            && let Ok(payload) = serde_json::from_slice::<Json>(part)
        {
            return vec![payload];
        }
        let parser = self.parser.get_or_insert_default();
        let frames = match bytes {
            None => parser.finish(),
            Some(part) => parser.push(part).unwrap_or_else(|error| {
                tracing::debug!(%error, "could not read deployment stream usage");
                Vec::new()
            }),
        };
        frames
            .iter()
            .filter_map(|frame| serde_json::from_slice(frame).ok())
            .collect()
    }

    async fn observe<F>(&mut self, step: Result<&Option<Vec<u8>>, FailedChunk<'_>>, chunks: F)
    where
        F: FnOnce() -> Option<Vec<Json>>,
    {
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        let bytes = match step {
            Ok(part) => part.as_deref(),
            Err(FailedChunk::Messages(error)) => {
                return attempt.failure(&message_class(error), None).await;
            }
            Err(FailedChunk::Executor(error)) => return attempt.generic_failure(error).await,
        };
        for value in self.events(bytes) {
            if let Some(error) = decode_messages_sse_value(&value).messages_error() {
                let class = provider_class(Some(error.status), &error.message);
                return attempt.failure(&class, None).await;
            }
            self.record(&value);
        }
        if bytes.is_some() {
            self.attempt = Some(attempt);
            return;
        }
        if self.usage.is_empty() {
            for chunk in chunks().iter().flatten() {
                self.record(chunk);
            }
        }
        attempt.success(usage_tokens(Some(&self.usage)));
    }

    fn record(&mut self, event: &Json) {
        // Anthropic reports input in message_start, then cumulative output in message_delta.
        let message = object_field(event, "message").unwrap_or(event);
        if let Some(usage) = usage_fields(message) {
            let input = self.usage.shift_remove("input_tokens");
            self.usage.clone_from(usage);
            if let Some(count) = input.filter(|_| usage.contains_key("output_tokens")) {
                self.usage.entry("input_tokens".to_owned()).or_insert(count);
            }
        }
    }
}

struct MessagesStream {
    inner: Box<dyn MessagesExecuteStream>,
    source: Arc<dyn MessagesStreamSource>,
    monitor: Monitor,
}

#[async_trait]
impl MessagesExecuteStream for MessagesStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        let result = self.inner.next_chunk().await;
        let step = result.as_ref().map_err(FailedChunk::Messages);
        self.monitor.observe(step, || self.source.chunks()).await;
        result
    }
}

struct ExecutorStream {
    inner: Box<dyn GenericStream>,
    monitor: Monitor,
}

#[async_trait]
impl GenericStream for ExecutorStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let inner = self.inner.as_mut();
        let result = inner.next_chunk().await;
        let step = result.as_ref().map_err(FailedChunk::Executor);
        self.monitor.observe(step, move || inner.chunks()).await;
        result
    }
    async fn close(&mut self) {
        self.monitor.attempt = None;
        self.inner.close().await;
    }
    fn hidden_params(&self) -> HiddenParams {
        self.inner.hidden_params()
    }
    fn has_buffered_provider_output(&self) -> bool {
        self.inner.has_buffered_provider_output()
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        self.inner.chunks()
    }
    fn messages(&self) -> Option<Vec<Json>> {
        self.inner.messages()
    }
    fn model(&self) -> Option<String> {
        self.inner.model()
    }
}
