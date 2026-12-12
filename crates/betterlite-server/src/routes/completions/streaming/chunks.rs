use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_stream::decode_chat_events;
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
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

// Only an object under "error" ends a relay: a provider's null error rides inside a normal chunk, other keys are dropped.
pub(crate) fn error_event(event: &[u8]) -> Option<Json> {
    let Json::Object(mut fields) = serde_json::from_slice(event).ok()? else {
        return None;
    };
    let Json::Object(mut error) = fields.shift_remove("error")? else {
        return None;
    };
    error.retain(|name, _| matches!(name.as_str(), "message" | "type" | "param" | "code"));
    let projected = JsonObject::from([(String::from("error"), Json::Object(error))]);
    Some(Json::Object(projected))
}

fn error_status(event: &Json) -> Option<u16> {
    let Json::Object(fields) = event else {
        return None;
    };
    let Json::Object(error) = fields.get("error")? else {
        return None;
    };
    #[rustfmt::skip]
    let code = match error.get("code")? { Json::Number(number) => number.as_u64()?, Json::Text(text) => text.parse().ok()?, Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => return None };
    u16::try_from(code)
        .ok()
        .filter(|status| (100..=599).contains(status))
}

// LiteLLM's create_response answers a stream whose first frame is an error as JSON with that frame's status.
#[rustfmt::skip]
pub(super) async fn committed(result: OperationResult) -> Result<OperationResult, CallError<ChatError>> {
    let mut frames = match result {
        OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) => frames,
        other @ (
            OperationResult::Chat(_) | OperationResult::Embedding(_) | OperationResult::Stream(_) | OperationResult::OutputLimit { .. }
            | OperationResult::AiohttpOpenAi(_) | OperationResult::OpenAi(_) | OperationResult::Azure(_) | OperationResult::AzureAi(_)
            | OperationResult::Anthropic(_) | OperationResult::Bedrock(_) | OperationResult::VertexAi(_) | OperationResult::Gemini(_)
            | OperationResult::XaiMistral(_) | OperationResult::EmbeddingRerank(_) | OperationResult::Compatible(_) | OperationResult::Legacy(_)
            | OperationResult::SelfHosted(_) | OperationResult::Image(_) | OperationResult::Rerank(_) | OperationResult::File(_)
            | OperationResult::Batch(_) | OperationResult::Responses(_) | OperationResult::Transcription(_) | OperationResult::Speech(_)
            | OperationResult::Messages(_) | OperationResult::OpenAiMedia(_) | OperationResult::OpenAiResource(_) | OperationResult::OpenAiAssistant(_)
            | OperationResult::AzureMedia(_) | OperationResult::AzureResource(_) | OperationResult::FoundryResource(_) | OperationResult::BedrockChat(_)
            | OperationResult::BedrockOther(_) | OperationResult::BedrockServices(_) | OperationResult::BedrockImage(_) | OperationResult::BedrockAgent(_)
            | OperationResult::BedrockInteractive(_) | OperationResult::VertexPartner(_) | OperationResult::VertexMedia(_) | OperationResult::VertexService(_)
            | OperationResult::VertexEmbedding(_) | OperationResult::Regional(_)
        ) => return Ok(other),
    };
    let first = frames.next().await;
    if let Some(Ok(frame)) = &first
        && let Some(bytes) = frame.strip_prefix(b"data: ")
        && let Some(event) = bytes.strip_suffix(b"\n\n")
        && let Some(error) = error_event(event)
        && let Some(status) = error_status(&error)
    {
        #[rustfmt::skip]
        let body = serde_json::to_vec(&error).map_err(|source| CallError::Route(ChatError::Encode { source }))?;
        #[rustfmt::skip]
        return Err(CallError::Route(ChatError::Provider { response: Box::new(UpstreamResponse { status, headers: HeaderMap::new(), body }) }));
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
            if let Some(error) = error_event(&event) {
                pending.push_back(error);
                ended = true;
                break;
            }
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
