use std::str::from_utf8;

use betterlite_core::api::messages_chat_call::error::MessagesChatCallError;
use betterlite_core::api::messages_chat_prepare::prepare::PrepareError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::RequestError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::provider_error::ErrorBodyKind;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;

use super::super::chat::GatewayChatError;
use super::super::render;
use crate::messages_call::MessagesCallError;

pub(super) fn chat_failure(
    context: &FailureContext<'_>,
    error: MessagesChatCallError<GatewayChatError>,
) -> MessagesCallError {
    match error {
        MessagesChatCallError::Completion(GatewayChatError::NotFound { model }) => {
            MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                route_endpoint("anthropic_messages").unwrap_or("anthropic_messages"),
                &model,
                true,
            ))
        }
        MessagesChatCallError::Completion(GatewayChatError::Failure(ChatFailure::Route(route))) => {
            route_failure(context, &route)
        }
        MessagesChatCallError::Completion(GatewayChatError::Failure(
            ChatFailure::InvalidControl { source },
        )) => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some(source.param().to_owned()),
            source.to_string(),
        ),
        MessagesChatCallError::Preparation(PrepareError::Context(inner)) => render::context(&inner),
        MessagesChatCallError::Completion(GatewayChatError::Request(source)) => {
            request_failure(&source)
        }
        other @ (MessagesChatCallError::Arguments(_)
        | MessagesChatCallError::Preparation(_)
        | MessagesChatCallError::Completion(_)
        | MessagesChatCallError::Output(_)
        | MessagesChatCallError::StreamTranslation
        | MessagesChatCallError::ResponseTranslation) => render::plain(other.to_string()),
    }
}

fn route_failure(context: &FailureContext<'_>, error: &ChatError) -> MessagesCallError {
    if let ChatError::Provider { response } = error {
        let text = from_utf8(&response.body).unwrap_or("");
        return render::failure(context.status(response.status, text));
    }
    let facts = error.failure(context.redactor, ErrorBodyKind::Structured);
    render::called(
        facts.status,
        facts.error_type,
        facts.param,
        error.to_string(),
    )
}

fn request_failure(source: &RequestError) -> MessagesCallError {
    match source {
        RequestError::Unsupported { name } => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some(name.clone()),
            source.to_string(),
        ),
        RequestError::FieldType { name } => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some((*name).to_owned()),
            source.to_string(),
        ),
        RequestError::Body { .. } => render::plain(source.to_string()),
    }
}
