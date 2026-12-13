use super::gateway::{Prepared, unavailable};
use super::runtime::Sources;
use super::{Frames, simulation};
use crate::operation::OperationError;
use betterlite_anthropic::stream_decode::{DecodedChunk, TransportChunk, error::ReceiveError};
use betterlite_bedrock::{
    agentcore_stream::transport::{Chunks, StreamHead},
    aws_endpoints::provider::{BedrockInvokeProvider, invoke_provider},
    bedrock_http_stream::{
        StreamDeps,
        stream::{ChunkStream, FramedCall, framed},
    },
    claude_platform::stream::{StreamFlags, get_model_response_iterator},
    converse_events::ChunkProjection,
    invoke_events::{DecoderClock, InvokeChunk},
    reasoning_stream::stream::StreamingHandler,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::error::HttpError;
use betterlite_openai::chat_choices::{stream::chunk_parser, wire::StreamReply};
use betterlite_openai::stream::SseParser;
use betterlite_prompts::bedrock_tools::name::ToolNameMap;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::{ChunkShaper, records::JsonObject};
use futures_util::{
    StreamExt as _, TryStreamExt as _,
    stream::{self, BoxStream},
};
use http::header::CONTENT_TYPE;
use serde::Serialize;
use std::sync::{Arc, PoisonError};

mod agent;
mod failure;
pub mod projection;
use failure::{Failure, InputError, disconnect, relay};
use projection::{Frame, apply_identity, visible};

const DONE: &[u8] = b"data: [DONE]\n\n";

fn events(mut chunks: Chunks) -> BoxStream<'static, Result<Vec<u8>, InputError>> {
    async_stream::stream! {
        let mut parser = SseParser::default();
        loop {
            let item = chunks.next().await;
            let eof = item.is_none();
            let events = match sse_batch(&mut parser, item) {
                Ok(batch) => batch,
                Err(error) => { yield Err(error); return; }
            };
            for event in events {
                if event == b"[DONE]" { return; }
                yield Ok(event);
            }
            if eof { break; }
        }
    }
    .boxed()
}

pub(super) fn stream(inner: &Prepared, head: StreamHead) -> Result<Frames, OperationError> {
    // A body read that ran out of time arrives as a request error, and a finish reason must not turn it into a clean end.
    let StreamHead {
        status,
        headers,
        chunks,
    } = head;
    let head = StreamHead {
        status,
        headers,
        chunks: chunks.map_err(betterlite_http::proxy::timed_out).boxed(),
    };
    let call = &inner.completion;
    let shared = &inner.shared;
    let sources = shared.bedrock.as_ref().ok_or_else(unavailable)?.sources;
    let binary = head
        .headers
        .get(CONTENT_TYPE)
        .is_some_and(|content| content == "application/vnd.amazon.eventstream");
    let split = call.tag == Tag::RuntimeChatCompletions;
    let model = call.model.clone();
    if call.target.is_none() || split || (call.tag == Tag::OpenAi && !binary) {
        let provider = if call.target.is_none() {
            "bedrock_mantle"
        } else {
            "bedrock"
        };
        let clock = sources.clock;
        return Ok(reasoning(head.chunks, model, clock, split, provider));
    }
    if call.tag == Tag::AgentCore {
        return Ok(agent::stream(head, model, sources, shared.max_event_bytes));
    }
    let carried = inner.carried.lock().unwrap_or_else(PoisonError::into_inner);
    let json_mode = carried.json_mode;
    let mappings = carried.plan.as_ref().map_or_else(ToolNameMap::new, |plan| {
        plan.response_settings().tool_name_mappings.clone()
    });
    drop(carried);

    if matches!(call.tag, Tag::ClaudePlatform | Tag::Mantle) {
        return Ok(claude(head, inner, sources, json_mode));
    }
    let framed_input = Native {
        head,
        model,
        json_mode,
        mappings,
    };
    invoke(inner, framed_input)
}

fn claude(head: StreamHead, inner: &Prepared, sources: Sources, json_mode: Option<bool>) -> Frames {
    let shared = &inner.shared;
    let flags = StreamFlags {
        sync_stream: false,
        json_mode,
    };
    let counter = CollectedCounter {
        engine: shared.engine.clone(),
    };
    let lines = events(head.chunks)
        .map_ok(|event| TransportChunk::Bytes([b"data: ".as_slice(), &event].concat()))
        .map_err(|source| ReceiveError::Other { source });
    let iterator =
        get_model_response_iterator(lines, flags, counter, &sources, shared.max_event_bytes);
    let replies = iterator.map(move |item| {
        let chunk = match item? {
            DecodedChunk::Event(event) => InvokeChunk::Anthropic(event),
            DecodedChunk::Generic(chunk) => {
                InvokeChunk::Base(Box::new(ChunkProjection::Generic(*chunk)))
            }
        };
        project(chunk, sources.clock)
    });
    finish(
        replies.boxed(),
        inner.completion.model.clone(),
        sources.clock,
        "bedrock",
    )
}

struct Native {
    head: StreamHead,
    model: String,
    json_mode: Option<bool>,
    mappings: ToolNameMap,
}

pub(super) fn reasoning(
    chunks: Chunks,
    model: String,
    clock: DecoderClock,
    split: bool,
    provider: &'static str,
) -> Frames {
    let mut handler = StreamingHandler::default();
    let replies = events(chunks).map(move |item| {
        let payload = item?;
        let raw = serde_json::from_slice(&payload).map_err(Failure::Decode)?;
        let mut chunk = chunk_parser(&raw, clock.next_id, clock.now)?;
        if split {
            handler.chunk_parser(&mut chunk);
        }
        Ok(chunk)
    });
    finish(replies.boxed(), model, clock, provider)
}

fn invoke(inner: &Prepared, input: Native) -> Result<Frames, OperationError> {
    let shared = Arc::clone(&inner.shared);
    let runtime = shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let sources = runtime.sources;
    let model = input.model;
    let provider = if inner.completion.tag == Tag::Converse {
        None
    } else {
        invoke_provider(&model).map(BedrockInvokeProvider::name)
    };
    let client = runtime.remote.client.clone();
    let requested = model.clone();
    let replies: Replies = async_stream::stream! {
        let request = FramedCall { model: &requested, json_mode: input.json_mode, provider, sync: false };
        let deps = StreamDeps {
            supplied: None,
            timeout: client.limits.read_timeout,
            default: Arc::new(client),
            ids: Arc::new(sources),
            clock: sources.clock,
            redactor: &shared.redactor,
            now: (sources.now)(),
        };
        let mut chunks = framed(&request, &deps, input.head).with_mappings(input.mappings).chunks;
        while let Some(chunk) = chunks.next().await {
            yield chunk.map_err(Failure::Event).and_then(|item| project(item, sources.clock));
        }
    }.boxed();
    Ok(finish(replies, model, sources.clock, "bedrock"))
}

pub(super) fn fake(inner: &Prepared, body: &[u8]) -> Result<Frames, OperationError> {
    let runtime = inner.shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let clock = runtime.sources.clock;
    let converted = inner
        .carried
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fake
        .take();
    let replies: Replies = if let Some(fake) = converted {
        ChunkStream::Fake(fake)
            .map(move |item| project(item?, clock))
            .boxed()
    } else {
        let chunks = simulation::chunks(body, clock)?;
        stream::iter(chunks.map(Ok)).boxed()
    };
    Ok(finish(
        replies,
        inner.completion.model.clone(),
        clock,
        "bedrock",
    ))
}

fn project(chunk: InvokeChunk, clock: DecoderClock) -> Result<StreamReply, Failure> {
    let raw = match chunk {
        InvokeChunk::Anthropic(event) => serde_json::to_value(event),
        InvokeChunk::DeepSeek(reply) | InvokeChunk::OpenAiCompatible(reply) => return Ok(*reply),
        InvokeChunk::Base(projection) => match *projection {
            ChunkProjection::Converse(answer) => serde_json::to_value(Frame::from(answer)),
            ChunkProjection::Generic(answer) => serde_json::to_value(Frame::from(answer)),
        },
    }
    .map_err(Failure::Decode)?;
    Ok(chunk_parser(&raw, clock.next_id, clock.now)?)
}

type Replies = BoxStream<'static, Result<StreamReply, Failure>>;

// The shared shaper drops held-back deltas, sets the role on the first visible chunk, and tolerates a missing finish reason.
#[rustfmt::skip]
fn finish(mut replies: Replies, model: String, clock: DecoderClock,provider:&'static str) -> Frames {
    let requested = model.clone();
    relay(
        async_stream::stream! {
            let mut shaper = ChunkShaper::new(model.clone(), Some(String::from("bedrock")), false, JsonObject::new());
            let mut done = false;
            while let Some(result) = replies.next().await {
                let mut reply = match result {
                    Ok(chunk) => chunk,
                    Err(error) if done && disconnect(&error) => break,
                    Err(error) => { yield Err(error); return; }
                };
                reply.model.get_or_insert_with(|| model.clone());
                match visible(&mut shaper, &mut reply) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => { yield Err(error); return; }
                }
                apply_identity(&mut reply, &mut shaper);
                done |= reply.choices.iter().any(|choice| choice.finish_reason.is_some());
                match encode(&reply) { Ok(bytes) => yield Ok(bytes), Err(error) => { yield Err(error); return; } }
            }
            if !done {
                let mut stop = match projection::stop(model, clock) { Ok(chunk) => chunk, Err(error) => { yield Err(error); return; } };
                apply_identity(&mut stop, &mut shaper);
                match encode(&stop) { Ok(bytes) => yield Ok(bytes), Err(error) => { yield Err(error); return; } }
            }
            if let Some(usage) = shaper.chunks.pop() {
                let summary = match projection::usage(usage, &mut shaper, clock) {
                    Ok(chunk) => chunk,
                    Err(error) => { yield Err(error); return; }
                };
                match encode(&summary) { Ok(bytes) => yield Ok(bytes), Err(error) => { yield Err(error); return; } }
            }
            yield Ok(DONE.to_vec());
        }
        .boxed(), requested,provider,
    )
}

#[rustfmt::skip]
fn encode<T>(chunk: &T) -> Result<Vec<u8>, Failure> where T: Serialize, {
    let mut bytes = b"data: ".to_vec();
    serde_json::to_writer(&mut bytes, chunk).map_err(Failure::Encode)?;
    bytes.extend_from_slice(b"\n\n");
    Ok(bytes)
}

#[rustfmt::skip]
fn sse_batch( parser: &mut SseParser, item: Option<Result<Vec<u8>, HttpError>>, ) -> Result<Vec<Vec<u8>>, InputError> {
    match item.transpose()? {
        Some(bytes) => parser.push(&bytes).map_err(InputError::Sse),
        None => Ok(parser.finish()),
    }
}
