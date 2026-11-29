use std::collections::BTreeMap;

use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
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
use super::{Call, GigachatCall, RegionalPrepared, RegionalRequest, RegionalResult, failure};
use crate::regional_host_dispatch::{compatible_gateway, embedding_gateway, nlp_cloud_gateway};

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
        Upstream::Streaming(response) => streaming(regional_prepared, response),
        Upstream::Anthropic(_upstream) => Err(failure(String::from(
            "the regional call was given an Anthropic answer",
        ))),
    }
}

fn buffered(
    prepared: &RegionalPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    match &prepared.call {
        Call::Gigachat(call) => {
            let reply = gigachat_reply(call, client_model(prepared), &response)?;
            aiohttp_reply(reply, false)
        }
        Call::Minimax(chat) => {
            let reply = body::parse::<ChatResponse>(response, "chat")?
                .for_client(chat.client_model.as_deref());
            aiohttp_reply(reply, true)
        }
        Call::NlpCloud(call) => nlp_cloud_gateway::decode(call, response),
        Call::Compatible(call) => compatible_gateway::decode(call, response),
        Call::Embedding(call) => embedding_gateway::decode(call, response),
    }
}

fn aiohttp_reply(
    reply: ChatResponse,
    keeps_empty_fields: bool,
) -> Result<OperationResult, OperationError> {
    Ok(OperationResult::Chat(ChatCompletion::AiohttpOpenAi(
        Box::new(client_reply(reply, keeps_empty_fields)?),
    )))
}

fn client_model(prepared: &RegionalPrepared) -> Option<&str> {
    match &prepared.request {
        RegionalRequest::Chat(request) => request.model.as_deref(),
        RegionalRequest::Embedding => None,
    }
}

// The request the frames writer reads; an embedding call has no frames to build.
fn chat_request(prepared: &RegionalPrepared) -> Result<&ChatRequest, OperationError> {
    match &prepared.request {
        RegionalRequest::Chat(request) => Ok(request),
        RegionalRequest::Embedding => Err(failure(String::from(
            "an embedding call has no stream frames",
        ))),
    }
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

fn streaming(
    prepared: &RegionalPrepared,
    response: StreamResponse,
) -> Result<OperationResult, OperationError> {
    match &prepared.call {
        Call::Gigachat(call) => Ok(OperationResult::Regional(RegionalResult::Stream(frames(
            gigachat_stream::chunks(response),
            "gigachat",
            chat_request(prepared)?,
            &call.call.model,
        )))),
        Call::Minimax(_chat) => Ok(OperationResult::Stream(Box::new(response))),
        Call::NlpCloud(call) => Ok(nlp_cloud_gateway::stream(
            call,
            response,
            chat_request(prepared)?,
        )),
        Call::Compatible(_call) => Ok(compatible_gateway::stream(response)),
        Call::Embedding(_call) => Ok(OperationResult::Stream(Box::new(response))),
    }
}
