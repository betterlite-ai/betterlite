use std::collections::BTreeMap;

use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::{
    MessagesNativeCallError, NativeMessagesFailure,
};
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_prepare::error::MessagesPrepareError;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::messages_options::error::MessagesOptionsError;
use betterlite_core::api::messages_options::mock::MockMessage;
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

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
            message,
            status: Some(status),
            model: None,
            provider: None,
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

// The request fields every failure of one call is reported under.
pub(crate) struct FailureContext<'failure> {
    pub(crate) model: &'failure str,
    pub(crate) provider: Option<&'failure str>,
    pub(crate) redactor: &'failure Redactor,
}

impl FailureContext<'_> {
    // The call's own model and provider fill the fields the class did not carry.
    fn attach(&self, mut failure: MessagesFailure) -> MessagesFailure {
        if failure.model.is_none() {
            failure.model = Some(self.model.to_owned());
        }
        if failure.provider.is_none() {
            failure.provider = self.provider.map(str::to_owned);
        }
        failure
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn prepare(&self, error: &MessagesPrepareError) -> MessagesFailure {
        match error {
            MessagesPrepareError::MissingCredential => self.attach(MessagesFailure {
                class: error.class_name().to_owned(),
                message: MISSING_CREDENTIAL.to_owned(),
                status: error.status_code(),
                model: None,
                provider: None,
            }),
            MessagesPrepareError::Beta(_) => self.attach(MessagesFailure::plain(error.to_string())),
        }
    }

    pub(crate) fn transform(&self, error: &TransformError) -> MessagesFailure {
        let status = error.status_code();
        let class = if status == 400 {
            "BadRequestError"
        } else {
            "InternalServerError"
        };
        self.attach(MessagesFailure::with_status(
            status,
            class,
            error.to_string(),
        ))
    }

    // A request no provider answered is LiteLLM's synthesized 500, with the transport's own text.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn transport(&self, error: &TransportError) -> MessagesFailure {
        self.attach(MessagesFailure::with_status(
            500,
            "InternalServerError",
            error.to_string(),
        ))
    }

    pub(crate) fn status(&self, status: u16, text: &str) -> MessagesFailure {
        let raw = RawException {
            model: self.model.to_owned(),
            custom_llm_provider: self.provider.unwrap_or_default().to_owned(),
            error_str: text.to_owned(),
            status_code: Some(status),
            status_code_is_synthesized: false,
            message: Some(text.to_owned()),
            body: None,
            exception_type: "AnthropicError".to_owned(),
        };
        self.attach(MessagesFailure::classified(&dispatch(
            &DispatchInput::Raw(Box::new(raw)),
            self.redactor,
        )))
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn execute(&self, error: &MessagesExecuteError) -> MessagesFailure {
        match error {
            MessagesExecuteError::Classified(class) => {
                self.attach(MessagesFailure::classified(class))
            }
            MessagesExecuteError::Raised(raised) => self.raised(raised),
            MessagesExecuteError::Transform(inner) => self.transform(inner),
            MessagesExecuteError::FakeStream(_)
            | MessagesExecuteError::MissingAttribute { .. }
            | MessagesExecuteError::DuplicateKeyword { .. }
            | MessagesExecuteError::AdvisorNotBuilt
            | MessagesExecuteError::FieldType { .. } => {
                self.attach(MessagesFailure::plain(error.to_string()))
            }
        }
    }

    pub(crate) fn raised(&self, raised: &RaisedException) -> MessagesFailure {
        self.attach(MessagesFailure {
            class: raised.class.clone(),
            message: raised.message.clone(),
            status: raised.status,
            model: None,
            provider: None,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn options(&self, error: &MessagesOptionsError) -> MessagesFailure {
        match error.classify() {
            Some(class) => self.attach(MessagesFailure::classified(&class)),
            None => self.attach(MessagesFailure::plain(error.to_string())),
        }
    }

    pub(crate) fn native(&self, failure: &NativeMessagesFailure) -> MessagesFailure {
        self.attach(MessagesFailure {
            class: failure.class.clone(),
            message: failure.message.clone(),
            status: failure.status,
            model: None,
            provider: None,
        })
    }

    // get_llm_provider refuses a model it cannot route with a 400; any other resolution failure is a 500.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn resolution(&self, error: &ResolutionError) -> MessagesFailure {
        let (status, class) = match error {
            ResolutionError::MissingProvider { .. } => (400_u16, "BadRequestError"),
            ResolutionError::EndpointWithoutProvider { .. }
            | ResolutionError::DefaultsA { .. }
            | ResolutionError::DefaultsB { .. } => (500_u16, "InternalServerError"),
        };
        self.attach(MessagesFailure::with_status(
            status,
            class,
            error.to_string(),
        ))
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn bridge(&self, error: &ModelInfoError) -> MessagesFailure {
        self.attach(MessagesFailure::plain(error.to_string()))
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn call(&self, error: &MessagesNativeCallError) -> MessagesFailure {
        match error {
            MessagesNativeCallError::Metadata(inner) => {
                self.attach(MessagesFailure::plain(inner.to_string()))
            }
            MessagesNativeCallError::Cache(inner) => self.execute(inner),
            MessagesNativeCallError::Options(inner) => self.options(inner),
            MessagesNativeCallError::Transform(inner) => self.transform(inner),
            MessagesNativeCallError::Resolution(inner) => self.resolution(inner),
            MessagesNativeCallError::Bridge(inner) => self.bridge(inner),
            MessagesNativeCallError::Unrepresentable { field } => self.attach(
                MessagesFailure::plain(format!("the field {field} must be a finite number")),
            ),
            MessagesNativeCallError::Native(inner) => self.native(inner),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn dispatch(&self, error: &MessagesDispatchError) -> MessagesFailure {
        match error {
            MessagesDispatchError::NotProjected | MessagesDispatchError::Bypassed => {
                self.attach(MessagesFailure::plain(error.to_string()))
            }
            MessagesDispatchError::Native(inner) => self.call(inner),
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
