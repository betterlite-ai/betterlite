use std::{iter::once, mem, sync::Arc};

use super::attempts::{
    generic_failure, message_tokens, response_terminal, total_tokens, usage_fields, usage_tokens,
};
use super::{Attempt, Callbacks};
use crate::completion_ports::error_classes::context;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_sse_events::decode_messages_sse_value;
use betterlite_core::api::responses_stream_primitives::decode::decode_responses_stream_value;
use betterlite_error::{
    error::ErrorClass, facts::ResponseFacts, parse::extract_facts, status::status_error_class,
};
use betterlite_logging::prometheus_usage::usage_object::integer;
use betterlite_logging::{datadog_llm_obs::values::as_text, payload::response::object_field};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::stream::SseParser;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream, error::GenericError,
};
use betterlite_sdk::router_generic::{
    ANTHROPIC_MESSAGES,
    ports::{MessagesCall, MessagesCallAnswer, MessagesStreamSource},
};
use betterlite_sdk::{call_setup::RequestMap, call_wrapper::error::plain_error};
pub type MessagesCallbacks = Callbacks<dyn MessagesCall>;
pub type ExecutorCallbacks = Callbacks<dyn GenericCallExecutor>;
type MessagesAnswer = Result<MessagesCallAnswer, GenericError>;
#[async_trait]
impl<T: MessagesCall + ?Sized> MessagesCall for Callbacks<T> {
    async fn call(&self, input: MessagesNativeCallInput) -> MessagesAnswer {
        let attempt = self.stamped(ANTHROPIC_MESSAGES, &input.forwarded);
        let mut result = match self.inner.call(input).await {
            Ok(answer) => answer,
            Err(error) => {
                generic_failure(&attempt, &error).await;
                return Err(error);
            }
        };
        result.answer = match result.answer {
            MessagesEntryResult::Response(body) => {
                let usage = usage_fields(&body).cloned().unwrap_or_default();
                attempt.success(message_tokens(usage));
                MessagesEntryResult::Response(body)
            }
            MessagesEntryResult::None => MessagesEntryResult::None,
            MessagesEntryResult::Stream(inner) => {
                MessagesEntryResult::Stream(Box::new(MessagesStream {
                    inner,
                    source: Arc::clone(&result.source),
                    monitor: Monitor::new(attempt),
                }))
            }
        };
        Ok(result)
    }
}
#[async_trait]
impl<T: GenericCallExecutor + ?Sized> GenericCallExecutor for Callbacks<T> {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let attempt = self.stamped(&request.call_type, &request.args);
        match self.inner.call(request).await {
            Ok(GenericOutcome::Stream(inner)) => {
                let monitor = Monitor::new(attempt);
                let stream = ExecutorStream { inner, monitor };
                Ok(GenericOutcome::Stream(Box::new(stream)))
            }
            Ok(GenericOutcome::Json(body)) => {
                let name = attempt.call_type.as_str();
                if name == "text_completion"
                    && object_field(&body, "kind").and_then(as_text) == Some("chunks")
                    && let Some(Json::Object(error)) = object_field(&body, "error")
                    && let Some(Json::Text(message)) = error.get("message")
                {
                    let code = integer(error.get("provider_status"));
                    let class =
                        provider_class(code.and_then(|raw| u16::try_from(raw).ok()), message);
                    let headers = error.get("response_headers").and_then(|fields| {
                        let value = object_field(fields, "retry-after").and_then(as_text)?;
                        Some(once(("retry-after".to_owned(), value.to_owned())).collect())
                    });
                    attempt.failure(&class, headers.as_ref()).await;
                    return Ok(GenericOutcome::Json(body));
                }
                let text = matches!(name, "text_completion" | "atext_completion");
                if !text || object_field(&body, "router_chat_messages").is_none() {
                    attempt.success(total_tokens(&body));
                }
                Ok(GenericOutcome::Json(body))
            }
            Ok(reply @ GenericOutcome::Http(_)) => Ok(reply),
            Ok(reply @ GenericOutcome::Bytes(_)) => {
                attempt.success(0);
                Ok(reply)
            }
            Err(error) => {
                generic_failure(&attempt, &error).await;
                Err(error)
            }
        }
    }
}
pub(super) fn provider_class(status: Option<u16>, message: &str) -> ErrorClass {
    let mut facts = extract_facts(message.as_bytes(), status);
    facts.response = ResponseFacts::base_llm_exception(status);
    status_error_class(&facts, message, "provider", None, None)
        .unwrap_or_else(|| plain_error(message))
}
fn classify(error: &MessagesExecuteError) -> ErrorClass {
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
impl Monitor {
    fn new(attempt: Attempt) -> Self {
        Self {
            attempt: Some(attempt),
            parser: None,
            usage: RequestMap::new(),
        }
    }
    // The endpoint relay yields JSON payloads, while native messages can split an SSE event over reads.
    fn events<F>(&mut self, bytes: Option<&[u8]>, responses: bool, chunks: &F) -> Vec<Json>
    where
        F: Fn() -> Option<Vec<Json>>,
    {
        let limits = ApiLimits::default();
        // The relay retains the decoded terminal if adding usage put it over the provider limit.
        if responses && bytes.is_some_and(|part| part.len() > limits.max_event_bytes) {
            return chunks().unwrap_or_default();
        }
        if self.parser.is_none()
            && let Some(part) = bytes
            && let Ok(payload) = decode_responses_stream_value(part, &limits)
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
            .filter_map(|frame| decode_responses_stream_value(frame, &limits).ok())
            .collect()
    }
    async fn observe<F>(&mut self, step: Result<&Option<Vec<u8>>, FailedChunk<'_>>, chunks: F)
    where
        F: Fn() -> Option<Vec<Json>>,
    {
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        let bytes = match step {
            Ok(part) => part.as_deref(),
            Err(FailedChunk::Messages(err)) => return attempt.failure(&classify(err), None).await,
            Err(FailedChunk::Executor(error)) => {
                if attempt.call_type != "atext_completion" || chunks().is_some() {
                    generic_failure(&attempt, error).await;
                }
                return;
            }
        };
        let responses = matches!(attempt.call_type.as_str(), "responses" | "aresponses");
        for value in self.events(bytes, responses, &chunks) {
            if responses {
                match response_terminal(&value, &attempt) {
                    Err(class) => return attempt.failure(&class, None).await,
                    Ok(true) => return attempt.success(total_tokens(&value)),
                    Ok(false) => continue,
                }
            }
            if let Some(error) = decode_messages_sse_value(&value).messages_error() {
                let class = provider_class(Some(error.status), &error.message);
                return attempt.failure(&class, None).await;
            }
            self.record(&value, &attempt);
        }
        if bytes.is_some() {
            self.attempt = Some(attempt);
        } else if responses {
            let message = "responses stream ended before a terminal event".to_owned();
            let class = ErrorClass::ApiConnection(Box::new(context(message, None, None)));
            attempt.failure(&class, None).await;
        } else {
            self.finish(&attempt, &chunks);
        }
    }
    fn finish(&mut self, attempt: &Attempt, read_chunks: &dyn Fn() -> Option<Vec<Json>>) {
        if attempt.call_type == "atext_completion" {
            if let Some(assembled) = read_chunks().and_then(|rows| rows.into_iter().next()) {
                attempt.success(total_tokens(&assembled));
            }
            return;
        }
        let chunks = self.usage.is_empty().then(read_chunks).flatten();
        for chunk in chunks.into_iter().flatten() {
            self.record(&chunk, attempt);
        }
        if attempt.call_type == ANTHROPIC_MESSAGES {
            attempt.success(message_tokens(mem::take(&mut self.usage)));
        } else {
            attempt.success(usage_tokens(Some(&self.usage)));
        }
    }
    fn record(&mut self, event: &Json, attempt: &Attempt) {
        let message = object_field(event, "message").unwrap_or(event);
        let Some(usage) = usage_fields(message) else {
            return;
        };
        if attempt.call_type != ANTHROPIC_MESSAGES {
            self.usage.clone_from(usage);
            return;
        }
        // Only Messages splits input, caches and cumulative output across different events.
        let tokens = ["input_tokens", "output_tokens"];
        let totals = ["iterations", "total_tokens"];
        let cache = ["cache_read_input_tokens", "cache_creation_input_tokens"];
        for key in tokens.into_iter().chain(totals).chain(cache) {
            if let Some(count) = usage.get(key) {
                self.usage.insert(key.to_owned(), count.clone());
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
