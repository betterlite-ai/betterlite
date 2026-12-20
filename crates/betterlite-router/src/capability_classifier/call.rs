use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;
use serde::Serialize;

use crate::capability_forecast::config::ResponseFormat;
use crate::capability_forecast::prompt::response_format;
use crate::classifier_context::images::ImagePart;
use crate::classifier_context::native::NativePayload;
use crate::classifier_context::payload::TaskAsks;
use crate::classifier_verdict::call::RequestKwargs;
use crate::llm_classifier::call::{
    CallRequest as SharedRequest, ClassifierCallError, ClassifierReply, classifier_call,
};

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
    let format = serde_json::from_value(serde_json::to_value(response_format(
        request.response_format,
    ))?)?;
    let parts = classifier_call::<CapabilityError>(&SharedRequest {
        kwargs: request.kwargs,
        model: request.model,
        messages: request.messages,
        response_format: &format,
        max_output_tokens: Some(request.max_output_tokens),
        reasoning_effort: request.reasoning_effort,
        encrypted_task: request.encrypted_task,
    })?;
    Ok(CapabilityCall {
        model: request.model.to_owned(),
        messages: request.messages.to_vec(),
        response_format: request.response_format,
        max_output_tokens: request.max_output_tokens,
        reasoning_effort: request.reasoning_effort.map(str::to_owned),
        timeout: request.timeout,
        native: parts.native,
        metadata: parts.metadata,
        proxy_server_request: parts.proxy_server_request,
        turn_off_message_logging: parts.turn_off_message_logging,
        session: parts.session,
    })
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
