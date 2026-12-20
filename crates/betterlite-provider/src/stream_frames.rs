use std::fmt::Display;

use betterlite_http::error::HttpError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup, StreamWrapper, WrapperError,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject, JsonValue, StreamChunk, StreamOptions, TokenDetails, Usage,
};
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream, Stream};
use serde_json::Number;
use uuid::Uuid;

// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

struct Frames<S> {
    stream: S,
    wrapper: StreamWrapper,
    model: String,
    include_usage: bool,
    done: bool,
    provider: &'static str,
}

// The CustomStreamWrapper loop every provider whose chunks are not OpenAI frames needs; provider names it in the logs.
pub(crate) fn frames<S, E>(
    chunks: S,
    provider: &'static str,
    request: &ChatRequest,
    model: &str,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
    E: Display + 'static,
{
    let include_usage = request
        .stream_options
        .as_ref()
        .is_some_and(|options| options.include_usage == Some(true));
    let setup = StreamSetup {
        model: model.to_owned(),
        stream_options: request
            .stream_options
            .as_ref()
            .map(|options| StreamOptions {
                include_usage: options.include_usage == Some(true),
            }),
        merge_reasoning_in_choices: false,
        is_function_call: false,
        base_hidden_params: JsonObject::new(),
        repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    let frames = Frames {
        stream: chunks,
        wrapper: StreamWrapper::new(provider, setup),
        model: model.to_owned(),
        include_usage,
        done: false,
        provider,
    };
    stream::unfold(frames, |mut state| async move {
        let item = next_frame(&mut state).await;
        item.map(|frame| (frame, state))
    })
    .boxed()
}

async fn next_frame<S, E>(frames: &mut Frames<S>) -> Option<Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
    E: Display,
{
    loop {
        match step(frames).await {
            Step::Frame(bytes) => return Some(Ok(bytes)),
            Step::Fail(error) => return Some(Err(error)),
            Step::Retry => {}
            Step::End => return None,
        }
    }
}

enum Step {
    Frame(Vec<u8>),
    Retry,
    End,
    Fail(HttpError),
}

async fn step<S, E>(frames: &mut Frames<S>) -> Step
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
    E: Display,
{
    if frames.done {
        return Step::End;
    }
    let chunk = match frames.stream.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(error)) => return failed(frames, &error, "source"),
        None => return ending(frames),
    };
    match frames.wrapper.push(&chunk) {
        Ok(Some(written)) => frame(frames, &written, "written"),
        Ok(None) => Step::Retry,
        // CustomStreamWrapper treats the wrapper's StopIteration as the end of the source and finalizes.
        Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => ending(frames),
        Err(error) => failed(frames, &error, "shaped"),
    }
}

fn frame<S>(frames: &mut Frames<S>, chunk: &StreamChunk, stage: &'static str) -> Step {
    let counted = with_reasoning_details(chunk, &frames.wrapper.shaper.chunks);
    match chat_chunk(
        counted.as_ref().unwrap_or(chunk),
        &frames.model,
        frames.include_usage,
    ) {
        Ok(Some(value)) => match serde_json::to_string(&value) {
            Ok(text) => Step::Frame(format!("data: {text}\n\n").into_bytes()),
            Err(error) => failed(frames, &error, stage),
        },
        Ok(None) => Step::Retry,
        Err(error) => failed(frames, &error, stage),
    }
}

// stream_chunk_builder fills the reasoning count into the final usage from every reasoning delta it saw.
fn with_reasoning_details(chunk: &StreamChunk, chunks: &[StreamChunk]) -> Option<StreamChunk> {
    let mut usage = chunk.usage.clone()?;
    let tokens = reasoning_tokens(chunks)?;
    apply_reasoning_tokens(&mut usage, tokens);
    let mut counted = chunk.clone();
    counted.usage = Some(usage);
    Some(counted)
}

fn reasoning_tokens(chunks: &[StreamChunk]) -> Option<i64> {
    let combined = combined_reasoning_content(chunks);
    if combined.is_empty() {
        return None;
    }
    let counter = CollectedCounter::bundled()?;
    let tokens = counter.engine.encode(&combined).ok()?;
    i64::try_from(tokens.len()).ok()
}

fn combined_reasoning_content(chunks: &[StreamChunk]) -> String {
    let mut combined = String::new();
    for chunk in chunks {
        let selected = chunk
            .choices
            .first()
            .is_some_and(|choice| choice.delta.reasoning_content.is_some());
        if !selected {
            continue;
        }
        let texts = chunk
            .choices
            .iter()
            .filter_map(|choice| choice.delta.reasoning_content.as_deref());
        for text in texts {
            combined.push_str(text);
        }
    }
    combined
}

// calculate_usage caps the reasoning count at the completion count and fills only missing details fields.
fn apply_reasoning_tokens(usage: &mut Usage, reasoning: i64) {
    let capped = reasoning.min(usage.completion_tokens);
    let text = usage.completion_tokens.saturating_sub(capped);
    let details = usage.completion_tokens_details.get_or_insert_default();
    fill_missing_counts(details, capped, text);
}

fn fill_missing_counts(details: &mut TokenDetails, reasoning: i64, text: i64) {
    let missing_reasoning = matches!(
        details.extra.get("reasoning_tokens"),
        None | Some(JsonValue::Null)
    );
    if !missing_reasoning {
        return;
    }
    insert_count(details, "reasoning_tokens", reasoning);
    if matches!(
        details.extra.get("text_tokens"),
        None | Some(JsonValue::Null)
    ) {
        insert_count(details, "text_tokens", text);
    }
}

fn insert_count(details: &mut TokenDetails, field: &str, count: i64) {
    details
        .extra
        .insert(field.to_owned(), JsonValue::Number(Number::from(count)));
}

fn ending<S>(frames: &mut Frames<S>) -> Step {
    frames.done = true;
    frames
        .wrapper
        .finish()
        .map_or(Step::End, |ended| match ended {
            Ok(chunk) => frame(frames, &chunk, "ended"),
            Err(error) => failed(frames, &error, "ended"),
        })
}

fn failed<S>(frames: &mut Frames<S>, error: &dyn Display, stage: &'static str) -> Step {
    let provider = frames.provider;
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    frames.done = true;
    Step::Fail(HttpError::Timeout)
}
