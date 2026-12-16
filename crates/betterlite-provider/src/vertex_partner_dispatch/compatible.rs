use super::logging::PartnerLogging;
use crate::compatible_chat_call::error::CompatibleChatError;
use crate::compatible_chat_call::execution::CompatibleChatExecution;
use crate::compatible_chat_call::send::{ChatAnswer, CompatibleChatOutcome, finish_chat};
use crate::compatible_chat_call::stream::{CompatibleChatStream, LineChunks};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::compatible_line_stream::CompatibleLineChunk;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use betterlite_vertex::partner_openai::llama::stream::LlamaStreamState;
use futures_util::StreamExt as _;
use std::collections::VecDeque;
use std::fmt;
use std::future::ready;

use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat_choices::stream::CHUNK_OBJECT;
use betterlite_openai::chat_choices::wire::{
    ProviderField, StreamChoice, StreamDelta, StreamReply,
};
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_openai::openai_base_config::Object;
use uuid::Uuid;

use super::http::{convert, ordered_wire_headers};
use super::{HandlerCall, PROVIDER, VertexAiError, VertexPartnerResult};

pub(super) async fn compatible_chat(
    client: &ProxiedClient,
    call: &HandlerCall,
    options: &Object,
    llama_stream: bool,
) -> Result<VertexPartnerResult, VertexAiError> {
    let optional_params = convert(options)?;
    let mut logging = PartnerLogging::new(&call.model)?;
    let env = logging.resources.environment();
    let execution = CompatibleChatExecution {
        model: &call.model,
        messages: &call.messages,
        custom_llm_provider: PROVIDER,
        api_base: Some(&call.url),
        api_key: Some(&call.access_token),
        headers: None,
        optional_params: &optional_params,
        custom_endpoint: true,
        timeout: call.timeout,
        mode: Mode::Async,
        fake_stream: false,
        transform_messages: None,
        streaming_decoder: None,
        identifier: Uuid::new_v4,
        clock: system_clock,
    };
    let outcome = if llama_stream {
        ordered_stream(client, call, &execution, &mut logging.state, &env).await?
    } else {
        execution.execute(client, &mut logging.state, &env).await?
    };
    match outcome {
        CompatibleChatOutcome::Reply(reply) => {
            Ok(VertexPartnerResult::Chat(Box::new(reply.response)))
        }
        CompatibleChatOutcome::Stream(stream) => {
            Ok(VertexPartnerResult::Stream(BridgeStream::Wire(Box::new(
                CompatibleStreamBridge::new(*stream, llama_stream.then(|| call.model.clone())),
            ))))
        }
    }
}

impl From<CompatibleChatError> for VertexAiError {
    fn from(error: CompatibleChatError) -> Self {
        Self {
            status_code: error.status_code().unwrap_or(500),
            message: error.to_string(),
            headers: None,
        }
    }
}

async fn ordered_stream(
    client: &ProxiedClient,
    call: &HandlerCall,
    execution: &CompatibleChatExecution<'_>,
    state: &mut LoggingState,
    env: &PrePostEnv<'_>,
) -> Result<CompatibleChatOutcome, VertexAiError> {
    let plan = execution.plan(state, env)?;
    let mut request = plan.request()?;
    request.headers = ordered_wire_headers(call)?;
    let response = client
        .send_following(request)
        .await
        .map_err(|error| plan.send_failure(error))?;
    let answer = ChatAnswer::Stream {
        body: response.body_stream(),
        limit: client.limits.body_bytes,
    };
    finish_chat(&plan, answer, state, env).map_err(VertexAiError::from)
}

pub(super) struct CompatibleStreamBridge {
    stream: CompatibleChatStream,
    llama: Option<LlamaStreamState>,
    model: Option<String>,
    queued: VecDeque<Json>,
}

impl CompatibleStreamBridge {
    pub(super) fn new(upstream: CompatibleChatStream, llama_model: Option<String>) -> Self {
        let llama = llama_model.as_ref().map(|_| LlamaStreamState::default());
        let stream = match upstream {
            CompatibleChatStream::Lines(lines) if llama_model.is_some() => {
                CompatibleChatStream::Lines(without_blank_followers(lines))
            }
            CompatibleChatStream::Lines(lines) => CompatibleChatStream::Lines(lines),
            other @ (CompatibleChatStream::Fake(_) | CompatibleChatStream::Decoder(_)) => other,
        };
        Self {
            stream,
            llama,
            model: llama_model,
            queued: VecDeque::new(),
        }
    }
}

fn without_blank_followers(lines: LineChunks) -> LineChunks {
    let mut first = true;
    lines
        .filter(move |item| {
            let blank = matches!(item, Ok(chunk) if *chunk == CompatibleLineChunk::default());
            let keep = first || !blank;
            first = false;
            ready(keep)
        })
        .boxed()
}

#[async_trait::async_trait]
impl AsyncChunkStream for CompatibleStreamBridge {
    async fn next_chunk(&mut self) -> Result<Option<Json>, StreamFailure> {
        if let Some(chunk) = self.queued.pop_front() {
            return Ok(Some(chunk));
        }
        let next = read_chunk(&mut self.stream).await;
        let Some(chunk) = next? else {
            return Ok(None);
        };
        match self.llama.as_mut() {
            None => Ok(Some(chunk)),
            Some(state) => {
                let generic: GenericChunk =
                    serde_json::from_value(serde_json::to_value(chunk).map_err(stream_failure)?)
                        .map_err(stream_failure)?;
                let reply = llama_reply(generic, self.model.clone())?;
                let repaired = state.push(reply);
                let chunks = repaired
                    .into_iter()
                    .map(|repaired_chunk| {
                        serde_json::to_value(repaired_chunk)
                            .and_then(serde_json::from_value)
                            .map_err(stream_failure)
                    })
                    .collect::<Result<Vec<Json>, StreamFailure>>()?;
                let mut pending = chunks.into_iter();
                let first = pending.next();
                self.queued.extend(pending);
                Ok(first)
            }
        }
    }
}

fn stream_json<Chunk>(chunk: Chunk) -> Result<Json, StreamFailure>
where
    Chunk: serde::Serialize,
{
    let value = serde_json::to_value(chunk).map_err(stream_failure)?;
    match serde_json::from_value(value) {
        Ok(decoded) => Ok(decoded),
        Err(error) => Err(stream_failure(error)),
    }
}

pub(super) fn stream_failure<Failure>(error: Failure) -> StreamFailure
where
    Failure: fmt::Display,
{
    StreamFailure::Unclassified {
        text: error.to_string(),
    }
}

async fn read_chunk(source: &mut CompatibleChatStream) -> Result<Option<Json>, StreamFailure> {
    match source {
        CompatibleChatStream::Lines(stream) => match stream.next().await {
            None => Ok(None),
            Some(Err(error)) => Err(stream_failure(error)),
            Some(Ok(chunk)) => stream_json(chunk).map(Some),
        },
        CompatibleChatStream::Fake(stream) => match stream.next().await {
            None => Ok(None),
            Some(Err(error)) => Err(stream_failure(error)),
            Some(Ok(chunk)) => stream_json(chunk).map(Some),
        },
        CompatibleChatStream::Decoder(stream) => match stream.next().await {
            None => Ok(None),
            Some(Err(error)) => Err(stream_failure(error)),
            Some(Ok(chunk)) => stream_json(chunk).map(Some),
        },
    }
}

pub(super) fn llama_reply(
    chunk: GenericChunk,
    model: Option<String>,
) -> Result<StreamReply, StreamFailure> {
    let delta = stream_delta(&chunk)?;
    Ok(StreamReply {
        id: String::from("vertex-partner"),
        object: CHUNK_OBJECT,
        created: system_clock(),
        model,
        choices: vec![StreamChoice {
            index: chunk.index.unwrap_or(0),
            finish_reason: chunk.is_finished.then_some(chunk.finish_reason),
            delta,
            logprobs: None,
        }],
        usage: chunk
            .usage
            .map(serde_json::to_value)
            .transpose()
            .map_err(stream_failure)?,
        service_tier: None,
    })
}

fn stream_delta(chunk: &GenericChunk) -> Result<StreamDelta, StreamFailure> {
    let passthrough = chunk
        .provider_specific_fields
        .as_ref()
        .map(convert)
        .transpose()
        .map_err(stream_failure)?
        .unwrap_or_default();
    let tool_calls = chunk
        .tool_use
        .as_ref()
        .map(convert)
        .transpose()
        .map_err(stream_failure)?
        .map(|tool| vec![tool]);
    Ok(StreamDelta {
        role: None,
        content: (!chunk.text.is_empty()).then(|| chunk.text.clone()),
        function_call: None,
        tool_calls,
        audio: None,
        reasoning_content: None,
        reasoning: ProviderField::Absent,
        passthrough,
    })
}
