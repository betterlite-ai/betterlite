use crate::prepared::body::headers::CallerHeaders as _;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_context::chat_config_selection::cohere::{CohereRoute, get_cohere_route};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_openai::cohere_chat_v1::reply::{ReplyInput as V1ReplyInput, decode_cohere_chat_v1};
use betterlite_openai::cohere_chat_v1::{self, CohereV1ChatConfig};
use betterlite_openai::cohere_chat_v2;
use betterlite_openai::cohere_chat_v2::reply::{
    AssistantReply, ReplyInput as V2ReplyInput, decode_cohere_chat_v2,
};
use betterlite_openai::cohere_streams;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use http::HeaderMap;
use uuid::Uuid;

use super::Common;
use super::error::FamilyError;
use super::request::url;
use super::{Call, CohereChatDecode, Decode, EmbeddingRerankPrepared, EmbeddingRerankResult};
use crate::prepared::body::{
    self,
    headers::{insert_sources, merged_sources, supplied_error},
};
use crate::prepared::deployment::Deployment;

// main.py's two Cohere chat defaults, which differ in host as well as version
const V1_DEFAULT_URL: &str = "https://api.cohere.ai/v1/chat";
const V2_DEFAULT_URL: &str = "https://api.cohere.com/v2/chat";

pub fn prepare(
    common: &Common<'_>,
    request: &ChatRequest,
    stream: bool,
    deployment: &Deployment,
) -> Result<EmbeddingRerankPrepared, FamilyError> {
    if !matches!(common.provider, ProviderId::Cohere | ProviderId::CohereChat) {
        return Err(FamilyError::UnknownProvider {
            provider: common.provider.to_string(),
        });
    }
    let route = get_cohere_route(common.model);
    // v2 drops every version prefix from the model it sends, and v1 keeps it
    let (model, default) = match route {
        CohereRoute::V1 => (common.model.to_owned(), V1_DEFAULT_URL),
        CohereRoute::V2 => (common.model.replace("v2/", ""), V2_DEFAULT_URL),
    };
    let base = common
        .settings
        .resolve_api_base(common.api_base)
        .unwrap_or_else(|| default.to_owned());
    let body = body(
        route,
        (model.as_str(), base.as_str()),
        request,
        stream,
        deployment,
    )?;
    let decode = envelope(route, model, request.clone());
    Ok(EmbeddingRerankPrepared(Call {
        url: url("cohere", &base)?,
        headers: chat_headers(common, request)?,
        body: serde_json::to_vec(&Json::Object(body))?,
        timeout: common.timeout,
        stream,
        client_model: request.model.clone(),
        decode,
    }))
}

fn chat_headers(common: &Common<'_>, request: &ChatRequest) -> Result<HeaderMap, FamilyError> {
    let supplied = request.caller_headers().map_err(supplied_error)?;
    let mut headers = common
        .settings
        .resolve_headers(supplied.as_ref().or(common.headers), common.extra_headers);
    let key = common.settings.resolve_api_key(common.api_key);
    cohere_streams::validate_environment(&mut headers, &key.unwrap_or_default());
    let mut wire_headers = HeaderMap::new();
    let mut ordered = request.caller_entries().map_err(supplied_error)?;
    ordered.extend(headers);
    insert_sources(&mut wire_headers, merged_sources(Headers::new(), &ordered))?;
    Ok(wire_headers)
}

// LiteLLM mints the reply's id and reads the clock, so the envelope is made before the answer arrives
fn envelope(route: CohereRoute, model: String, request: ChatRequest) -> Decode {
    Decode::CohereChat(Box::new(CohereChatDecode {
        version: route,
        model,
        created: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs()),
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        request,
    }))
}

// the reply arrives as the version's own shape, and each one decodes into the chat answer
pub(super) fn decode(
    chat: &CohereChatDecode,
    response: &UpstreamResponse,
) -> Result<EmbeddingRerankResult, FamilyError> {
    let answer = match chat.version {
        CohereRoute::V1 => {
            EmbeddingRerankResult::CohereV1Chat(Box::new(decode_cohere_chat_v1(V1ReplyInput {
                body: &response.body,
                status: response.status,
                model: &chat.model,
                created: chat.created,
                id: chat.id.clone(),
                finish_reason: None,
            })?))
        }
        CohereRoute::V2 => {
            EmbeddingRerankResult::CohereV2Chat(Box::new(decode_cohere_chat_v2(V2ReplyInput {
                body: &response.body,
                status: response.status,
                model: &chat.model,
                created: chat.created,
                id: chat.id.clone(),
                finish_reason: None,
                message: AssistantReply::default(),
                // LiteLLM mints an id for a tool call the reply left without one
                next_id: || Uuid::new_v4().to_string(),
            })?))
        }
    };
    Ok(answer)
}

// get_optional_params runs first, the version's map_openai_params next, and the provider fields join last
fn body(
    route: CohereRoute,
    (model, base): (&str, &str),
    request: &ChatRequest,
    stream: bool,
    deployment: &Deployment,
) -> Result<Object, FamilyError> {
    let fields = body::chat_request_fields(request)?;
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let supported: &[&'static str] = match route {
        CohereRoute::V1 => &cohere_chat_v1::SUPPORTED_OPENAI_PARAMS,
        CohereRoute::V2 => &cohere_chat_v2::SUPPORTED_OPENAI_PARAMS,
    };
    let mapping = body::listed_parameters(&fields.params, supported, model, deployment)?;
    let standard: Object = body::convert(mapping.standard)?;
    let mut options = match route {
        CohereRoute::V1 => cohere_chat_v1::map_openai_params(&standard, Object::new()),
        CohereRoute::V2 => cohere_chat_v2::map_openai_params(&standard, Object::new()),
    };
    let extra: Object = body::convert(mapping.provider_fields)?;
    options.extend(extra);
    // map_openai_params copies the stream flag whenever the caller set one, and the chat and text routes always read a bool
    options.insert(String::from("stream"), Json::Bool(stream));
    body::drop_nested_paths(&mut options, &policy.additional_drop_params)?;
    match route {
        CohereRoute::V1 => v1_request(request, &options),
        CohereRoute::V2 => v2_request(model, base, request, &options),
    }
}

// v1 sends the messages as one message and leaves its endpoint to name the model
fn v1_request(request: &ChatRequest, options: &Object) -> Result<Object, FamilyError> {
    let config = CohereV1ChatConfig::with_settings(Object::new())?;
    let value = serde_json::to_value(&request.messages)?;
    let messages: Vec<Message> = serde_json::from_value(value)?;
    Ok(cohere_chat_v1::request_options(
        &cohere_chat_v1::RequestInput {
            config: &config,
            messages: &messages,
            optional_params: options,
        },
    )?)
}

// v2 sends the messages as they are, under the model with its version prefix dropped
fn v2_request(
    model: &str,
    base: &str,
    request: &ChatRequest,
    options: &Object,
) -> Result<Object, FamilyError> {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let complete = cohere_chat_v2::complete_url(Some(base))?;
    Ok(cohere_chat_v2::request_body(
        &cohere_chat_v2::RequestInput {
            model,
            messages: &request.messages,
            optional_params: options,
            api_base: Some(complete.as_str()),
            environment: &environment,
            downloads: &RefuseDownloads,
        },
    )?)
}
