use betterlite_core::api::copilot_chat::reply::transform_response;
use betterlite_core::api::copilot_embedding::error::CopilotEmbeddingError;
use betterlite_core::api::copilot_embedding::reply::transform_embedding_response;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::error::CompatibleWireError;
use betterlite_openai::compatible_wire::{
    NEW_ID, ReplyOptions, decode_compatible_chat_reply, system_clock,
};
use betterlite_openai::embedding::EmbeddingResponse;

use crate::operation::{ChatCompletion, OperationError, OperationResult, success};
use crate::prepared::Upstream;

use super::headers::{copilot_embedding_failure, copilot_failure};
use super::{Subscription, SubscriptionOperation, SubscriptionPrepared, stream, unsupported};

const OPTIONS: ReplyOptions<'static> = ReplyOptions {
    json_mode: false,
    provider: None,
    base_model: None,
    identifier: NEW_ID,
    clock: system_clock,
};

pub(super) fn decode(
    prepared: &SubscriptionPrepared,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    match (&prepared.operation, upstream) {
        (SubscriptionOperation::Chat(operation), Upstream::Streaming(response))
            if prepared.stream =>
        {
            match prepared.member {
                // every ChatGPT stream gets its own tool-call map; the Copilot stream is OpenAI's own
                Subscription::Chatgpt => Ok(stream::answer(operation, response)),
                Subscription::GithubCopilot => Ok(OperationResult::Stream(Box::new(response))),
            }
        }
        (SubscriptionOperation::Chat(_), Upstream::Buffered(response)) if !prepared.stream => {
            match prepared.member {
                Subscription::Chatgpt => chatgpt_reply(prepared, response),
                Subscription::GithubCopilot => copilot_reply(prepared, response),
            }
        }
        (SubscriptionOperation::Embedding(_), Upstream::Buffered(response)) => {
            embedding_reply(response)
        }
        // a refused stream arrives as a finished body, which the caller renders as the provider's own error
        (
            SubscriptionOperation::Chat(_) | SubscriptionOperation::Embedding(_),
            Upstream::Buffered(response),
        ) => {
            success(response)?;
            Err(unsupported(prepared.member, "provider endpoint"))
        }
        (
            SubscriptionOperation::Chat(_) | SubscriptionOperation::Embedding(_),
            Upstream::Streaming(_) | Upstream::Anthropic(_),
        ) => Err(unsupported(prepared.member, "provider endpoint")),
    }
}

fn chatgpt_reply(
    prepared: &SubscriptionPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let checked = success(response)?;
    let reply = compatible(&checked.body)?;
    finish(prepared, reply)
}

// CopilotChatConfig.transform_response repairs a native Claude reply before the common decoder reads it.
fn copilot_reply(
    prepared: &SubscriptionPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let checked = success(response)?;
    let decoded = transform_response(checked, None, false, NEW_ID).map_err(copilot_failure)?;
    let reply = compatible(&decoded.response.body)?;
    finish(prepared, reply)
}

fn finish(
    prepared: &SubscriptionPrepared,
    reply: ChatResponse,
) -> Result<OperationResult, OperationError> {
    let completion = reply.for_client(prepared.client_model.as_deref());
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        completion,
    ))))
}

fn compatible(body: &[u8]) -> Result<ChatResponse, OperationError> {
    decode_compatible_chat_reply(body, &OPTIONS)
        .map(|reply| reply.response)
        .map_err(|error| match error {
            CompatibleWireError::Json(source) | CompatibleWireError::Reply(source) => {
                OperationError::Decode {
                    operation: "chat",
                    source,
                }
            }
        })
}

fn embedding_reply(response: UpstreamResponse) -> Result<OperationResult, OperationError> {
    let checked = success(response)?;
    // the B249 post-call sink is injected by the caller that logs; this adapter reads the reply only
    let reply: EmbeddingResponse =
        match transform_embedding_response(&checked.body, &mut |_text| {}) {
            Ok(reply) => reply,
            Err(CopilotEmbeddingError::Decode { source }) => {
                return Err(OperationError::Decode {
                    operation: "embedding",
                    source,
                });
            }
            Err(other) => return Err(copilot_embedding_failure(other)),
        };
    Ok(OperationResult::Embedding(Box::new(reply)))
}
