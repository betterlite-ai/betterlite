use std::fmt::Display;
use std::marker::PhantomData;

use betterlite_http::error::HttpError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup, StreamWrapper, WrapperError,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, StreamChunk, StreamOptions};
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream, Stream};
use uuid::Uuid;

// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

struct Frames<S, E> {
    stream: S,
    wrapper: StreamWrapper,
    model: String,
    include_usage: bool,
    done: bool,
    provider: &'static str,
    _error: PhantomData<fn() -> E>,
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
        .is_some_and(|options| options.include_usage);
    let setup = StreamSetup {
        model: model.to_owned(),
        stream_options: request
            .stream_options
            .as_ref()
            .map(|options| StreamOptions {
                include_usage: options.include_usage,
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
        _error: PhantomData,
    };
    stream::unfold(frames, |mut state| async move {
        let item = next_frame(&mut state).await;
        item.map(|frame| (frame, state))
    })
    .boxed()
}

async fn next_frame<S, E>(frames: &mut Frames<S, E>) -> Option<Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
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

enum Stage {
    Source,
    Shaped,
    Written,
    Ended,
}

async fn step<S, E>(frames: &mut Frames<S, E>) -> Step
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
    E: Display,
{
    if frames.done {
        return Step::End;
    }
    let chunk = match frames.stream.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(error)) => return failed(frames, &error, Stage::Source),
        None => return ending(frames),
    };
    match frames.wrapper.push(&chunk) {
        Ok(Some(chunk)) => written(frames, &chunk),
        Ok(None) => Step::Retry,
        // CustomStreamWrapper treats the wrapper's StopIteration as the end of the source and finalizes.
        Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => ending(frames),
        Err(error) => failed(frames, &error, Stage::Shaped),
    }
}

fn written<S, E>(frames: &mut Frames<S, E>, chunk: &StreamChunk) -> Step
where
    E: Display,
{
    let value = match chat_chunk(chunk, &frames.model, frames.include_usage) {
        Ok(Some(value)) => value,
        Ok(None) => return Step::Retry,
        Err(error) => return failed(frames, &error, Stage::Written),
    };
    match serde_json::to_string(&value) {
        Ok(text) => Step::Frame(format!("data: {text}\n\n").into_bytes()),
        Err(error) => failed(frames, &error, Stage::Written),
    }
}

fn ending<S, E>(frames: &mut Frames<S, E>) -> Step
where
    E: Display,
{
    frames.done = true;
    let Some(ended) = frames.wrapper.finish() else {
        return Step::End;
    };
    let chunk = match ended {
        Ok(chunk) => chunk,
        Err(error) => return failed(frames, &error, Stage::Ended),
    };
    written(frames, &chunk)
}

fn failed<S, E>(frames: &mut Frames<S, E>, error: &dyn Display, stage: Stage) -> Step
where
    E: Display,
{
    let provider = frames.provider;
    match stage {
        Stage::Source => {
            tracing::warn!(message = %error, "the {provider} provider stream failed");
        }
        Stage::Shaped => {
            tracing::warn!(message = %error, "the {provider} stream chunk could not be shaped");
        }
        Stage::Written => {
            tracing::warn!(message = %error, "the {provider} stream chunk could not be written");
        }
        Stage::Ended => {
            tracing::warn!(message = %error, "the {provider} stream could not end");
        }
    }
    frames.done = true;
    Step::Fail(HttpError::Timeout)
}
