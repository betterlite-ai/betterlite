use super::gateway::{Prepared, rejected, unavailable};
use super::runtime::Sources;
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
    invoke_events::{DecoderClock, InvokeChunk, fake::FakeStream},
    reasoning_stream::stream::StreamingHandler,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::error::HttpError;
use betterlite_openai::chat_choices::{stream::chunk_parser, wire::StreamReply};
use betterlite_openai::stream::SseParser;
use betterlite_prompts::bedrock_tools::name::ToolNameMap;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    records::{ChunkResponseObject, JsonObject, StreamChunk},
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream::BoxStream};
use http::header::CONTENT_TYPE;
use serde::Serialize;
use std::sync::{Arc, PoisonError};

mod agent;
mod failure;
mod projection;
use failure::{Failure, InputError, relay};
use projection::Frame;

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

pub(super) fn stream(inner: &Prepared, head: StreamHead) -> Result<Chunks, OperationError> {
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
        return Ok(reasoning(head.chunks, model, sources.clock, split));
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

fn claude(head: StreamHead, inner: &Prepared, sources: Sources, json_mode: Option<bool>) -> Chunks {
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
    )
}

struct Native {
    head: StreamHead,
    model: String,
    json_mode: Option<bool>,
    mappings: ToolNameMap,
}

pub(super) fn reasoning(chunks: Chunks, model: String, clock: DecoderClock, split: bool) -> Chunks {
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
    finish(replies.boxed(), model, clock)
}

fn invoke(inner: &Prepared, input: Native) -> Result<Chunks, OperationError> {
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
    Ok(finish(replies, model, sources.clock))
}

pub(super) fn fake(inner: &Prepared, body: &[u8]) -> Result<Chunks, OperationError> {
    let runtime = inner.shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let clock = runtime.sources.clock;
    let (json_mode, converted) = {
        let mut carried = inner.carried.lock().unwrap_or_else(PoisonError::into_inner);
        (carried.json_mode, carried.fake.take())
    };
    // The native Invoke wrapper converted the buffered Converse body; the OpenAI-like surfaces stream their answer.
    let chunks = if let Some(fake) = converted {
        ChunkStream::Fake(fake)
    } else {
        let response = serde_json::from_slice(body).map_err(rejected)?;
        ChunkStream::Fake(FakeStream {
            response,
            json_mode,
            is_done: false,
        })
    };
    let replies = chunks.map(move |item| project(item?, clock));
    Ok(finish(
        replies.boxed(),
        inner.completion.model.clone(),
        clock,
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

#[rustfmt::skip]
fn apply_identity(reply: &mut StreamReply, shaper: &mut ChunkShaper) {
    let id = shaper.response_id.get_or_insert_with(|| reply.id.clone());
    reply.id.clone_from(id);
    reply.created = *shaper.created.get_or_insert(reply.created);
}

#[rustfmt::skip]
fn stamp_identity(stop: &mut StreamReply, shaper: &ChunkShaper) {
    if let Some(id) = &shaper.response_id { stop.id.clone_from(id); }
    if let Some(created) = shaper.created { stop.created = created; }
}

// The shared shaper decides what the client sees: a delta the reasoning splitter held back sends nothing, the first
// visible chunk carries the assistant role, and a provider may close the stream without a finish reason.
#[rustfmt::skip]
fn finish(mut replies: Replies, model: String, clock: DecoderClock) -> Chunks {
    relay(
        async_stream::stream! {
            let mut shaper = ChunkShaper::new(model.clone(), Some(String::from("bedrock")), false, JsonObject::new());
            let mut done = false;
            while let Some(result) = replies.next().await {
                let mut reply = match result { Ok(chunk) => chunk, Err(error) => { yield Err(error); return; } };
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
                stamp_identity(&mut stop, &shaper);
                match encode(&stop) { Ok(bytes) => yield Ok(bytes), Err(error) => { yield Err(error); return; } }
            }
            yield Ok(DONE.to_vec());
        }
        .boxed(),
    )
}

#[rustfmt::skip]
fn visible(shaper: &mut ChunkShaper, reply: &mut StreamReply) -> Result<bool, Failure> {
    let mut chunk: StreamChunk = serde_json::from_slice(&serde_json::to_vec(reply).map_err(Failure::Encode)?).map_err(Failure::Decode)?;
    let delta = chunk.choices.first().map_or_else(Default::default, |choice| choice.delta.clone());
    let finishes = reply.choices.iter().any(|choice| choice.finish_reason.is_some());
    if !finishes && !is_chunk_non_empty(shaper, &delta, &chunk, &ChunkResponseObject::default()) {
        return Ok(reply.usage.is_some());
    }
    strip_role_from_delta(shaper, &mut chunk);
    let role = chunk.choices.first().and_then(|choice| choice.delta.role.clone());
    if let Some(choice) = reply.choices.first_mut() { choice.delta.role = role; }
    Ok(true)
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
