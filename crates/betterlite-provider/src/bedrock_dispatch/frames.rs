use super::gateway::{Prepared, rejected, unavailable};
use super::runtime::Sources;
use crate::operation::OperationError;
use async_stream::try_stream;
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
use betterlite_openai::{
    chat_choices::stream::chunk_parser, chat_choices::wire::StreamReply, stream::SseParser,
};
use betterlite_prompts::bedrock_tools::name::ToolNameMap;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::{StreamExt as _, TryStreamExt as _, stream::BoxStream};
use http::header::CONTENT_TYPE;
use serde::Serialize;
use std::sync::{Arc, PoisonError};

mod agent;
mod failure;
use failure::{Failure, InputError, relay};

const DONE: &[u8] = b"data: [DONE]\n\n";

type Replies = BoxStream<'static, Result<StreamReply, Failure>>;

fn events(mut chunks: Chunks) -> BoxStream<'static, Result<Vec<u8>, InputError>> {
    try_stream! {
        let mut parser = SseParser::default();
        loop {
            let item = chunks.try_next().await?;
            let batch = match &item {
                Some(bytes) => parser.push(bytes)?,
                None => parser.finish(),
            };
            for event in batch {
                if event == b"[DONE]" { return; }
                yield event;
            }
            if item.is_none() { break; }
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
    let replies: Replies = try_stream! {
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
        while let Some(chunk) = chunks.try_next().await? {
            yield project(chunk, sources.clock)?;
        }
    }.boxed();
    Ok(finish(replies, model, sources.clock))
}

pub(super) fn fake(inner: &Prepared, body: &[u8]) -> Result<Chunks, OperationError> {
    let runtime = inner.shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let clock = runtime.sources.clock;
    let json_mode = inner
        .carried
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .json_mode;
    let response = serde_json::from_slice(body).map_err(rejected)?;
    let chunks = ChunkStream::Fake(FakeStream {
        response,
        json_mode,
        is_done: false,
    });
    let replies = chunks.map(move |item| project(item?, clock));
    Ok(finish(
        replies.boxed(),
        inner.completion.model.clone(),
        clock,
    ))
}

fn project(chunk: InvokeChunk, clock: DecoderClock) -> Result<StreamReply, Failure> {
    let raw = match chunk {
        InvokeChunk::Anthropic(event) => serde_json::to_value(event).map_err(Failure::Decode)?,
        InvokeChunk::DeepSeek(reply) | InvokeChunk::OpenAiCompatible(reply) => return Ok(*reply),
        InvokeChunk::Base(projection) => match *projection {
            ChunkProjection::Converse(answer) => serde_json::json!({
                "id":answer.id,"model":answer.model,"choices":[{"delta":answer.delta,
                "index":answer.index,"finish_reason":answer.finish_reason}],"usage":answer.usage
            }),
            ChunkProjection::Generic(answer) => serde_json::json!({
                "choices":[{"delta":{"content":answer.text,"tool_calls":answer.tool_use.map(|tool|[tool])},
                "index":answer.index.unwrap_or_default(),"finish_reason":answer.is_finished.then_some(answer.finish_reason)}],
                "usage":answer.usage
            }),
        },
    };
    Ok(chunk_parser(&raw, clock.next_id, clock.now)?)
}

// A provider may close the stream without sending a finish reason.
fn finish(mut replies: Replies, model: String, clock: DecoderClock) -> Chunks {
    relay(try_stream! {
        let mut done = false;
        while let Some(mut reply) = replies.try_next().await? {
            reply.model.get_or_insert_with(|| model.clone());
            done |= reply.choices.iter().any(|choice| choice.finish_reason.is_some());
            yield encode(&reply)?;
        }
        if !done {
            let raw = serde_json::json!({"model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            yield encode(&chunk_parser(&raw, clock.next_id, clock.now)?)?;
        }
        yield DONE.to_vec();
    }.boxed())
}

fn encode<T>(chunk: &T) -> Result<Vec<u8>, Failure>
where
    T: Serialize,
{
    let mut bytes = b"data: ".to_vec();
    serde_json::to_writer(&mut bytes, chunk).map_err(Failure::Encode)?;
    bytes.extend_from_slice(b"\n\n");
    Ok(bytes)
}
