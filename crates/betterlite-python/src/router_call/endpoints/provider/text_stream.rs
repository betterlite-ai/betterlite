mod tests;
use super::error::openai;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use crate::images::error::context;
use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_openai::fireworks_ai_text_completion::request::project_completion_request;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_execution::{
    CompletionSend,
    catalog::{CompletionCatalog, route_for},
    http::{HttpCompletionConstructor, UpstreamFacts},
};
use betterlite_openai::text_completion_policy::transform_completion_request;
use betterlite_openai::text_completion_transport::{
    TextCompletionConfigs, TextCompletionTransport,
    call::{SentCompletion, TextCompletionOutcome},
    error::{ErrorStatus, TextCompletionFailure},
    sdk::SdkError,
    stream::{CompletionStream, TEXT_COMPLETION_PROVIDER},
};
use betterlite_openai::together_ai_completion;
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::response::TextUsage;
use futures_util::{StreamExt as _, stream};
use serde::Deserialize;
use uuid::Uuid;

use crate::moderation::{
    session::TextSession,
    text::{StreamBudget, StreamSender},
};

#[derive(Default)]
pub(super) struct TextStream {
    history: Arc<Mutex<History>>,
    facts: Arc<Mutex<Option<UpstreamFacts>>>,
}

#[derive(Default)]
struct History {
    parser: SseParser,
    budget: StreamBudget,
    counts: UsageCounts,
    failure: Option<String>,
}

#[derive(Deserialize)]
struct Report {
    error: Option<StreamError>,
    usage: Option<TextUsage>,
}

#[derive(Deserialize)]
struct StreamError {
    message: Option<String>,
}

impl History {
    fn record(&mut self, frames: Vec<Vec<u8>>, delimited: bool) -> Result<(), SdkError> {
        for frame in frames {
            if frame.trim_ascii() == b"[DONE]" {
                self.parser = SseParser::default();
                break;
            }
            let report: Report = serde_json::from_slice(&frame).map_err(SdkError::Decode)?;
            if delimited && let Some(error) = report.error {
                let message = error
                    .message
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "text completion stream failed".to_owned());
                self.failure = Some(message.clone());
                return Err(SdkError::Other { message });
            }
            let Some(usage) = report.usage else {
                continue;
            };
            // collect_stream bounds visible chunks separately, so a full buffer can still receive a usage report.
            self.budget
                .charge(frame.len())
                .map_err(|error| SdkError::Other {
                    message: error.to_string(),
                })?;
            let incoming = UsageCounts {
                prompt: Some(usage.prompt_tokens),
                completion: Some(usage.completion_tokens),
                cache_creation: None,
                cache_read: None,
            };
            self.counts = absorb_usage_counts(self.counts, incoming);
        }
        Ok(())
    }
}

pub(super) struct TextSender<'stream> {
    pub(super) stream: &'stream TextStream,
    pub(super) asynchronous: bool,
}

impl TextStream {
    // The SDK wrapper removes usage-only chunks and synthesizes zero when usage is requested but absent.
    fn observe(&self, sent: SentCompletion) -> SentCompletion {
        let SentCompletion::Stream(stream) = sent else {
            return sent;
        };
        let shared = Arc::clone(&self.history);
        let source = stream.map(move |item| {
            let bytes = item?;
            let mut history = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let frames = history.parser.push(&bytes)?;
            history.record(frames, true)?;
            Ok(bytes)
        });
        // Keep trailing usage, but the SDK only raises errors on delimited events.
        let tail = Arc::clone(&self.history);
        let end = stream::once(async move {
            let mut history = tail.lock().unwrap_or_else(PoisonError::into_inner);
            let frames = history.parser.finish();
            history.record(frames, false).err().map(Err)
        });
        SentCompletion::Stream(Box::pin(source.chain(end.filter_map(ready))))
    }

    pub(super) fn failure(&self, class: ErrorClass, redactor: &Redactor) -> GenericError {
        let failure = self
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure
            .take();
        if let Some(message) = failure {
            // The SDK APIError has neither a status nor response headers when the stream opened successfully.
            let raw = context(
                redactor.redact_string(&message),
                class.metadata().model,
                None,
            );
            return GenericError::from(ErrorClass::Unclassified(Box::new(raw)));
        }
        let error = GenericError::from(class);
        let facts = self
            .facts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match facts {
            Some(upstream) => error.with_response_headers(ResponseHeaders::from(&upstream.headers)),
            None => error,
        }
    }

    pub(super) fn finish(self) -> Option<TextUsage> {
        let counts = self
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .counts;
        counts
            .prompt
            .zip(counts.completion)
            .map(|(prompt_tokens, completion_tokens)| TextUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
            })
    }
}

// Only the caller sees the status from the stream wrapper. The callbacks observe the raw SDK error.
pub(in crate::router_call) fn caller_error(mut error: GenericError) -> GenericError {
    if let GenericError::Failed(failure) = &mut error
        && let FailureCause::Class(ErrorClass::Unclassified(raw)) = &failure.cause
        && raw.provider.is_none()
        && let Some(model) = raw.model.as_deref()
    {
        let provider = TEXT_COMPLETION_PROVIDER;
        let mapped = openai(model, provider, None, raw.message.clone(), None);
        let wrapped = mid_stream_failure(mapped, String::new(), false, model, Some(provider));
        let status = Some(wrapped.class.metadata().status_code);
        let message = class_message(&wrapped.class);
        failure.cause = FailureCause::Class(openai(model, "openai", status, message, None));
    }
    error
}

// The blocking handler defaults a missing SDK status to 500 when it wraps the send failure.
fn opening_error(mut error: TextCompletionFailure) -> TextCompletionFailure {
    if let TextCompletionFailure::Wrapped(wrapped) = &mut error
        && wrapped.status == ErrorStatus::Missing
    {
        wrapped.status = ErrorStatus::Code(500);
    }
    error
}

#[async_trait]
impl StreamSender for TextSender<'_> {
    async fn send(
        &self,
        session: &TextSession,
        mut call: CompletionSend<'_>,
    ) -> Result<CompletionStream, TextCompletionFailure> {
        let mut deployment = call.deployment.clone();
        deployment.api_key.clone_from(&call.request.api_key);
        let executor = &session.executor;
        let catalog = executor
            .catalog
            .get(&executor.model_cost.load(), CompletionCatalog::grown);
        let provider = route_for(&deployment, &catalog).text_provider();
        let transport = TextCompletionTransport {
            constructor: HttpCompletionConstructor {
                client: executor.client.clone(),
                authorization: deployment.credential(),
                facts: Arc::clone(&self.stream.facts),
            },
            configs: TextCompletionConfigs {
                open_ai: transform_completion_request,
                fireworks_ai: project_completion_request,
                together_ai: together_ai_completion::transform_completion_request,
                text_completion_inception: transform_completion_request,
            },
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        call.request.acompletion = self.asynchronous;
        let begun = transport.begin(call.request, provider, &mut *call.logger)?;
        let sent = transport.send(&begun, None).await.map_err(opening_error)?;
        let observed = self.stream.observe(sent);
        match transport.finish(&begun, observed, &mut *call.logger)? {
            TextCompletionOutcome::Stream(stream) => Ok(stream),
            TextCompletionOutcome::Buffered(_) => {
                Err(TextCompletionFailure::Raw(SdkError::Other {
                    message: "expected a streamed text completion".to_owned(),
                }))
            }
        }
    }
}
