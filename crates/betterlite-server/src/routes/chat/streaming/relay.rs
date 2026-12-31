use std::{collections::VecDeque, io, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::HeaderMap;
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_core::operation::chat::{
    ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer, TextCallMode,
};
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, deployment::ChatDeployment};
use betterlite_openai::completion_chat_bridge::answer;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_execution::{
    CompletionAnswer, CompletionCallAnswer, CompletionStreamAnswer,
};
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_provider::anthropic_dispatch::AnthropicResult;
use betterlite_provider::anthropic_dispatch::gateway::reply::AnthropicReply;
use betterlite_provider::bedrock_dispatch::{BedrockChatResult, gateway::frame_bytes};
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_provider::self_hosted_dispatch::SelfHostedResult;
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use betterlite_provider::vertex_dispatch::VertexAiResult;
use betterlite_tokenizer::count::Counter;
use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt as _, TryStreamExt as _};

use super::render::{Batch, RelayModel, client_frame, close, next_batch, vertex_failure};
use crate::app::inference::chat_stream::hidden_params;
// ast-grep-ignore: no-long-names
use crate::model_listing::response::model_dump_with_preserved_fields;
use crate::routes::completions::streaming::chunks::{Event, Origin};
use crate::routes::completions::streaming::pump::{FrameSource, Pump, next_frame};
use crate::server::error::{failure_envelope, text_failure};
use crate::stream_chunks::serialize::serialize_chunk;
use crate::stream_chunks::{ChunkKind, StreamChunk};

pub(super) struct RelaySource {
    pub(super) upstream: BoxStream<'static, Result<Vec<u8>, StreamReadError>>,
    pub(super) parser: SseParser,
    pub(super) model: RelayModel,
    pub(super) origin: Origin,
    pub(super) usage: Accumulator,
    pub(super) counter: Arc<Counter>,
    pub(super) executor: Arc<ChatExecutor>,
    // before any chunk a provider failure aborts the relay as a broken read always did
    pub(super) sent: bool,
}

#[async_trait]
impl FrameSource<io::Error> for RelaySource {
    type Item = Bytes;

    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, io::Error> {
        let upstream = &mut self.upstream;
        let events = match next_batch(upstream, &mut self.parser, &self.origin, &self.usage).await?
        {
            Batch::Events(events) => events,
            Batch::Failed(failure) if self.sent => {
                let redactor = Some(&self.executor.redactor);
                let model = &self.model.requested;
                let envelope = failure_envelope(&failure, model, &self.origin, redactor)?;
                pending.push_back(Bytes::from(format!("data: {envelope}\n\n")));
                return Ok(true);
            }
            Batch::Failed(cause) => return Err(io::Error::other(StreamReadError::Provider(cause))),
        };
        for event in events {
            if event == b"[DONE]" {
                let tracker = &self.executor.client.tracker;
                let (frames, wrapper) = close(&mut self.usage, &self.counter, tracker).await?;
                for frame in frames {
                    pending.push_back(self.model.frame(frame, wrapper.clone())?);
                }
                pending.push_back(Bytes::from_static(b"data: [DONE]\n\n"));
                return Ok(true);
            }
            let redactor = &self.executor.redactor;
            let model = &self.model.requested;
            let sanitized =
                match Event::decode(&event, model, &self.origin, Some(redactor), self.sent)? {
                    Event::Failed(error) => {
                        let text = String::from_utf8(error).map_err(io::Error::other)?;
                        pending.push_back(Bytes::from(format!("data: {text}\n\n")));
                        return Ok(true);
                    }
                    Event::Chunk(bytes) => bytes,
                };
            if let (Some(chunk), _) = client_frame(&sanitized, "", &mut self.usage, &self.origin)? {
                pending.push_back(self.model.frame(chunk, None)?);
                self.sent = true;
            }
        }
        Ok(false)
    }
}

pub(super) struct TextSource {
    pub(super) stream: CompletionStream,
    pub(super) model: String,
    pub(super) include_usage: bool,
}

#[async_trait]
impl FrameSource<StreamReadError> for TextSource {
    type Item = Bytes;

    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, StreamReadError> {
        let Some(item) = self.stream.next().await else {
            pending.push_back(Bytes::from_static(b"data: [DONE]\n\n"));
            return Ok(true);
        };
        let chunk = item.map_err(|error| {
            tracing::warn!(message = %error, "the text provider stream failed");
            StreamReadError::Provider(Box::new(text_failure(&error)))
        })?;
        let framed = chat_chunk(&chunk, &self.model, self.include_usage).map_err(|error| {
            tracing::warn!(message = %error, "the text chunk could not be written");
            HttpError::Timeout
        })?;
        pending.extend(framed.map(|value| Bytes::from(format!("data: {value}\n\n"))));
        Ok(false)
    }
}

pub(super) fn relay_bytes(
    answer: ChatStreamAnswer,
    request: &ChatRequest,
    deployment: &ChatDeployment,
    executor: Arc<ChatExecutor>,
    counter: Arc<Counter>,
) -> impl futures_util::Stream<Item = Result<Bytes, io::Error>> + use<> {
    let options = request.stream_options.as_ref();
    let include = options.is_some_and(|chosen| chosen.include_usage == Some(true));
    let hidden = hidden_params(deployment, &answer.upstream_headers);
    let header = hidden_response_cost(Some(&hidden)).ok().flatten();
    let limit = executor.client.limits.body_bytes;
    let provider = Some(deployment.provider.clone());
    let source = RelaySource {
        upstream: answer.body,
        origin: Origin::from(deployment),
        counter,
        executor,
        parser: SseParser::default(),
        model: RelayModel::new(request, &deployment.model_group, &hidden),
        usage: Accumulator::new(include, &request.messages, header, limit, provider),
        sent: false,
    };
    stream::unfold(Pump::new(source), next_frame)
}

pub(super) fn answered_result(
    executor: &ChatExecutor,
    mode: TextCallMode,
    answered: CompletionCallAnswer,
    request: &ChatRequest,
) -> Result<ChatResult, ChatFailure> {
    match (mode, answered) {
        (TextCallMode::Buffered { convert }, CompletionCallAnswer::Buffered(answer)) => {
            let created = i64::try_from((executor.clock)()).unwrap_or(i64::MAX);
            buffered_result(&answer, convert, request.model.as_deref(), created)
        }
        (TextCallMode::Streamed, CompletionCallAnswer::Streamed(answer)) => {
            let options = request.stream_options.as_ref();
            let include_usage = options.is_some_and(|chosen| chosen.include_usage == Some(true));
            let model = request.model.clone().unwrap_or_default();
            Ok(streamed_result(answer, model, include_usage))
        }
        _ => Err(ChatFailure::Mismatched),
    }
}

fn buffered_result(
    answer: &CompletionAnswer,
    convert: bool,
    asked: Option<&str>,
    created: i64,
) -> Result<ChatResult, ChatFailure> {
    let body = if convert {
        answer::chat_completion_body(&answer.response, created, asked)
    } else {
        answer::text_completion_body(&answer.response, asked)
    }
    .map_err(super::completion_failure)?;
    Ok(ChatResult::Completion(ChatCompletionAnswer {
        body,
        upstream_headers: HeaderMap::new(),
        upstream_time: answer.upstream_time,
    }))
}

pub(super) fn streamed_result(
    answer: CompletionStreamAnswer,
    model: String,
    include_usage: bool,
) -> ChatResult {
    let source = TextSource {
        stream: answer.stream,
        model,
        include_usage,
    };
    ChatResult::Stream(ChatStreamAnswer {
        body: stream::unfold(Pump::new(source), next_frame::<TextSource, StreamReadError>)
            .map_ok(|bytes| bytes.to_vec())
            .boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: answer.upstream_time,
    })
}

pub(super) enum AnthropicAnswer {
    Reply(ChatCompletionAnswer),
    Stream(ChatStreamAnswer),
}

pub(super) fn anthropic_answer(
    result: OperationResult,
    upstream_headers: HeaderMap,
    upstream_time: Duration,
) -> Result<AnthropicAnswer, ChatFailure> {
    let OperationResult::Anthropic(shape) = result else {
        return Err(ChatFailure::Mismatched);
    };
    match shape {
        AnthropicResult::Reply(reply) => {
            let body = reply_body(&reply)?;
            Ok(AnthropicAnswer::Reply(ChatCompletionAnswer {
                body,
                upstream_headers,
                upstream_time,
            }))
        }
        AnthropicResult::Stream(frames) => Ok(AnthropicAnswer::Stream(ChatStreamAnswer {
            body: frames.map_err(StreamReadError::from).boxed(),
            upstream_headers,
            upstream_time,
        })),
    }
}

pub(super) fn relayed_stream(
    result: OperationResult,
) -> Result<BoxStream<'static, Result<Vec<u8>, StreamReadError>>, ChatFailure> {
    let frames = if let OperationResult::Regional(RegionalResult::Stream(hosted))
    | OperationResult::SelfHosted(SelfHostedResult::Stream(hosted)) = result
    {
        hosted
    } else if let OperationResult::BedrockChat(BedrockChatResult::Stream(stream)) = result {
        frame_bytes(stream)
    } else if let OperationResult::VertexAi(VertexAiResult::Stream(vertex)) = result {
        return Ok(vertex.map_err(vertex_failure).boxed());
    } else if let OperationResult::Stream(stream) = result {
        stream.body_stream()
    } else {
        return Err(ChatFailure::Mismatched);
    };
    Ok(frames.map_err(StreamReadError::from).boxed())
}

fn reply_body(reply: &AnthropicReply) -> Result<Vec<u8>, ChatFailure> {
    let original: JsonObject = serde_json::to_value(reply)
        .and_then(serde_json::from_value::<JsonObject>)
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
    // ast-grep-ignore: no-long-names
    let body = model_dump_with_preserved_fields(model_dump(&original)?, &choice_objects(&original));
    serde_json::to_vec(&body).map_err(|source| ChatFailure::Route(ChatError::Encode { source }))
}

fn model_dump(body: &JsonObject) -> Result<JsonObject, ChatFailure> {
    let chunk = StreamChunk {
        body: body.clone(),
        kind: ChunkKind::ModelFull,
        hidden: JsonObject::new(),
    };
    serde_json::from_str(&serialize_chunk(&chunk))
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))
}

fn choice_objects(body: &JsonObject) -> Vec<JsonObject> {
    let Some(Json::List(choices)) = body.get("choices") else {
        return Vec::new();
    };
    choices
        .iter()
        .map(|choice| match choice {
            Json::Object(fields) => fields.clone(),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                JsonObject::new()
            }
        })
        .collect()
}
