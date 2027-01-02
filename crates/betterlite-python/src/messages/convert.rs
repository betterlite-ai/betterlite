use std::collections::BTreeMap;

use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_options::mock::MockMessage;
use betterlite_models::decisions::Json;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

mod tests;

const NONE_ANSWER: &str = "the anthropic messages call answered with no response";
const MCP_UNBUILT: &str = "the litellm_proxy MCP gateway expansion is not built yet";
const RESPONSES_UNBUILT: &str = "the responses API bridge for anthropic messages is not built yet";
const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct SessionWire {
    pub(crate) environment: Option<BTreeMap<String, String>>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) prompt_caching: Option<PromptCaching>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromptCaching {
    pub(crate) enabled: bool,
    pub(crate) ttl: Option<String>,
}

// What one call answers: the provider's own response object, or the stream of its server-sent event bytes.
pub(crate) enum MessagesAnswer {
    Response(Json),
    Stream(Box<dyn MessagesExecuteStream>),
}

// The JSON text raise_native_error rebuilds one LiteLLM exception from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
}

impl ErrorPayload {
    pub(crate) fn from_failure(failure: &MessagesFailure) -> Self {
        Self {
            kind: failure.class.clone(),
            message: failure.message.clone(),
            status_code: failure.status,
            llm_provider: failure.provider.clone(),
            model: failure.model.clone(),
            headers: BTreeMap::new(),
        }
    }
}

// The api_key argument never travels in the payload: MessagesNativeRequest skips that field, so the session lends its key.
pub(crate) fn lend_credentials(input: &mut MessagesDispatchInput, api_key: Option<&SecretString>) {
    let Some(request) = input.request.as_mut() else {
        return;
    };
    if request.api_key.is_none() {
        request.api_key = api_key.cloned();
    }
}

// The dispatcher's answer as Python receives it: the mock's body, the provider's body, or its byte stream.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn answer_of(
    result: MessagesNativeCallResult,
) -> Result<MessagesAnswer, MessagesFailure> {
    match result {
        MessagesNativeCallResult::Mock(message) => {
            Ok(MessagesAnswer::Response(mock_json(&message)?))
        }
        MessagesNativeCallResult::Native(entry) => match *entry {
            MessagesEntryResult::Response(value) => Ok(MessagesAnswer::Response(value)),
            MessagesEntryResult::Stream(stream) => Ok(MessagesAnswer::Stream(stream)),
            MessagesEntryResult::None => Err(MessagesFailure::plain(NONE_ANSWER.to_owned())),
        },
        MessagesNativeCallResult::Mcp(_) => Err(MessagesFailure::plain(MCP_UNBUILT.to_owned())),
        MessagesNativeCallResult::Responses(_) => {
            Err(MessagesFailure::plain(RESPONSES_UNBUILT.to_owned()))
        }
        MessagesNativeCallResult::Chat(_) => Err(MessagesFailure::plain(CHAT_UNBUILT.to_owned())),
    }
}

#[cfg_attr(test, mutants::skip)]
fn mock_json(message: &MockMessage) -> Result<Json, MessagesFailure> {
    let encoded = serde_json::to_string(message)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    serde_json::from_str(&encoded).map_err(|error| MessagesFailure::plain(error.to_string()))
}
