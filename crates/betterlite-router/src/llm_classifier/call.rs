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
use serde_json::Number;
use thiserror::Error;

use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_context::images::ImagePart;
use crate::classifier_context::native::{NativePayload, NativeRequest, native_payload};
use crate::classifier_context::payload::ClassifierContext;
use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::classifier_verdict::error::ClassifierVerdictError;
use crate::classifier_verdict::response_format::TierClassificationFormat;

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifierCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub response_format: TierClassificationFormat,
    pub reasoning_effort: Option<String>,
    // the Responses form a delegated task takes; None sends the chat-completions form
    pub native: Option<NativePayload>,
    pub timeout: Duration,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

// the system rubric and task body both classifier calls send, with image parts after the text
pub(crate) fn classifier_call_messages(
    system_prompt: &str,
    user_payload: &str,
    images: &[ImagePart],
) -> Result<Vec<ChatMessage>, serde_json::Error> {
    let user = if images.is_empty() {
        MessageContent::Text(user_payload.to_owned())
    } else {
        let mut parts = Vec::with_capacity(images.len().saturating_add(1));
        let text = serde_json::to_vec(&TextPart {
            kind: "text",
            text: user_payload,
        })?;
        parts.push(serde_json::from_slice(&text)?);
        for image in images {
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

// _classify_with_llm's message list: the rubric as the system role, then the ask and its images
pub(super) fn messages_for_call(
    context: &ClassifierContext,
    system_prompt: &str,
) -> Result<Vec<ChatMessage>, serde_json::Error> {
    classifier_call_messages(
        system_prompt,
        context.user_payload.as_str(),
        context.images.as_slice(),
    )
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

pub(crate) struct CallRequest<'call> {
    pub kwargs: Option<&'call RequestKwargs>,
    pub model: &'call str,
    pub messages: &'call [ChatMessage],
    pub response_format: &'call Json,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<&'call str>,
    pub encrypted_task: Option<&'call Json>,
}

pub(crate) struct CallParts {
    pub native: Option<NativePayload>,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

// _call_classifier_model's arguments, built once before the bounded await
pub(crate) fn classifier_call<ErrorType>(request: &CallRequest<'_>) -> Result<CallParts, ErrorType>
where
    ErrorType: From<ClassifierContextError>
        + From<ClassifierVerdictError>
        + From<CallbackMetadataError>
        + From<serde_json::Error>,
{
    let native = match request.encrypted_task {
        Some(task) => Some(native_payload(&NativeRequest {
            messages: request.messages,
            response_format: request.response_format,
            encrypted_task: task,
            reasoning_effort: request.reasoning_effort,
        })?),
        None => None,
    };
    let proxy_server_request = proxy_server_request(request, native.as_ref())?;
    let turn_off_message_logging = effective_logging_off(request.kwargs)?;
    Ok(CallParts {
        native,
        metadata: forwarded_metadata(request.kwargs)?,
        proxy_server_request,
        turn_off_message_logging,
        session: parent_session_kwargs(request.kwargs),
    })
}

// {"originating_request_masked": ..., "body": {"model": ..., **payload}}
fn proxy_server_request(
    request: &CallRequest<'_>,
    native: Option<&NativePayload>,
) -> Result<Json, serde_json::Error> {
    let fields: IndexMap<String, Json> = match native {
        Some(payload) => serde_json::from_value(serde_json::to_value(payload)?)?,
        None => serde_json::from_value(serde_json::to_value(ChatBody {
            messages: request.messages,
            response_format: request.response_format,
            reasoning_effort: request.reasoning_effort,
        })?)?,
    };
    let mut body = IndexMap::with_capacity(fields.len().saturating_add(1));
    body.insert("model".to_owned(), Json::Text(request.model.to_owned()));
    body.extend(fields);
    if let Some(limit) = request.max_output_tokens {
        let key = if native.is_some() {
            "max_output_tokens"
        } else {
            "max_tokens"
        };
        body.insert(key.to_owned(), Json::Number(Number::from(limit)));
    }
    let mut request_body = IndexMap::new();
    request_body.insert(
        "originating_request_masked".to_owned(),
        masked_originating_request(request.kwargs),
    );
    request_body.insert("body".to_owned(), Json::Object(body));
    Ok(Json::Object(request_body))
}

// key order is the pinned payload's: model, messages, response_format, then the optional effort
#[derive(Serialize)]
struct ChatBody<'body> {
    messages: &'body [ChatMessage],
    response_format: &'body Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'body str>,
}

// masked_originating_request: the parent request's body with every credential-named value replaced
pub(crate) fn masked_originating_request(request_kwargs: Option<&RequestKwargs>) -> Json {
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
