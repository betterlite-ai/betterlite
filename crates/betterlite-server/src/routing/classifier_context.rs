use betterlite_config::sections::classifier_context as section;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_input_messages::{InputRequest, input_messages};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_server_guardrails::guardrails::anthropic_translation::input_scan::error::StructuredMessagesError;
use betterlite_server_guardrails::guardrails::anthropic_translation::input_scan::get_structured_messages;
use thiserror::Error;

mod tests;

// the classifier context bounds of one deployment, defaults included
#[must_use]
pub fn deployment_context(settings: &section::Settings, deployment: usize) -> ContextSettings {
    settings
        .deployments
        .get(deployment)
        .and_then(Option::as_ref)
        .map_or_else(ContextSettings::default, ContextSettings::from_config)
}

#[derive(Debug, Error)]
pub enum RequestMessagesError {
    #[error(transparent)]
    ResponsesInput(#[from] InputMessagesError),
    #[error(transparent)]
    StructuredMessages(#[from] StructuredMessagesError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
}

// B080's Responses input as the chat-completion messages the classifier reads
pub fn responses_messages(
    request: &InputRequest,
    replay_reasoning: bool,
    limits: ApiLimits,
    cache: &DualLocalCache,
) -> Result<Vec<ChatMessage>, RequestMessagesError> {
    Ok(transcode(&input_messages(
        request,
        replay_reasoning,
        limits,
        cache,
    )?)?)
}

// the Messages surface as the same structured messages, translated by B3675's guardrail service
pub async fn anthropic_messages(data: &JsonMap) -> Result<Vec<ChatMessage>, RequestMessagesError> {
    let Some(messages) = get_structured_messages(data).await? else {
        return Ok(Vec::new());
    };
    Ok(transcode(&messages)?)
}
