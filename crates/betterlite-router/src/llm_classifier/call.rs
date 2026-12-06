use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Serialize;
use thiserror::Error;

use crate::classifier_context::images::ImagePart;
use crate::classifier_context::payload::ClassifierContext;
use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::classifier_verdict::response_format::TierClassificationFormat;

use super::error::ClassifierError;

// AUTOROUTER_CLASSIFIER_CALL_ORIGIN: what tells the proxy this call is not caller traffic
pub const CLASSIFIER_CALL_ORIGIN: &str = "autorouter_classifier";
pub const INTERNAL_CALL_ORIGIN_KEY: &str = "internal_call_origin";
// DEFAULT_MAX_RECURSE_DEPTH: a container buried deeper is replaced wholesale
const MAX_REDACT_DEPTH: usize = 100;

#[derive(Debug, Error)]
pub enum ClassifierCallError {
    #[error("the classifier call timed out")]
    Timeout,
    #[error("the classifier call was cancelled")]
    Cancelled,
    #[error("the classifier call failed: {message}")]
    Failed { message: String },
}

impl ClassifierCallError {
    #[must_use]
    pub const fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout)
    }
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
        parts.push(text_part(&context.user_payload)?);
        for image in &context.images {
            parts.push(image_part(image)?);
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

fn text_part(text: &str) -> Result<ContentPart, serde_json::Error> {
    let encoded = serde_json::to_vec(&TextPart { kind: "text", text })?;
    serde_json::from_slice(&encoded)
}

fn image_part(image: &ImagePart) -> Result<ContentPart, serde_json::Error> {
    let encoded = serde_json::to_vec(image)?;
    serde_json::from_slice(&encoded)
}

// forwarded_internal_call_metadata plus the origin stamp the caller always adds
pub fn forwarded_metadata(
    request_kwargs: Option<&RequestKwargs>,
) -> Result<RequestKwargs, CallbackMetadataError> {
    let parent = request_kwargs.and_then(|kwargs| {
        ["litellm_metadata", "metadata"]
            .iter()
            .find_map(|key| match kwargs.get(*key) {
                Some(Json::Object(metadata)) if !metadata.is_empty() => Some(metadata),
                _ => None,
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
    let Some(body) = request_kwargs.and_then(|kwargs| match kwargs.get("proxy_server_request") {
        Some(Json::Object(request)) => request.get("body"),
        _ => None,
    }) else {
        return Json::Null;
    };
    match body {
        Json::Object(fields) => redact_mapping(&SensitiveDataMasker::default(), fields, 0),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => Json::Null,
    }
}

fn redact_mapping(
    masker: &SensitiveDataMasker,
    fields: &IndexMap<String, Json>,
    depth: usize,
) -> Json {
    let mut redacted = IndexMap::with_capacity(fields.len());
    for (key, value) in fields {
        redacted.insert(key.clone(), redact_entry(masker, key, value, depth));
    }
    Json::Object(redacted)
}

// redact_credentials_in_payload's walk: a credential-named value goes, a container past the bound goes
fn redact_entry(masker: &SensitiveDataMasker, key: &str, value: &Json, depth: usize) -> Json {
    if !matches!(value, Json::Null) && masker.is_sensitive_key(key, &[]) {
        return Json::Text(REDACTED.to_owned());
    }
    match value {
        Json::Object(fields) => {
            if depth >= MAX_REDACT_DEPTH {
                Json::Text(REDACTED.to_owned())
            } else {
                redact_mapping(masker, fields, depth.saturating_add(1))
            }
        }
        Json::List(items) => {
            if depth >= MAX_REDACT_DEPTH {
                return Json::Text(REDACTED.to_owned());
            }
            Json::List(
                items
                    .iter()
                    .map(|item| redact_entry(masker, "", item, depth.saturating_add(1)))
                    .collect(),
            )
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => value.clone(),
    }
}
