use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_native_call::error::{
    MessagesNativeCallError, NativeMessagesFailure,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_prepare::error::MessagesPrepareError;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};

// litellm's AuthenticationError for a call no Anthropic credential reaches
const MISSING_CREDENTIAL: &str = "Missing Anthropic API Key - A call is being made to anthropic but no key is set either in the environment variables or via params. Please set `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` in your environment vars";

// One failed call, in the terms LiteLLM's exception table understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagesFailure {
    pub class: String,
    pub message: String,
    pub status: Option<u16>,
    pub model: Option<String>,
    pub provider: Option<String>,
}

impl MessagesFailure {
    #[must_use]
    pub fn plain(message: String) -> Self {
        Self {
            class: "Exception".to_owned(),
            message,
            status: None,
            model: None,
            provider: None,
        }
    }

    #[must_use]
    pub fn classified(class: &ErrorClass) -> Self {
        let metadata = class.metadata();
        Self {
            class: class_name(class).to_owned(),
            message: class_message(class),
            status: class_status(class),
            model: metadata.model,
            provider: metadata.provider,
        }
    }

    #[must_use]
    pub fn with_status(status: u16, class: &'static str, message: String) -> Self {
        Self {
            class: class.to_owned(),
            status: Some(status),
            ..Self::plain(message)
        }
    }

    // The provider port's own error type, before the dispatcher fills the call's model and provider in.
    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn into_native(self) -> NativeMessagesFailure {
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
pub struct FailureContext<'failure> {
    pub model: &'failure str,
    pub provider: Option<&'failure str>,
    pub redactor: &'failure Redactor,
}

impl FailureContext<'_> {
    // The call's own model and provider fill the fields the class did not carry.
    #[must_use]
    pub fn attach(&self, mut failure: MessagesFailure) -> MessagesFailure {
        if failure.model.is_none() {
            failure.model = Some(self.model.to_owned());
        }
        if failure.provider.is_none() {
            failure.provider = self.provider.map(str::to_owned);
        }
        failure
    }

    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn prepare(&self, error: &MessagesPrepareError) -> MessagesFailure {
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

    #[must_use]
    pub fn transform(&self, error: &TransformError) -> MessagesFailure {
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

    // A timeout is LiteLLM's Timeout; a request no provider answered is its synthesized 500.
    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn transport(&self, error: &TransportError) -> MessagesFailure {
        if matches!(
            error,
            TransportError::Deadline(_) | TransportError::ConnectTimeout(_)
        ) {
            return self.attach(MessagesFailure::with_status(
                408,
                "Timeout",
                error.to_string(),
            ));
        }
        self.attach(MessagesFailure::with_status(
            500,
            "InternalServerError",
            error.to_string(),
        ))
    }

    #[must_use]
    pub fn status(&self, status: u16, text: &str) -> MessagesFailure {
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

    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn execute(&self, error: &MessagesExecuteError) -> MessagesFailure {
        match error {
            MessagesExecuteError::Classified(class) => {
                self.attach(MessagesFailure::classified(class))
            }
            MessagesExecuteError::Raised(raised) => self.attach(MessagesFailure {
                class: raised.class.clone(),
                message: raised.message.clone(),
                status: raised.status,
                model: None,
                provider: None,
            }),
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

    // get_llm_provider refuses a model it cannot route with a 400; any other resolution failure is a 500.
    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn resolution(&self, error: &ResolutionError) -> MessagesFailure {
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

    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn call(&self, error: &MessagesNativeCallError) -> MessagesFailure {
        match error {
            MessagesNativeCallError::Metadata(inner) => {
                self.attach(MessagesFailure::plain(inner.to_string()))
            }
            MessagesNativeCallError::Cache(inner) => self.execute(inner),
            MessagesNativeCallError::Options(inner) => inner.classify().map_or_else(
                || self.attach(MessagesFailure::plain(inner.to_string())),
                |class| self.attach(MessagesFailure::classified(&class)),
            ),
            MessagesNativeCallError::Transform(inner) => self.transform(inner),
            MessagesNativeCallError::Resolution(inner) => self.resolution(inner),
            MessagesNativeCallError::Bridge(inner) => {
                self.attach(MessagesFailure::plain(inner.to_string()))
            }
            MessagesNativeCallError::Unrepresentable { field } => self.attach(
                MessagesFailure::plain(format!("the field {field} must be a finite number")),
            ),
            MessagesNativeCallError::Native(inner) => self.attach(MessagesFailure {
                class: inner.class.clone(),
                message: inner.message.clone(),
                status: inner.status,
                model: None,
                provider: None,
            }),
        }
    }

    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub fn dispatch(&self, error: &MessagesDispatchError) -> MessagesFailure {
        match error {
            MessagesDispatchError::NotProjected | MessagesDispatchError::Bypassed => {
                self.attach(MessagesFailure::plain(error.to_string()))
            }
            MessagesDispatchError::Native(inner) => self.call(inner),
        }
    }
}
