use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use betterlite_redact::structured::redact::redact_credentials_in_payload;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Number;

use crate::capability_forecast::config::ResponseFormat;
use crate::capability_forecast::prompt::{ResponseFormatBody, response_format};
use crate::classifier_context::images::ImagePart;
use crate::classifier_context::native::{NativePayload, NativeRequest, native_payload};
use crate::classifier_context::payload::TaskAsks;
use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::llm_classifier::call::{ClassifierCallError, ClassifierReply, forwarded_metadata};

use super::error::CapabilityError;

#[async_trait]
pub trait CapabilityCompletion: Send + Sync {
    async fn complete(&self, call: &CapabilityCall)
    -> Result<ClassifierReply, ClassifierCallError>;
}

// one structured capability verdict call, with everything its safeguards and the wire record read
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub response_format: ResponseFormat,
    pub max_output_tokens: u32,
    pub reasoning_effort: Option<String>,
    // the Responses form a delegated task takes; None sends the chat-completions form
    pub native: Option<NativePayload>,
    pub timeout: Duration,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

pub(super) struct CallRequest<'call> {
    pub kwargs: Option<&'call RequestKwargs>,
    pub model: &'call str,
    pub messages: &'call [ChatMessage],
    pub response_format: ResponseFormat,
    pub max_output_tokens: u32,
    pub reasoning_effort: Option<&'call str>,
    pub encrypted_task: Option<&'call Json>,
    pub timeout: Duration,
}

// _call_classifier_model's capability arguments, built once before the bounded await
pub(super) fn capability_call(
    request: &CallRequest<'_>,
) -> Result<CapabilityCall, CapabilityError> {
    let native = match request.encrypted_task {
        Some(task) => {
            let encoded = serde_json::to_value(response_format(request.response_format))?;
            let format: Json = serde_json::from_value(encoded)?;
            Some(native_payload(&NativeRequest {
                messages: request.messages,
                response_format: &format,
                encrypted_task: task,
                reasoning_effort: request.reasoning_effort,
            })?)
        }
        None => None,
    };
    Ok(CapabilityCall {
        model: request.model.to_owned(),
        messages: request.messages.to_vec(),
        response_format: request.response_format,
        max_output_tokens: request.max_output_tokens,
        reasoning_effort: request.reasoning_effort.map(str::to_owned),
        // built before `native` moves, since it reads the Responses payload the move would take
        proxy_server_request: proxy_server_request(request, native.as_ref())?,
        native,
        timeout: request.timeout,
        metadata: forwarded_metadata(request.kwargs)?,
        turn_off_message_logging: effective_logging_off(request.kwargs)?,
        session: parent_session_kwargs(request.kwargs),
    })
}

// {"originating_request_masked": ..., "body": {"model": ..., **payload}}
fn proxy_server_request(
    request: &CallRequest<'_>,
    native: Option<&NativePayload>,
) -> Result<Json, CapabilityError> {
    let mut body = IndexMap::with_capacity(8);
    body.insert("model".to_owned(), Json::Text(request.model.to_owned()));
    body.extend(payload_fields(request, native)?);
    let mut wrapper = IndexMap::with_capacity(2);
    wrapper.insert(
        "originating_request_masked".to_owned(),
        masked_originating_request(request.kwargs),
    );
    wrapper.insert("body".to_owned(), Json::Object(body));
    Ok(Json::Object(wrapper))
}

// the payload keys after model, in the pinned order: max_tokens for chat, max_output_tokens for Responses
fn payload_fields(
    request: &CallRequest<'_>,
    native: Option<&NativePayload>,
) -> Result<IndexMap<String, Json>, CapabilityError> {
    let Some(payload) = native else {
        let format = response_format(request.response_format);
        return Ok(serde_json::from_value(serde_json::to_value(ChatBody {
            messages: request.messages,
            response_format: &format,
            reasoning_effort: request.reasoning_effort,
            max_tokens: request.max_output_tokens,
        })?)?);
    };
    let mut fields: IndexMap<String, Json> =
        serde_json::from_value(serde_json::to_value(payload)?)?;
    fields.insert(
        "max_output_tokens".to_owned(),
        Json::Number(Number::from(request.max_output_tokens)),
    );
    Ok(fields)
}

// the chat-completions payload in the order LiteLLM builds it
#[derive(Serialize)]
struct ChatBody<'body> {
    messages: &'body [ChatMessage],
    response_format: &'body ResponseFormatBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'body str>,
    max_tokens: u32,
}

// masked_originating_request: the parent request's body with every credential-named value replaced
fn masked_originating_request(request_kwargs: Option<&RequestKwargs>) -> Json {
    let Some(body) = request_kwargs.and_then(|kwargs| {
        let Some(Json::Object(request)) = kwargs.get("proxy_server_request") else {
            return None;
        };
        request.get("body")
    }) else {
        return Json::Null;
    };
    let Ok(serialized) = serde_json::to_value(body) else {
        return Json::Null;
    };
    let Some(fields) = serialized.as_object() else {
        return Json::Null;
    };
    serde_json::from_value(redact_credentials_in_payload(fields)).unwrap_or(Json::Null)
}

// _classify_with_capability_llm's message list: the packaged card, then the opening task and its follow-up
pub(super) fn messages_for_call(
    asks: &TaskAsks,
    images: &[ImagePart],
    system_prompt: &str,
) -> Result<Vec<ChatMessage>, serde_json::Error> {
    let latest = asks.latest_follow_up.as_deref();
    let mut task = vec![message(
        Role::User,
        MessageContent::Text(asks.opening_task.clone()),
    )];
    if let Some(follow_up) = latest {
        task.push(message(
            Role::User,
            MessageContent::Text(follow_up.to_owned()),
        ));
    }
    if !images.is_empty() {
        let parts = content_parts(latest.unwrap_or(asks.opening_task.as_str()), images)?;
        if let Some(last) = task.last_mut() {
            *last = message(Role::User, MessageContent::Parts(parts));
        }
    }
    let mut messages = Vec::with_capacity(task.len().saturating_add(1));
    messages.push(message(
        Role::System,
        MessageContent::Text(system_prompt.to_owned()),
    ));
    messages.extend(task);
    Ok(messages)
}

// the last task message's text and the newest user turn's inline images
fn content_parts(text: &str, images: &[ImagePart]) -> Result<Vec<ContentPart>, serde_json::Error> {
    let mut parts = Vec::with_capacity(images.len().saturating_add(1));
    let encoded = serde_json::to_vec(&TextPart { kind: "text", text })?;
    parts.push(serde_json::from_slice(&encoded)?);
    for image in images {
        let image_encoded = serde_json::to_vec(image)?;
        parts.push(serde_json::from_slice(&image_encoded)?);
    }
    Ok(parts)
}

fn message(role: Role, content: MessageContent) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(content),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

#[derive(Serialize)]
struct TextPart<'text> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'text str,
}
