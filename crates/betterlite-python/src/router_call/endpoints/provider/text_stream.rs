mod tests;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_stream_primitives::error_fields::{
    StreamErrorObject, error_status_and_message,
};
use betterlite_error::error::ErrorClass;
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
    error::TextCompletionFailure,
    sdk::{SdkError, status_error},
    stream::CompletionStream,
};
use betterlite_openai::together_ai_completion;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::response::TextUsage;
use futures_util::{StreamExt as _, stream};
use http::HeaderMap;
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
}

#[derive(Deserialize)]
struct Report {
    error: Option<RequestMap>,
    usage: Option<TextUsage>,
}

impl History {
    fn record(&mut self, frames: Vec<Vec<u8>>) -> Result<(), SdkError> {
        for frame in frames {
            if frame.trim_ascii() == b"[DONE]" {
                self.parser = SseParser::default();
                break;
            }
            let report: Report = serde_json::from_slice(&frame).map_err(SdkError::Decode)?;
            if let Some(error) = report.error {
                let (status, _) = error_status_and_message(StreamErrorObject::Mapping(&error));
                return Err(status_error(status, HeaderMap::new(), &frame));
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
            history.record(frames)?;
            Ok(bytes)
        });
        // An unterminated final event must fail the stream before the wrapper synthesizes a finish.
        let tail = Arc::clone(&self.history);
        let end = stream::once(async move {
            let mut history = tail.lock().unwrap_or_else(PoisonError::into_inner);
            let frames = history.parser.finish();
            history.record(frames).err().map(Err)
        });
        SentCompletion::Stream(Box::pin(source.chain(end.filter_map(ready))))
    }

    pub(super) fn failure(&self, class: ErrorClass) -> GenericError {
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

#[async_trait]
impl StreamSender for TextStream {
    async fn send(
        &self,
        session: &TextSession,
        call: CompletionSend<'_>,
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
                facts: Arc::clone(&self.facts),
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
        let begun = transport.begin(call.request, provider, &mut *call.logger)?;
        let sent = transport.send(&begun, None).await?;
        let observed = self.observe(sent);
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
