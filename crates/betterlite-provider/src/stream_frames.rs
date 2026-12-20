use std::fmt::Display;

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

enum Source<S> {
    Reading(S),
    Finishing,
    Done,
}

struct Frames<S> {
    source: Source<S>,
    wrapper: StreamWrapper,
    model: String,
    include_usage: bool,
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
        source: Source::Reading(chunks),
        wrapper: StreamWrapper::new(provider, setup),
        model: model.to_owned(),
        include_usage,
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
    let source = match &mut frames.source {
        Source::Reading(stream) => stream,
        Source::Finishing => return ending(frames),
        Source::Done => return Step::End,
    };
    let chunk = match source.next().await {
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
    match chat_chunk(chunk, &frames.model, frames.include_usage) {
        Ok(Some(value)) => match serde_json::to_string(&value) {
            Ok(text) => Step::Frame(format!("data: {text}\n\n").into_bytes()),
            Err(error) => failed(frames, &error, stage),
        },
        Ok(None) => Step::Retry,
        Err(error) => failed(frames, &error, stage),
    }
}

fn ending<S>(frames: &mut Frames<S>) -> Step {
    // The wrapper can yield a finish reason and then usage on separate polls.
    match frames.wrapper.finish() {
        Some(Ok(chunk)) => {
            frames.source = Source::Finishing;
            frame(frames, &chunk, "ended")
        }
        Some(Err(error)) => failed(frames, &error, "ended"),
        None => {
            frames.source = Source::Done;
            Step::End
        }
    }
}

fn failed<S>(frames: &mut Frames<S>, error: &dyn Display, stage: &'static str) -> Step {
    let provider = frames.provider;
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    frames.source = Source::Done;
    Step::Fail(HttpError::Timeout)
}
