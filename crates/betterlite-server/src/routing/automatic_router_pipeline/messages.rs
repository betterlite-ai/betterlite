use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_input_messages::InputRequest;
use betterlite_error::error::ErrorClass;
use betterlite_logging::datadog_llm_obs::values::{as_text, mapping_field};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::classifier_message_text::error::ClassifierTextError;
use betterlite_router::complexity_pipeline::PipelineError;
use betterlite_router::router_predicates::JsonMap;
use thiserror::Error;

use super::{ServerHook, Surface, failure, internal};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routing::classifier_context::{
    RequestMessagesError, anthropic_messages, responses_messages,
};
use crate::routing::semantic_router::CallerRequest;

pub(super) fn caller_request(fields: &JsonMap) -> CallerRequest<'_> {
    CallerRequest {
        metadata: fields.get("metadata"),
        litellm_metadata: fields.get("litellm_metadata"),
        litellm_params_metadata: mapping_field(fields, "litellm_params")
            .and_then(|params| params.get("metadata")),
        litellm_session_id: fields.get("litellm_session_id"),
        litellm_trace_id: fields.get("litellm_trace_id"),
        turn_off_message_logging: fields.get("turn_off_message_logging"),
    }
}

pub(super) async fn resolve(
    service: &ServerHook<'_>,
    call: &HookCall<'_>,
) -> Result<Vec<ChatMessage>, ErrorClass> {
    let kwargs = &*call.request_kwargs;
    let messages = call.messages.unwrap_or_default();
    match service.surface {
        Surface::Chat => return transcode(messages).map_err(internal),
        Surface::Responses if !messages.is_empty() => return transcode(messages).map_err(internal),
        Surface::Responses => {
            let Some(body) = call
                .input
                .or_else(|| kwargs.get("input"))
                .filter(|value| !matches!(value, Json::Null))
            else {
                return Ok(Vec::new());
            };
            let input = InputRequest {
                input: Some(body.clone()),
                instructions: kwargs
                    .get("instructions")
                    .and_then(as_text)
                    .map(str::to_owned),
            };
            responses(service, &input)
        }
        Surface::Messages => {
            let mut fields: Object = transcode(kwargs).map_err(internal)?;
            fields.insert(
                "messages".to_owned(),
                transcode(messages).map_err(internal)?,
            );
            anthropic_messages(&fields).await
        }
    }
    .map_err(|error| failure(400, error.to_string()))
}

fn responses(
    service: &ServerHook<'_>,
    input: &InputRequest,
) -> Result<Vec<ChatMessage>, RequestMessagesError> {
    let state = service.state;
    let cache = caller_tool_calls(
        &state.shared.tool_calls,
        state.config.general_settings.master_key.is_some(),
        service.caller,
    );

    responses_messages(input, false, ApiLimits::default(), &cache)
}

#[derive(Debug, Error)]
pub(super) enum ClassificationError {
    #[error(transparent)]
    Messages(#[from] RequestMessagesError),
    #[error(transparent)]
    Text(#[from] ClassifierTextError),
    #[error(transparent)]
    Pipeline(#[from] PipelineError),
}

pub(super) fn item(
    service: &ServerHook<'_>,
    item: &Json,
) -> Result<Vec<Json>, ClassificationError> {
    let input = InputRequest {
        input: Some(Json::List(vec![item.clone()])),
        instructions: None,
    };
    let messages = responses(service, &input)?;
    Ok(transcode(&messages).map_err(RequestMessagesError::from)?)
}
