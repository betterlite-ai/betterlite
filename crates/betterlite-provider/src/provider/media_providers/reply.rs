use std::collections::BTreeMap;

use betterlite_core::api::fal::vision_chat::reply::transform_response;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::text_headers;
use betterlite_logging::logging_pre_post::args::AdditionalArgs;
use betterlite_logging::logging_pre_post::post_call::{PostCall, post_call};
use betterlite_openai::api::image_contracts::records::ImageHeaders;
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use chrono::Utc;
use indexmap::IndexMap;
use uuid::Uuid;

use super::{FalPrepared, rejected, unavailable};
use crate::anthropic_dispatch::gateway::logging::{TracingSink, state};
use crate::operation::{ChatCompletion, OperationError, OperationResult, success};
use crate::prepared::body::convert;

pub(super) fn decode(
    plan: &FalPrepared,
    raw: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let reply = success(raw)?;
    let now = Utc::now();
    let created = u64::try_from(now.timestamp()).map_err(|_negative| unavailable())?;
    let mut headers = ImageHeaders::new();
    for (name, value) in text_headers::<Vec<(String, String)>>(&reply.headers) {
        if let Some(current) = headers.get_mut(&name) {
            current.push_str(", ");
            current.push_str(&value);
        } else {
            headers.insert(name, value);
        }
    }
    let answer = transform_response(
        &plan.model,
        &headers,
        &reply.body,
        initial(created),
        created,
    )
    .map_err(|error| rejected(&error))?;
    let response = answer
        .response
        .with_reasoning(vec![answer.reasoning_content]);
    if let Some(runtime) = &plan.runtime {
        let (mut logging, env) = state(
            &TracingSink,
            &runtime.redactor,
            &plan.model,
            &response.id,
            now.fixed_offset(),
        )
        .map_err(|_failed| unavailable())?;
        let call = PostCall {
            original_response: convert(&response)?,
            input: plan.messages.clone(),
            additional_args: AdditionalArgs::default(),
        };
        post_call(&mut logging, &call, &env);
    }
    let result = response.for_client(plan.chat.client_model.as_deref());
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        result,
    ))))
}

fn initial(created: u64) -> ChatResponse {
    let choice = ChatChoice {
        index: 0,
        message: AssistantMessage {
            role: "assistant".to_owned(),
            content: None,
            reasoning_content: None,
            tool_calls: None,
            annotations: None,
            audio: None,
            refusal: None,
            provider_specific_fields: MessageProviderFields::default(),
        },
        finish_reason: None,
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    };
    ChatResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        object: "chat.completion".to_owned(),
        created,
        model: String::new(),
        choices: vec![choice],
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
        extra: IndexMap::new(),
    }
}
