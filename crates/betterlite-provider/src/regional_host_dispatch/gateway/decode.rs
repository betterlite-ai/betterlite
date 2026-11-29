use std::collections::BTreeMap;

use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::response::{AssistantMessage, ChatChoice, ChatResponse};
use betterlite_openai::compatible_wire;
use betterlite_openai::gigachat_chat::options::STRUCTURED_OUTPUT;
use betterlite_openai::gigachat_chat::reply::{ReplyInput, transform_response};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_prompts::arguments::json::Json;
use indexmap::IndexMap;
use serde::Serialize;

use crate::aiohttp_openai_dispatch::{AiohttpChatResponse, AiohttpChoice, AiohttpMessage};
use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::{PreparedRequest, Upstream};
use crate::stream_frames::frames;

use super::execute::gigachat_error;
use super::stream as gigachat_stream;
use super::{Call, GigachatCall, Regional, RegionalPrepared, RegionalResult, failure};

pub(super) fn decode(
    _regional: Regional,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let PreparedRequest::Regional(regional_prepared) = prepared else {
        return Err(failure(String::from(
            "the regional adapter was given another prepared request",
        )));
    };
    match upstream {
        Upstream::Buffered(response) => buffered(regional_prepared, response),
        Upstream::Streaming(response) => Ok(streaming(regional_prepared, response)),
        Upstream::Anthropic(_upstream) => Err(failure(String::from(
            "the regional call was given an Anthropic answer",
        ))),
    }
}

fn buffered(
    prepared: &RegionalPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let (reply, keeps_empty_fields) = match &prepared.call {
        Call::Gigachat(call) => (
            gigachat_reply(call, prepared.request.model.as_deref(), response)?,
            false,
        ),
        Call::Minimax(chat) => (
            body::parse::<ChatResponse>(response, "chat")?.for_client(chat.client_model.as_deref()),
            true,
        ),
    };
    Ok(OperationResult::Chat(ChatCompletion::AiohttpOpenAi(
        Box::new(client_reply(reply, keeps_empty_fields)?),
    )))
}

fn gigachat_reply(
    call: &GigachatCall,
    client_model: Option<&str>,
    response: UpstreamResponse,
) -> Result<ChatResponse, OperationError> {
    let structured_output = matches!(
        call.call.optional_params.get(STRUCTURED_OUTPUT),
        Some(Json::Bool(true))
    );
    let reply = transform_response(
        &UuidIds,
        &ReplyInput {
            status_code: response.status,
            body: &response.body,
            model: &call.call.model,
            created: u64::try_from(compatible_wire::system_clock()).unwrap_or_default(),
            structured_output,
        },
    )
    .map_err(gigachat_error)?;
    // the proxy answers with the model the client asked for, not the one the provider stamped
    Ok(reply.for_client(client_model))
}

// LiteLLM's client answer carries no provider_specific_fields on the message for either provider,
// and its Choices keeps an empty one only when the caller passed it: GigaChat's transform passes
// none, while the shared handler behind MiniMax passes the dict it built from the choice's keys.
pub(super) fn client_reply(
    reply: ChatResponse,
    keeps_empty_fields: bool,
) -> Result<AiohttpChatResponse, OperationError> {
    let mut choices = Vec::new();
    for choice in reply.choices {
        choices.push(client_choice(choice, keeps_empty_fields)?);
    }
    Ok(AiohttpChatResponse {
        id: Some(reply.id),
        object: Some(reply.object),
        created: Some(reply.created),
        model: Some(reply.model),
        choices,
        system_fingerprint: reply.system_fingerprint,
        usage: reply.usage,
    })
}

fn client_choice(
    choice: ChatChoice,
    keeps_empty_fields: bool,
) -> Result<AiohttpChoice, OperationError> {
    let mut fields = BTreeMap::new();
    for (name, value) in choice.provider_specific_fields {
        fields.insert(name, converted(value)?);
    }
    let provider_specific_fields = (keeps_empty_fields || !fields.is_empty()).then_some(fields);
    Ok(AiohttpChoice {
        index: choice.index,
        message: client_message(choice.message)?,
        finish_reason: choice.finish_reason,
        logprobs: choice.logprobs.map(converted).transpose()?,
        provider_specific_fields,
        extra: IndexMap::new(),
    })
}

fn client_message(message: AssistantMessage) -> Result<AiohttpMessage, OperationError> {
    let mut extra = IndexMap::new();
    if let Some(annotations) = message.annotations {
        extra.insert(String::from("annotations"), converted(annotations)?);
    }
    if let Some(audio) = message.audio {
        extra.insert(String::from("audio"), converted(audio)?);
    }
    // LiteLLM moves a provider's refusal into the message's provider_specific_fields
    if let Some(refusal) = message.provider_specific_fields.refusal {
        let fields = IndexMap::from([(String::from("refusal"), JsonValue::Text(refusal))]);
        extra.insert(
            String::from("provider_specific_fields"),
            JsonValue::Object(fields),
        );
    }
    Ok(AiohttpMessage {
        role: Some(message.role),
        content: message.content,
        function_call: None,
        tool_calls: message.tool_calls,
        extra,
    })
}

// The openai crate's chat projection round-trips its passthrough values as serde_json's own type,
// while a provider body is typed; the conversion cannot fail on a value that was already JSON.
fn converted<T>(value: T) -> Result<JsonValue, OperationError>
where
    T: Serialize,
{
    let serialized =
        serde_json::to_value(value).map_err(|source| OperationError::Encode { source })?;
    serde_json::from_value(serialized).map_err(|source| OperationError::Decode {
        operation: "chat",
        source,
    })
}

fn streaming(prepared: &RegionalPrepared, response: StreamResponse) -> OperationResult {
    match &prepared.call {
        Call::Gigachat(call) => OperationResult::Regional(RegionalResult::Stream(frames(
            gigachat_stream::chunks(response),
            "gigachat",
            &prepared.request,
            &call.call.model,
        ))),
        Call::Minimax(_chat) => OperationResult::Stream(Box::new(response)),
    }
}
