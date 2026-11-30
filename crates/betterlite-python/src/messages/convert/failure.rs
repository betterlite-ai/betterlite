use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_native_call::error::MessagesNativeCallError;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_prepare::error::MessagesPrepareError;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;

use super::{MISSING_CREDENTIAL, MessagesFailure};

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

    // A timeout is LiteLLM's Timeout; a request no provider answered is its synthesized 500.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn transport(&self, error: &TransportError) -> MessagesFailure {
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
    pub(crate) fn call(&self, error: &MessagesNativeCallError) -> MessagesFailure {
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
