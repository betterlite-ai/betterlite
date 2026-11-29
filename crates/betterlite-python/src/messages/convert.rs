use std::collections::BTreeMap;

use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_options::mock::MockMessage;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

mod failure;
mod tests;

// litellm's AuthenticationError for a call no Anthropic credential reaches
const MISSING_CREDENTIAL: &str = "Missing Anthropic API Key - A call is being made to anthropic but no key is set either in the environment variables or via params. Please set `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` in your environment vars";
const NONE_ANSWER: &str = "the anthropic messages call answered with no response";
const MCP_UNBUILT: &str = "the litellm_proxy MCP gateway expansion is not built yet";
const RESPONSES_UNBUILT: &str = "the responses API bridge for anthropic messages is not built yet";
const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";

// The session settings text: the environment its client and credentials read, and the key every call of it runs with.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SessionWire {
    pub(crate) environment: Option<BTreeMap<String, String>>,
    pub(crate) api_key: Option<String>,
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

// One failed call, in the terms LiteLLM's exception table understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessagesFailure {
    pub(crate) class: String,
    pub(crate) message: String,
    pub(crate) status: Option<u16>,
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
}

impl MessagesFailure {
    pub(crate) fn plain(message: String) -> Self {
        Self {
            class: "Exception".to_owned(),
            message,
            status: None,
            model: None,
            provider: None,
        }
    }

    fn classified(class: &ErrorClass) -> Self {
        let metadata = class.metadata();
        Self {
            class: class_name(class).to_owned(),
            message: class_message(class),
            status: class_status(class),
            model: metadata.model,
            provider: metadata.provider,
        }
    }

    fn with_status(status: u16, class: &'static str, message: String) -> Self {
        Self {
            class: class.to_owned(),
            status: Some(status),
            ..Self::plain(message)
        }
    }

    // The provider port's own error type, before the dispatcher fills the call's model and provider in.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn into_native(self) -> NativeMessagesFailure {
        NativeMessagesFailure {
            class: self.class,
            message: self.message,
            status: self.status,
            kind: None,
            param: None,
            code: None,
        }
    }
}

pub(crate) fn dispatch_input(text: &str) -> Result<MessagesDispatchInput, serde_json::Error> {
    serde_json::from_str(text)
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
