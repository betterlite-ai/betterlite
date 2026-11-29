use std::collections::BTreeMap;

use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire;
use betterlite_openai::gigachat_chat::options::STRUCTURED_OUTPUT;
use betterlite_openai::gigachat_chat::reply::{ReplyInput, transform_response};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_prompts::arguments::json::Json;

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::{PreparedRequest, Upstream};
use crate::stream_frames::frames;

use super::execute::gigachat_error;
use super::stream as gigachat_stream;
use super::{Call, GigachatCall, RegionalPrepared, RegionalResult, failure};

pub(super) fn decode(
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
            gigachat_reply(call, prepared.request.model.as_deref(), &response)?,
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
    response: &UpstreamResponse,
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

// LiteLLM keeps a choice's provider map only when its handler built one, and never the message's.
pub(super) fn client_reply(
    reply: ChatResponse,
    keeps_empty_fields: bool,
) -> Result<AiohttpChatResponse, OperationError> {
    let usage = reply.usage.clone();
    let mut shape: AiohttpChatResponse = body::convert(reply)?;
    shape.usage = usage;
    for choice in &mut shape.choices {
        let provider_fields = &choice.provider_specific_fields;
        if !keeps_empty_fields && provider_fields.as_ref().is_some_and(BTreeMap::is_empty) {
            choice.provider_specific_fields = None;
        }
        // ChatResponse always writes the message's map, and a refusal is the only key that goes there
        let message = &mut choice.message;
        if null_refusal(message.extra.get("provider_specific_fields")) {
            message.extra.shift_remove("provider_specific_fields");
        }
    }
    Ok(shape)
}

fn null_refusal(fields: Option<&JsonValue>) -> bool {
    let Some(JsonValue::Object(entries)) = fields else {
        return false;
    };
    entries.len() == 1 && entries.get("refusal") == Some(&JsonValue::Null)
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
