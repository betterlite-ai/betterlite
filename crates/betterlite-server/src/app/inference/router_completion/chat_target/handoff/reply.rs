use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatFailure, ChatStreamAnswer};
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_provider::anthropic_dispatch::AnthropicResult;
use betterlite_provider::anthropic_dispatch::gateway::reply::AnthropicReply;
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use betterlite_provider::bedrock_dispatch::gateway::frame_bytes;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_provider::self_hosted_dispatch::SelfHostedResult;
use betterlite_provider::vertex_dispatch::VertexAiResult;
use futures_util::StreamExt as _;

use crate::routes::chat::streaming::{ChatCalls, recovery};
use crate::stream_chunks::serialize::serialize_chunk;
use crate::stream_chunks::{ChunkKind, StreamChunk};

mod tests;

pub(super) struct Reply {
    pub(super) result: OperationResult,
    pub(super) headers: HeaderMap,
    pub(super) elapsed: Duration,
}

impl Reply {
    pub(super) async fn completed(
        self,
        calls: &ChatCalls,
        model: Option<&str>,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        let Self {
            result,
            mut headers,
            elapsed,
        } = self;
        let body = if let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) = result
        {
            bytes
        } else if let OperationResult::Anthropic(AnthropicResult::Reply(reply)) = result {
            anthropic_body(&reply).map_err(|source| ChatError::Encode { source })?
        } else if let OperationResult::VertexAi(VertexAiResult::Complete { body, .. }) = result {
            let chat: ChatResponse =
                serde_json::from_slice(&body).map_err(|source| ChatError::Decode { source })?;
            serde_json::to_vec(&chat.for_client(model))
                .map_err(|source| ChatError::Encode { source })?
        } else {
            let (completion, recovered) =
                recovery::completed(calls, result, headers, model).await?;
            headers = recovered;
            serde_json::to_vec(&completion).map_err(|source| ChatError::Encode { source })?
        };
        Ok(ChatCompletionAnswer {
            body,
            upstream_headers: headers,
            upstream_time: elapsed,
        })
    }

    pub(super) async fn streamed(self, calls: &ChatCalls) -> Result<ChatStreamAnswer, ChatFailure> {
        let Self {
            result,
            headers,
            elapsed,
        } = self;
        let body = if let OperationResult::Stream(stream) = result {
            stream.body_stream()
        } else if let OperationResult::OutputLimit { sent } = result {
            return recovery::stream(calls, &sent, headers, elapsed).await;
        } else if let OperationResult::BedrockChat(BedrockChatResult::Stream(stream)) = result {
            frame_bytes(stream)
        } else if let OperationResult::Anthropic(AnthropicResult::Stream(frames))
        | OperationResult::Regional(RegionalResult::Stream(frames))
        | OperationResult::SelfHosted(SelfHostedResult::Stream(frames)) = result
        {
            frames
        } else if let OperationResult::VertexAi(VertexAiResult::Stream(frames)) = result {
            frames
                .map(|frame| {
                    frame.map_err(|failure| {
                        tracing::warn!(error = ?failure, "the vertex stream failed");
                        HttpError::Timeout
                    })
                })
                .boxed()
        } else {
            return Err(ChatFailure::Mismatched);
        };
        Ok(ChatStreamAnswer {
            body,
            upstream_headers: headers,
            upstream_time: elapsed,
        })
    }
}

// Anthropic choices always carry message.content, including null for a tool-only turn.
fn anthropic_body(reply: &AnthropicReply) -> serde_json::Result<Vec<u8>> {
    let chunk = StreamChunk {
        body: serde_json::from_value(serde_json::to_value(reply)?)?,
        kind: ChunkKind::ModelFull,
        hidden: JsonObject::new(),
    };
    let mut body: JsonObject = serde_json::from_str(&serialize_chunk(&chunk))?;
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for choice in choices {
            if let Json::Object(fields) = choice
                && let Some(Json::Object(message)) = fields.get_mut("message")
            {
                message.entry("content".to_owned()).or_insert(Json::Null);
            }
        }
    }
    serde_json::to_vec(&body)
}
