use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::edenai_common::require_api_key;
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::edenai_messages::{self, EdenAiMessagesError, EnvironmentInput, ReplyInput};
use crate::json_messages_policy::JsonMessagesPolicy;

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

// the parent resolves the key from the api_key argument and only looks for an existing auth header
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
        status_code,
        message: error_message.to_owned(),
        class_name: "EdenAIException",
    }
}
