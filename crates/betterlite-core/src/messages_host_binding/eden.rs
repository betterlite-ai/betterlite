use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::edenai_common::require_api_key;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::edenai_messages::{self, EdenAiMessagesError, EnvironmentInput, ReplyInput};
use crate::json_messages_policy::{JsonMessagesPolicy, MessagesCredentials};

use super::error::MessagesHostError;
use super::{MessagesHostCall, MessagesHostException};

// the JSON subclass's key step: the caller's key, then litellm.api_key, then EDENAI_API_KEY
pub(super) fn api_key(
    call: &MessagesHostCall<'_>,
) -> Result<Option<SecretString>, MessagesHostError> {
    require_api_key(call.api_key, call.model, call.sources.eden)
        .map(Some)
        .map_err(EdenAiMessagesError::from)
        .map_err(MessagesHostError::from)
}

// the parent reads the key back off the headers, so its validation only runs after the key step passed
pub(super) fn validate_environment(
    policy: &JsonMessagesPolicy,
    call: &MessagesHostCall<'_>,
    headers: Headers,
) -> Result<Headers, EdenAiMessagesError> {
    edenai_messages::validate_environment(
        policy,
        EnvironmentInput {
            headers,
            api_key: call.api_key,
            model: call.model,
            env: call.sources.eden,
            lookup: call.sources.lookup,
            optional_params: call.optional_params,
            messages: call.messages,
        },
    )
}

// the JSON parent's get_complete_url: the caller's base, then EDENAI_API_BASE, then the descriptor's default
pub(super) fn complete_url(
    policy: &JsonMessagesPolicy,
    call: &MessagesHostCall<'_>,
    api_base: Option<&str>,
) -> Result<String, EdenAiMessagesError> {
    let credentials = MessagesCredentials {
        api_base,
        api_key: None,
        global_api_key: None,
        lookup: call.sources.lookup,
    };
    policy
        .complete_url(&credentials)
        .map_err(EdenAiMessagesError::from)
}

// the JSON subclass forwards cache hints unless the descriptor asks for ttl and strips the billing block
pub(super) async fn transform_request<Capabilities>(
    policy: &JsonMessagesPolicy,
    capabilities: &mut Capabilities,
    call: &MessagesHostCall<'_>,
) -> Result<Object, EdenAiMessagesError>
where
    Capabilities: ThinkingCapabilities + Send,
{
    policy
        .transform_request(
            capabilities,
            call.model,
            call.messages.to_vec(),
            call.optional_params.clone(),
        )
        .await
        .map_err(EdenAiMessagesError::from)
}

pub(super) fn transform_response(
    body: &[u8],
    status: u16,
    limits: &ApiLimits,
    state: &mut LoggingState,
) -> Result<ResponseRecord, EdenAiMessagesError> {
    edenai_messages::transform_response(ReplyInput {
        body,
        status,
        limits,
        state,
    })
}

// EdenAIException is Eden's subclass of BaseLLMException, with the same fields
pub(super) fn exception(error_message: &str, status_code: u16) -> MessagesHostException {
    MessagesHostException {
        status_code: Some(status_code),
        message: error_message.to_owned(),
        class_name: "EdenAIException",
    }
}
