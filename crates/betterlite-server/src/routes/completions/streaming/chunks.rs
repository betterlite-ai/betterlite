use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_stream::decode_chat_events;
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use betterlite_provider::bedrock_dispatch::gateway::mapped;
use betterlite_provider::operation::OperationResult;
use futures_util::stream::{self, BoxStream, StreamExt as _};

use super::pump::{FrameSource, Pump, next_frame};
use crate::server::chat_setup::provider_call::CallError;

// which reader each upstream frame set goes through: the shared chat chunk reader, or the Anthropic adapter's own chunks
#[derive(Clone, Copy)]
pub(crate) enum ChunkUsage {
    Chat(bool),
    Anthropic,
}

pub(crate) struct ChatChunks {
    pub(crate) bytes: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) parser: SseParser,
    pub(crate) model: String,
    pub(crate) usage: ChunkUsage,
}

pub(crate) fn frames_answer(
    chunks: ChatChunks,
    headers: HeaderMap,
    upstream_time: Duration,
) -> TextStreamAnswer {
    let pump: Pump<ChatChunks, Json> = Pump::new(chunks);
    TextStreamAnswer {
        body: stream::unfold(pump, next_frame::<ChatChunks, TextCompletionFailure>).boxed(),
        upstream_headers: headers,
        upstream_time,
    }
}

pub(crate) fn chat_stream_answer(
    upstream: StreamResponse,
    model: Option<&str>,
    include_usage: bool,
    time: Duration,
) -> TextStreamAnswer {
    let headers = upstream.response.headers().clone();
    let chunks = ChatChunks {
        bytes: upstream.body_stream(),
        parser: SseParser::default(),
        model: model.unwrap_or_default().to_owned(),
        usage: ChunkUsage::Chat(include_usage),
    };
    frames_answer(chunks, headers, time)
}

// A gateway failure is ours to relay; a raw provider event becomes its mapped status, type and code with a generic
// message, since a provider's own fields can carry credentials or diagnostics.
#[rustfmt::skip]
pub(crate) fn error_event(event: &[u8]) -> Option<(Option<u16>, Json)> {
    let Json::Object(mut fields) = serde_json::from_slice(event).ok()? else { return None };
    let Json::Object(mut error) = fields.shift_remove("error")? else { return None };
    let raw = error_status(&error);
    let trusted = matches!(error.shift_remove("trusted"), Some(Json::Bool(true)));
    // A gateway failure event already carries its mapped status; a raw provider event is mapped here.
    let (mapped_status, kind) = mapped(raw.unwrap_or(500));
    let status = if trusted {
        raw.unwrap_or(mapped_status)
    } else {
        mapped_status
    };
    let message = match error.shift_remove("message") {
        Some(Json::Text(text)) if trusted => text,
        Some(Json::Text(_) | Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) | None => String::from("the provider failed while streaming"),
    };
    let param = match error.shift_remove("param") {
        Some(Json::Text(text)) if trusted => Json::Text(text),
        Some(Json::Text(_) | Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) | None => Json::Null,
    };
    let projected = JsonObject::from([
        (String::from("message"), Json::Text(message)),
        (String::from("type"), Json::Text(String::from(kind))),
        (String::from("param"), param),
        (String::from("code"), Json::Text(status.to_string())),
    ]);
    Some((raw.map(|_| status), Json::Object(JsonObject::from([(String::from("error"), Json::Object(projected))]))))
}

// LiteLLM reads a null "error" as an ordinary chunk field; the typed delta rejects it as an unknown key.
pub(crate) fn without_null_error(event: Vec<u8>) -> Vec<u8> {
    if !event.windows(7).any(|window| window == b"\"error\"") {
        return event;
    }
    let Ok(Json::Object(mut fields)) = serde_json::from_slice::<Json>(&event) else {
        return event;
    };
    if !matches!(fields.get("error"), Some(Json::Null)) {
        return event;
    }
    fields.shift_remove("error");
    serde_json::to_vec(&Json::Object(fields)).unwrap_or(event)
}

fn error_status(error: &JsonObject) -> Option<u16> {
    #[rustfmt::skip]
    let code = match error.get("code")? { Json::Number(number) => number.as_u64()?, Json::Text(text) => text.parse().ok()?, Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => return None };
    u16::try_from(code)
        .ok()
        .filter(|status| (100..=599).contains(status))
}

// LiteLLM's create_response answers a stream whose first frame is an error as JSON with that frame's mapped status.
#[rustfmt::skip]
pub(super) async fn committed(result: OperationResult, deployment: &ChatDeployment, upstream: &HeaderMap) -> Result<OperationResult, CallError<ChatError>> {
    let mut frames = match result {
        OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) => frames,
        other @ (OperationResult::Chat(_) | OperationResult::Embedding(_) | OperationResult::Stream(_) | OperationResult::OutputLimit { .. } | OperationResult::AiohttpOpenAi(_) | OperationResult::OpenAi(_) | OperationResult::Azure(_) | OperationResult::AzureAi(_) | OperationResult::Anthropic(_) | OperationResult::Bedrock(_) | OperationResult::VertexAi(_) | OperationResult::Gemini(_) | OperationResult::XaiMistral(_) | OperationResult::EmbeddingRerank(_) | OperationResult::Compatible(_) | OperationResult::Legacy(_) | OperationResult::SelfHosted(_) | OperationResult::Image(_) | OperationResult::Rerank(_) | OperationResult::File(_) | OperationResult::Batch(_) | OperationResult::Responses(_) | OperationResult::Transcription(_) | OperationResult::Speech(_) | OperationResult::Messages(_) | OperationResult::OpenAiMedia(_) | OperationResult::OpenAiResource(_) | OperationResult::OpenAiAssistant(_) | OperationResult::AzureMedia(_) | OperationResult::AzureResource(_) | OperationResult::FoundryResource(_) | OperationResult::BedrockChat(_) | OperationResult::BedrockOther(_) | OperationResult::BedrockServices(_) | OperationResult::BedrockImage(_) | OperationResult::BedrockAgent(_) | OperationResult::BedrockInteractive(_) | OperationResult::VertexPartner(_) | OperationResult::VertexMedia(_) | OperationResult::VertexService(_) | OperationResult::VertexEmbedding(_) | OperationResult::Regional(_)) => return Ok(other),
    };
    let first = frames.next().await;
    let first = match first {
        Some(Err(HttpError::Timeout)) => return Err(CallError::Route(ChatError::Timeout)),
        Some(Err(error)) => return Err(CallError::Route(ChatError::Http { source: TransportError::Rejected(error) })),
        other => other,
    };
    if let Some(Ok(frame)) = &first
        && let Some(bytes) = frame.strip_prefix(b"data: ")
        && let Some(event) = bytes.strip_suffix(b"\n\n")
        && let Some((Some(status), error)) = error_event(event)
    {
        let mut headers = upstream.clone();
        if let Ok(value) = HeaderValue::try_from(deployment.model_id.clone()) { headers.insert(HeaderName::from_static("x-litellm-model-id"), value); }
        #[rustfmt::skip]
        let body = serde_json::to_vec(&error).map_err(|source| CallError::Route(ChatError::Encode { source }))?;
        #[rustfmt::skip]
        return Err(CallError::Route(ChatError::Provider { response: Box::new(UpstreamResponse { status, headers, body }) }));
    }
    let chained = stream::iter(first).chain(frames).boxed();
    let passed = OperationResult::BedrockChat(BedrockChatResult::Stream(chained));
    Ok(passed)
}

#[async_trait]
impl FrameSource<TextCompletionFailure> for ChatChunks {
    type Item = Json;

    async fn fill(&mut self, pending: &mut VecDeque<Json>) -> Result<bool, TextCompletionFailure> {
        let (events, mut ended) = match self.bytes.next().await {
            Some(Ok(bytes)) => (self.parser.push(&bytes), false),
            Some(Err(error)) => return Err(TextCompletionFailure::internal(&error.to_string())),
            None => (Ok(self.parser.finish()), true),
        };
        let parsed =
            events.map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
        for event in parsed {
            if let Some((_, error)) = error_event(&event) {
                pending.push_back(error);
                ended = true;
                break;
            }
            let event = without_null_error(event);
            match self.usage {
                ChunkUsage::Chat(usage) => pending.extend(
                    decode_chat_events(&[event], &self.model, usage)
                        .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?,
                ),
                ChunkUsage::Anthropic => pending.push_back(chunk_frame(&event, &self.model)?),
            }
        }
        Ok(ended)
    }
}

// The adapter's own chunks are already the text wrapper's chunks: its usage keeps Anthropic's cache breakdown, no [DONE].
fn chunk_frame(event: &[u8], model: &str) -> Result<Json, TextCompletionFailure> {
    let mut frame: Json = serde_json::from_slice(event)
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    if let (Json::Object(fields), false) = (&mut frame, model.is_empty()) {
        fields.insert(String::from("model"), Json::Text(model.to_owned()));
    }
    Ok(frame)
}
