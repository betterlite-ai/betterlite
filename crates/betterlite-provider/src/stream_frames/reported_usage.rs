use std::mem;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::stream_usage_assembly::wire::{
    CompletionTokensDetails, PromptTokensDetails,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, serde_as, skip_serializing_none};

use super::StreamUsageState;
use crate::bedrock_dispatch::frames::projection::{UsageMode, parse_body};
use crate::openai_dispatch::ReportedUsage;

#[serde_as]
#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct StreamTokens {
    #[serde_as(as = "DefaultOnNull")]
    prompt_tokens: i64,
    #[serde_as(as = "DefaultOnNull")]
    completion_tokens: i64,
    #[serde_as(as = "DefaultOnNull")]
    total_tokens: i64,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
    completion_tokens_details: Option<CompletionTokensDetails>,
    #[serde(flatten)]
    extra: JsonObject,
}

impl StreamTokens {
    pub(crate) fn fill_details(&mut self, state: &StreamUsageState) {
        let Some(reasoning) = state.reasoning_tokens() else {
            return;
        };
        let capped = i64::try_from(reasoning)
            .unwrap_or(i64::MAX)
            .min(self.completion_tokens);
        let details = self.completion_tokens_details.get_or_insert_default();
        if details.reasoning_tokens.is_none() {
            details.reasoning_tokens = Some(capped);
            details
                .text_tokens
                .get_or_insert(self.completion_tokens.saturating_sub(capped));
        }
    }
}

impl From<&StreamTokens> for UsageCounts {
    fn from(tokens: &StreamTokens) -> Self {
        Self {
            prompt: Some(tokens.prompt_tokens),
            completion: Some(tokens.completion_tokens),
            cache_creation: tokens.cache_creation_input_tokens,
            cache_read: tokens.cache_read_input_tokens,
        }
    }
}

impl ReportedUsage<StreamTokens> {
    pub(crate) fn merge(&mut self, incoming: Self) {
        // A later token report can be more complete without supplying a new price.
        if incoming.cost.is_some() {
            self.cost = incoming.cost;
        }
        let next = incoming.tokens;
        let counts = absorb_usage_counts(UsageCounts::from(&self.tokens), UsageCounts::from(&next));
        let current = &mut self.tokens;
        current.prompt_tokens = counts.prompt.unwrap_or_default();
        current.completion_tokens = counts.completion.unwrap_or_default();
        current.total_tokens = current
            .prompt_tokens
            .saturating_add(current.completion_tokens);
        current.cache_creation_input_tokens = counts.cache_creation;
        current.cache_read_input_tokens = counts.cache_read;
        if let Some(mut details) = next.prompt_tokens_details {
            if let Some(previous) = current.prompt_tokens_details.take() {
                details.cache_creation_token_details = details
                    .cache_creation_token_details
                    .or(previous.cache_creation_token_details);
                details.web_search_requests =
                    details.web_search_requests.or(previous.web_search_requests);
                details.google_maps_grounding_requests = details
                    .google_maps_grounding_requests
                    .or(previous.google_maps_grounding_requests);
            }
            current.prompt_tokens_details = Some(details.mirrored());
        }
        if next.completion_tokens_details.is_some() {
            current.completion_tokens_details = next.completion_tokens_details;
        }
        if !next.extra.is_empty() {
            current.extra = next.extra;
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Incoming {
    pub(crate) usage: Option<ReportedUsage<StreamTokens>>,
    #[serde(flatten)]
    pub(crate) body: JsonObject,
}

#[derive(Serialize)]
pub(crate) struct Outgoing<Body, Tokens> {
    #[serde(flatten)]
    pub(crate) body: Body,
    pub(crate) usage: ReportedUsage<Tokens>,
}

#[derive(Default)]
pub struct Accumulator {
    observed: StreamUsageState,
    closing: Option<(Chunk, UsageMode)>,
    usage: ReportedUsage<StreamTokens>,
}

impl Accumulator {
    pub fn push(
        &mut self,
        event: &[u8],
        model: &str,
        mode: UsageMode,
    ) -> Result<Option<JsonObject>, ChunkError> {
        let incoming: Incoming = serde_json::from_slice(event)?;
        if let UsageMode::Typed = mode {
            let record: StreamRecord = serde_json::from_slice(event)?;
            self.observed.observe(&record);
        }
        let Some(mut projected) = parse_body(incoming.body, model, incoming.usage.is_some())?
        else {
            return Ok(None);
        };
        let body = if is_empty(&projected.chunk, &projected.extensions) {
            None
        } else {
            Some(projected.render()?)
        };
        if let Some(report) = incoming.usage {
            self.usage.merge(report);
            // Only the stream identity belongs to the closing frame.
            projected.chunk.choices = Vec::new();
            self.closing = Some((projected.chunk, mode));
        }
        Ok(body)
    }

    pub fn finish(&mut self) -> Result<Option<JsonObject>, ChunkError> {
        let finished = mem::take(self);
        let Some((mut chunk, mode)) = finished.closing else {
            return Ok(None);
        };
        chunk.choices.push(Choice {
            index: 0,
            delta: Delta::default(),
            finish_reason: None,
            logprobs: None,
        });
        let body = mode.with_usage(chunk, finished.usage, &finished.observed)?;
        Ok(Some(body))
    }
}

fn is_empty(chunk: &Chunk, extensions: &[Option<Json>]) -> bool {
    chunk.choices.iter().all(|choice| {
        choice.finish_reason.is_none() && choice.logprobs.is_none() && empty_delta(&choice.delta)
    }) && !extensions
        .iter()
        .any(|extension| matches!(extension, Some(Json::Object(fields)) if !fields.is_empty()))
}

fn empty_delta(delta: &Delta) -> bool {
    delta.content.as_deref().is_none_or(str::is_empty)
        && delta.role.as_deref().is_none_or(str::is_empty)
        && delta.refusal.as_deref().is_none_or(str::is_empty)
        && delta.reasoning_content.as_deref().is_none_or(str::is_empty)
        && delta.tool_calls.as_ref().is_none_or(Vec::is_empty)
        && delta.function_call.is_none()
        && delta.thinking_blocks.as_ref().is_none_or(Vec::is_empty)
}
