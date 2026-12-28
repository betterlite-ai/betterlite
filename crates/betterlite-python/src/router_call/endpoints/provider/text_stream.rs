mod tests;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_openai::fireworks_ai_text_completion::request::project_completion_request;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_execution::{
    CompletionSend,
    catalog::{CompletionCatalog, route_for},
    http::HttpCompletionConstructor,
};
use betterlite_openai::text_completion_policy::transform_completion_request;
use betterlite_openai::text_completion_transport::{
    TextCompletionConfigs, TextCompletionTransport,
    call::{SentCompletion, TextCompletionOutcome},
    error::TextCompletionFailure,
    sdk::SdkError,
    stream::CompletionStream,
};
use betterlite_openai::together_ai_completion;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::response::TextUsage;
use futures_util::StreamExt as _;
use serde::Deserialize;
use uuid::Uuid;

use crate::moderation::{
    session::TextSession,
    text::{StreamBudget, StreamSender},
};

#[derive(Default)]
pub(super) struct TextStream(Arc<Mutex<History>>);

#[derive(Default)]
struct History {
    parser: SseParser,
    budget: StreamBudget,
    counts: UsageCounts,
}

#[derive(Deserialize)]
struct Report {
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
        let shared = Arc::clone(&self.0);
        let source = stream.map(move |item| {
            let bytes = item?;
            let mut history = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let frames = history.parser.push(&bytes)?;
            history.record(frames)?;
            Ok(bytes)
        });
        SentCompletion::Stream(Box::pin(source))
    }

    pub(super) fn finish(self) -> Result<Option<TextUsage>, SdkError> {
        let mut history = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let final_frames = history.parser.finish();
        history.record(final_frames)?;
        let counts = history.counts;
        Ok(counts
            .prompt
            .zip(counts.completion)
            .map(|(prompt_tokens, completion_tokens)| TextUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
            }))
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
                facts: Arc::default(),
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
