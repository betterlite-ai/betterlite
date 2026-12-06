use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use betterlite_redact::structured::redact::redact_credentials_in_payload;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Serialize;
use thiserror::Error;

use crate::classifier_context::payload::ClassifierContext;
use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::classifier_verdict::response_format::TierClassificationFormat;

use super::error::ClassifierError;

// AUTOROUTER_CLASSIFIER_CALL_ORIGIN: what tells the proxy this call is not caller traffic
pub const CLASSIFIER_CALL_ORIGIN: &str = "autorouter_classifier";
pub const INTERNAL_CALL_ORIGIN_KEY: &str = "internal_call_origin";

#[derive(Debug, Error)]
pub enum ClassifierCallError {
    #[error("the classifier call timed out")]
    Timeout,
    #[error("the classifier call was cancelled")]
    Cancelled,
    #[error("the classifier call failed: {message}")]
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifierReply {
    pub content: String,
    pub cost: Option<Decimal>,
}

#[async_trait]
pub trait ClassifierCompletion: Send + Sync {
    async fn complete(&self, call: &ClassifierCall)
    -> Result<ClassifierReply, ClassifierCallError>;
}

// the one structured classifier call the service dispatches, with everything its safeguards read
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifierCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub response_format: TierClassificationFormat,
    pub reasoning_effort: Option<String>,
    pub timeout: Duration,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

// _classify_with_llm's message list: the rubric as the system role, then the ask and its images
pub(super) fn messages_for_call(
    context: &ClassifierContext,
    system_prompt: &str,
) -> Result<Vec<ChatMessage>, serde_json::Error> {
    let user = if context.images.is_empty() {
        MessageContent::Text(context.user_payload.clone())
    } else {
        let mut parts = Vec::with_capacity(context.images.len().saturating_add(1));
        let text = serde_json::to_vec(&TextPart {
            kind: "text",
            text: &context.user_payload,
        })?;
        parts.push(serde_json::from_slice(&text)?);
        for image in &context.images {
            let encoded = serde_json::to_vec(image)?;
            parts.push(serde_json::from_slice(&encoded)?);
        }
        MessageContent::Parts(parts)
    };
    Ok(vec![
        message(Role::System, MessageContent::Text(system_prompt.to_owned())),
        message(Role::User, user),
    ])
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

// forwarded_internal_call_metadata plus the origin stamp the caller always adds
pub fn forwarded_metadata(
    request_kwargs: Option<&RequestKwargs>,
) -> Result<RequestKwargs, CallbackMetadataError> {
    let parent = request_kwargs.and_then(|kwargs| {
        ["litellm_metadata", "metadata"].iter().find_map(|key| {
            let Some(Json::Object(metadata)) = kwargs.get(*key) else {
                return None;
            };
            (!metadata.is_empty()).then_some(metadata)
        })
    });
    let mut metadata = match parent {
        Some(metadata) => forward(metadata, Origin::AutorouterClassifier, Forwarding::Attached)?,
        None => RequestKwargs::new(),
    };
    metadata.insert(
        INTERNAL_CALL_ORIGIN_KEY.to_owned(),
        Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()),
    );
    Ok(metadata)
}

pub(super) struct CallRequest<'call> {
    pub kwargs: Option<&'call RequestKwargs>,
    pub model: &'call str,
    pub messages: &'call [ChatMessage],
    pub response_format: &'call TierClassificationFormat,
    pub reasoning_effort: Option<&'call str>,
    pub timeout: Duration,
}

// _call_classifier_model's arguments, built once before the bounded await
pub(super) fn classifier_call(
    request: &CallRequest<'_>,
) -> Result<ClassifierCall, ClassifierError> {
    let proxy_server_request = proxy_server_request(
        request.kwargs,
        request.model,
        request.messages,
        request.response_format,
        request.reasoning_effort,
    )?;
    let turn_off_message_logging = effective_logging_off(request.kwargs)?;
    Ok(ClassifierCall {
        model: request.model.to_owned(),
        messages: request.messages.to_vec(),
        response_format: request.response_format.clone(),
        reasoning_effort: request.reasoning_effort.map(str::to_owned),
        timeout: request.timeout,
        metadata: forwarded_metadata(request.kwargs)?,
        proxy_server_request,
        turn_off_message_logging,
        session: parent_session_kwargs(request.kwargs),
    })
}

// {"originating_request_masked": ..., "body": {"model": ..., **payload}}
fn proxy_server_request(
    request_kwargs: Option<&RequestKwargs>,
    model: &str,
    messages: &[ChatMessage],
    response_format: &TierClassificationFormat,
    reasoning_effort: Option<&str>,
) -> Result<Json, serde_json::Error> {
    let body = serde_json::to_value(ProxyBody {
        model,
        messages,
        response_format,
        reasoning_effort,
    })?;
    let mut request = IndexMap::new();
    request.insert(
        "originating_request_masked".to_owned(),
        masked_originating_request(request_kwargs),
    );
    request.insert("body".to_owned(), body);
    Ok(Json::Object(request))
}

// key order is the pinned payload's: model, messages, response_format, then the optional effort
#[derive(Serialize)]
struct ProxyBody<'body> {
    model: &'body str,
    messages: &'body [ChatMessage],
    response_format: &'body TierClassificationFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'body str>,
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
