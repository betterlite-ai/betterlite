use super::error::BindingError;
use crate::operation::OperationError;
use crate::operation::{ChatCompletion, OperationResult, success};
use crate::prepared::body::convert;
use crate::prepared::{PreparedChat, Upstream};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::bytez_wire::messages::RawMessage;
use betterlite_openai::bytez_wire::reply::{BytezReply, ReplyInput, decode_bytez_reply};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, MessageProviderFields,
};
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn decode(
    chat: &PreparedChat,
    upstream: Upstream,
) -> Result<OperationResult, BindingError> {
    let Upstream::Buffered(received) = upstream else {
        return Err(BindingError::Operation(
            OperationError::UnsupportedOperation {
                provider: ProviderId::Bytez.to_string(),
                operation: String::from("buffered reply"),
            },
        ));
    };
    let buffered = success(received)?;
    let body: Object = serde_json::from_slice(&chat.http.body)?;
    let messages: Vec<RawMessage> = convert(body.get("messages"))?;
    let model = chat.client_model.as_deref().unwrap_or_default();
    let reply = decode_bytez_reply(&ReplyInput {
        body: &buffered.body,
        status: buffered.status,
        model,
        created: system_clock(),
        messages: &messages,
        headers: &buffered.headers,
    })?;
    response(reply)
}

fn response(reply: BytezReply) -> Result<OperationResult, BindingError> {
    let message = AssistantMessage {
        role: String::from("assistant"),
        content: Some(reply.content),
        tool_calls: None,
        annotations: None,
        audio: None,
        refusal: None,
        reasoning_content: None,
        provider_specific_fields: MessageProviderFields::default(),
    };
    let choice = ChatChoice {
        index: 0,
        message,
        finish_reason: Some(String::from("stop")),
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    };
    let mut extra = IndexMap::new();
    extra.insert(
        String::from("provider_specific_fields"),
        serde_json::to_value(&reply.provider_specific_fields)?,
    );
    let response = ChatResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        object: String::from("chat.completion"),
        created: u64::try_from(reply.created)?,
        model: reply.model,
        choices: vec![choice],
        usage: convert(reply.usage)?,
        system_fingerprint: None,
        service_tier: None,
        extra,
    };
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        response,
    ))))
}
