use std::collections::BTreeMap;

use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::compatible_wire::{NEW_ID, ReplyOptions, system_clock};
use betterlite_openai::local_servers::oobabooga::error::ReplyError;
use betterlite_openai::local_servers::oobabooga::reply as oobabooga_reply;

use crate::openai_dispatch::OpenAi;
use crate::operation::{ChatCompletion, OperationError, OperationResult, success};
use crate::prepared::{PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::error::DispatchError;
use crate::self_hosted_dispatch::lemonade;

use super::{client_model, dispatch_error, failure, raised};

// The OpenAI-wire members and every stream keep the OpenAI adapter's decode; lemonade and oobabooga read their own replies.
pub(super) fn decode(
    member: SelfHosted,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    if matches!(prepared.kind(), PreparedKind::Stream(_)) {
        return <OpenAi as Adapter>::decode(&OpenAi, prepared, upstream);
    }
    if member == SelfHosted::Lemonade {
        return lemonade_reply(prepared, upstream);
    }
    if member == SelfHosted::Oobabooga {
        return oobabooga_chat_reply(prepared, upstream);
    }
    <OpenAi as Adapter>::decode(&OpenAi, prepared, upstream)
}

// LemonadeChatConfig.transform_response: the model named lemonade/ plus the request's, before the proxy's own model wins
fn lemonade_reply(
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let Upstream::Buffered(response) = upstream else {
        return Err(failure(String::from(
            "the lemonade reply arrived as a stream",
        )));
    };
    let checked = success(response)?;
    let model = request_model(prepared)?;
    let options = ReplyOptions {
        json_mode: false,
        provider: None,
        base_model: None,
        identifier: NEW_ID,
        clock: system_clock,
    };
    let reply = lemonade::transform_response(&checked.body, &model, &options)
        .map_err(DispatchError::from)
        .map_err(dispatch_error)?;
    let completion = reply.response.for_client(client_model(prepared));
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        completion,
    ))))
}

// OobaboogaChatCompletion.transform_response: the content, the usage, and ModelResponse's defaults around them
fn oobabooga_chat_reply(
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let Upstream::Buffered(response) = upstream else {
        return Err(failure(String::from(
            "the oobabooga reply arrived as a stream",
        )));
    };
    let status = response.status;
    let checked = success(response)?;
    let text =
        String::from_utf8(checked.body).map_err(|error| raised(Some(status), error.to_string()))?;
    let model = request_model(prepared)?;
    let reply = oobabooga_reply::transform_response(&model, status, &text, system_clock())
        .map_err(reply_error)?;
    let completion = oobabooga_completion(reply, prepared);
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        completion,
    ))))
}

// ModelResponse's defaults around the content and the usage OobaboogaChatCompletion's reply carries.
fn oobabooga_completion(
    reply: oobabooga_reply::ChatReply,
    prepared: &PreparedRequest,
) -> ChatResponse {
    ChatResponse {
        id: format!("chatcmpl-{}", uuid::Uuid::new_v4()),
        object: String::from("chat.completion"),
        created: u64::try_from(reply.created).unwrap_or_default(),
        model: reply.model,
        choices: vec![ChatChoice {
            index: 0,
            message: AssistantMessage {
                role: String::from("assistant"),
                content: reply.content,
                tool_calls: None,
                annotations: None,
                audio: None,
                refusal: None,
                provider_specific_fields: MessageProviderFields::default(),
            },
            finish_reason: Some(String::from("stop")),
            logprobs: None,
            provider_specific_fields: BTreeMap::new(),
        }],
        usage: ChatUsage {
            prompt_tokens: reply.usage.prompt_tokens,
            completion_tokens: reply.usage.completion_tokens,
            total_tokens: reply.usage.total_tokens,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        },
        system_fingerprint: None,
        service_tier: None,
    }
    .for_client(client_model(prepared))
}

// The model the request names is the deployment's, already stripped of its provider prefix.
pub(super) fn request_model(prepared: &PreparedRequest) -> Result<String, OperationError> {
    #[derive(serde::Deserialize)]
    struct WireRequest {
        model: Option<String>,
    }
    let chat = match prepared.kind() {
        PreparedKind::Chat(chat) | PreparedKind::Embedding(chat) => chat,
        PreparedKind::Stream(_) | PreparedKind::Other => {
            return Err(failure(String::from(
                "the reply belongs to no buffered request",
            )));
        }
    };
    let request: WireRequest = serde_json::from_slice(&chat.http.body)
        .map_err(|source| OperationError::Encode { source })?;
    request
        .model
        .ok_or_else(|| failure(String::from("the request names no model")))
}

pub(super) fn reply_error(error: ReplyError) -> OperationError {
    match error {
        ReplyError::Server(failure) => raised(Some(failure.status_code), failure.message),
        ReplyError::Shape { source } => raised(Some(500), source.to_string()),
        ReplyError::Missing { field } => raised(Some(500), format!("the reply has no {field}")),
    }
}
