use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Duration;

use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_choices::stream::CHUNK_OBJECT;
use betterlite_openai::chat_choices::wire::{StreamChoice, StreamDelta, StreamReply};
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

use super::http::internal_error;
use super::{PROVIDER, VertexAiError, VertexPartnerResult};

pub(super) async fn compatible_chat(
    client: &ProxiedClient,
    messages: &[ChatMessage],
    options: &Object,
    model: &str,
    api_base: &str,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
    custom_endpoint: bool,
    llama_stream: bool,
) -> Result<VertexPartnerResult, VertexAiError> {
    let optional_params =
        serde_json::from_value(Value::Object(options.clone())).map_err(internal_error)?;
    let identifier = serde_json::to_value(messages).map_err(internal_error)?;
    let messages = serde_json::from_value(identifier).map_err(internal_error)?;
    let mut logging = super::logging::PartnerLogging::new(model)?;
    let env = logging.environment()?;
    let execution = crate::compatible_chat_call::execution::CompatibleChatExecution {
        model,
        messages: &messages,
        custom_llm_provider: PROVIDER,
        api_base: Some(api_base),
        api_key: Some(token),
        headers: Some(headers),
        optional_params: &optional_params,
        custom_endpoint,
        timeout,
        mode: Mode::Async,
        fake_stream: false,
        transform_messages: None,
        streaming_decoder: None,
        identifier: Uuid::new_v4,
        clock: betterlite_openai::compatible_wire::system_clock,
    };
    match execution
        .execute(client, &mut logging.state, &env)
        .await
        .map_err(|error| VertexAiError {
            status_code: error.status_code().unwrap_or(500),
            message: error.to_string(),
            headers: None,
        })? {
        crate::compatible_chat_call::send::CompatibleChatOutcome::Reply(reply) => {
            Ok(VertexPartnerResult::Chat(Box::new(reply.response)))
        }
        crate::compatible_chat_call::send::CompatibleChatOutcome::Stream(stream) => Ok(
            VertexPartnerResult::Stream(BridgeStream::Wire(Box::new(if llama_stream {
                CompatibleStreamBridge::new(*stream, Some(model.to_owned()))
            } else {
                CompatibleStreamBridge::new(*stream, None)
            }))),
        ),
    }
}

pub(super) struct CompatibleStreamBridge {
    stream: crate::compatible_chat_call::stream::CompatibleChatStream,
    llama: Option<betterlite_vertex::partner_openai::llama::stream::LlamaStreamState>,
    model: Option<String>,
    queued: VecDeque<Json>,
}

impl CompatibleStreamBridge {
    pub(super) fn new(
        stream: crate::compatible_chat_call::stream::CompatibleChatStream,
        llama_model: Option<String>,
    ) -> Self {
        Self {
            stream,
            llama: llama_model.as_ref().map(|_| {
                betterlite_vertex::partner_openai::llama::stream::LlamaStreamState::default()
            }),
            model: llama_model,
            queued: VecDeque::new(),
        }
    }
}

#[async_trait::async_trait]
impl AsyncChunkStream for CompatibleStreamBridge {
    async fn next_chunk(&mut self) -> Result<Option<Json>, StreamFailure> {
        if let Some(chunk) = self.queued.pop_front() {
            return Ok(Some(chunk));
        }
        let next = match &mut self.stream {
            crate::compatible_chat_call::stream::CompatibleChatStream::Lines(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
            crate::compatible_chat_call::stream::CompatibleChatStream::Fake(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
            crate::compatible_chat_call::stream::CompatibleChatStream::Decoder(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
        };
        let Some(chunk) = next? else {
            return Ok(None);
        };
        match self.llama.as_mut() {
            None => Ok(Some(chunk)),
            Some(state) => {
                let chunk: betterlite_streaming::stream_chunk_shaping::records::GenericChunk =
                    serde_json::from_value(serde_json::to_value(chunk).map_err(stream_failure)?)
                        .map_err(stream_failure)?;
                let reply = StreamReply {
                    id: String::from("vertex-partner"),
                    object: CHUNK_OBJECT,
                    created: betterlite_openai::compatible_wire::system_clock(),
                    model: self.model.clone(),
                    choices: vec![StreamChoice {
                        index: chunk.index.unwrap_or(0),
                        finish_reason: chunk.is_finished.then_some(chunk.finish_reason),
                        delta: StreamDelta {
                            role: None,
                            content: (!chunk.text.is_empty()).then_some(chunk.text),
                            function_call: None,
                            tool_calls: None,
                            audio: None,
                            reasoning_content: None,
                            reasoning: Default::default(),
                            passthrough: Default::default(),
                        },
                        logprobs: None,
                    }],
                    usage: chunk
                        .usage
                        .map(serde_json::to_value)
                        .transpose()
                        .map_err(stream_failure)?,
                    service_tier: None,
                };
                let repaired = state.push(reply);
                let chunks = repaired
                    .into_iter()
                    .map(|chunk| {
                        serde_json::to_value(chunk)
                            .and_then(serde_json::from_value)
                            .map_err(stream_failure)
                    })
                    .collect::<Result<Vec<Json>, StreamFailure>>()?;
                let mut chunks = chunks.into_iter();
                let first = chunks.next();
                self.queued.extend(chunks);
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
        Ok(value) => Ok(value),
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
