use betterlite_bedrock::converse_events::wire::non_empty;
use betterlite_models::call_helpers::finish_reason::map_finish_reason;
use betterlite_openai::stream::chunk::{Choice, Chunk, Delta};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_usage_assembly::UsageAssemblyError::ServerToolUse;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, response::Response, stream_chunk_builder,
};
use thiserror::Error;

use super::{Accumulator, Json, JsonObject, PRESENT, Projected, StreamRecord, reported_totals};
use crate::openai_dispatch::Report;

const MEDIA: [&str; 2] = ["audio", "images"];

#[derive(Debug, Error)]
pub enum ClosingError {
    #[error("invalid closing chunk")]
    Json(#[from] serde_json::Error),
    #[error("cannot initialize the assembly redactor")]
    Redaction(#[from] RedactionError),
    #[error("cannot assemble stream usage")]
    Assembly(#[from] AssemblyError),
}

// LiteLLM sends these deltas as the one choice of its own response, which some branches leave untiered.
pub(super) fn single(projected: &mut Projected, terminal: Option<&str>, fresh: bool) {
    if fresh {
        projected.chunk.service_tier = None;
    }
    projected.chunk.choices.truncate(1);
    projected
        .extensions
        .truncate(usize::from(terminal.is_none()));
    for choice in &mut projected.chunk.choices {
        choice.index = 0;
        if let Some(received) = terminal {
            choice.delta = Delta::default();
            choice.finish_reason = Some(map_finish_reason(received).reason.as_str().to_owned());
        }
    }
}

pub(super) fn prepare_media(
    state: &Accumulator,
    delta: &mut Delta,
    extensions: &mut [JsonObject],
    reported: bool,
) -> bool {
    let Some(first) = extensions.first_mut() else {
        return false;
    };
    let media = delta.tool_calls.is_none()
        && delta.function_call.is_none()
        && delta.content.as_deref().is_none_or(str::is_empty)
        && MEDIA.iter().any(|key| first.contains_key(*key));
    if media {
        *delta = Delta::default();
        first.retain(|key, _| MEDIA.contains(&key.as_str()));
    }
    // After a stop the usage fallback already delivers priced tool deltas.
    let send = if state.finish_reason.is_none() {
        media
    } else {
        let late = state.progress.sent_last_chunk && !reported;
        (media || late)
            && MEDIA
                .iter()
                .any(|key| first.get(*key).is_some_and(non_empty))
    };
    // Only the unpriced opening media delta bypasses LiteLLM's Delta reconstruction.
    let untouched = media && !state.progress.sent_first_chunk && !reported;
    for fields in extensions.iter_mut().skip(usize::from(untouched)) {
        if matches!(fields.get("images"), Some(Json::List(images)) if images.is_empty()) {
            fields.shift_remove("images");
        }
    }
    send
}

// First-choice media follows the special-content branch even alongside an empty tool list.
pub(super) fn ordinary_field(position: usize, key: &str, item: &Json) -> bool {
    if key == "role" || (position == 0 && MEDIA.contains(&key)) {
        return false;
    }
    non_empty(item) || PRESENT.contains(&key)
}

// A stream that ends before any provider chunk still closes with a fresh id and time.
pub(super) fn fresh_chunk(state: &Accumulator) -> Option<Chunk> {
    let (model, _) = state.wrapper.as_ref()?;
    Some(Chunk {
        id: format!("chatcmpl-{}", (state.next_id)()),
        object: String::from("chat.completion.chunk"),
        created: u64::try_from((state.now)().seconds).unwrap_or_default(),
        model: model.clone(),
        choices: Vec::new(),
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    })
}

pub(super) async fn usage_frame(
    finished: &Accumulator,
    chunks: &[StreamRecord],
    mut body: Chunk,
    counter: &dyn UsageTokenCounter,
) -> Result<JsonObject, ClosingError> {
    body.choices = vec![Choice {
        index: 0,
        delta: Delta::default(),
        finish_reason: None,
        logprobs: None,
    }];
    let mut assembled = match assemble(finished, counter, body.created).await {
        Ok(usage) => usage,
        Err(error @ ClosingError::Assembly(AssemblyError::Usage(ServerToolUse { .. }))) => {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(%error, "using reported totals after stream assembly failed");
            body.service_tier = None;
            reported_totals(chunks)?
        }
    };
    assembled.cost = finished.cost;
    let usage = without_nulls(serde_json::to_value(assembled)?);
    let report = Report { body, usage };
    Ok(serde_json::from_slice(&serde_json::to_vec(&report)?)?)
}

async fn assemble(
    finished: &Accumulator,
    counter: &dyn UsageTokenCounter,
    created: u64,
) -> Result<Usage, ClosingError> {
    let request = Request {
        chunks: finished.chunks.as_deref(),
        messages: finished.messages.as_deref(),
        logging: None,
        costs: &NoCosts,
        counter,
        count_prompt_tokens: None,
        metadata: None,
        now: i64::try_from(created).unwrap_or(i64::MAX),
    };
    let hooks = silent_hooks()?;
    let Some(Response::Chat(chat)) = stream_chunk_builder(&request, &hooks).await? else {
        return Err(ClosingError::from(AssemblyError::MissingChoice));
    };
    Ok(chat.usage)
}
