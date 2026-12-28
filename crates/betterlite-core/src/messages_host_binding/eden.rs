use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::edenai_common::require_api_key;
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::edenai_messages::{self, EdenAiMessagesError, ReplyInput};
use crate::json_messages_policy::{JsonMessagesPolicy, MessagesCredentials};

use super::json::credentials;
use super::{MessagesHostCall, MessagesHostException};

pub(super) fn api_key(call: &MessagesHostCall<'_>) -> Result<SecretString, EdenAiMessagesError> {
    let env = call.sources.eden;
    // The shared resolver drops empty environment text, but Messages accepts a final empty manager answer.
    require_api_key(call.api_key, call.model, env)
        .or_else(|missing| env.api_key.clone().ok_or(missing))
        .map_err(EdenAiMessagesError::from)
}

// the parent resolves the key from the api_key argument and only looks for an existing auth header
pub(super) fn validate_environment(
    policy: &JsonMessagesPolicy,
    call: &MessagesHostCall<'_>,
    headers: Headers,
) -> Result<Headers, EdenAiMessagesError> {
    let key = api_key(call)?;
    let resolved = MessagesCredentials {
        api_key: Some(&key),
        ..credentials(call, None)
    };
    policy
        .validate_environment(headers, &resolved, call.optional_params, call.messages)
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
        status_code,
        message: error_message.to_owned(),
        class_name: "EdenAIException",
    }
}
