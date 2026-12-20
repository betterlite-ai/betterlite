use crate::api::responses_create::error::CreateError;
use crate::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use std::convert::Infallible;
use std::error::Error as StdError;
pub trait OperationFailure: StdError + Send + Sync + 'static {
    fn operation_class(&self, provider: &str, model: &str, redactor: &Redactor) -> ErrorClass;
}
impl OperationFailure for Infallible {
    fn operation_class(&self, _provider: &str, _model: &str, _redactor: &Redactor) -> ErrorClass {
        match *self {}
    }
}
impl OperationFailure for CreateError {
    fn operation_class(&self, provider: &str, model: &str, redactor: &Redactor) -> ErrorClass {
        self.error_class(provider, model, redactor)
    }
}
impl OperationFailure for AsyncCreateError {
    fn operation_class(&self, _provider: &str, _model: &str, redactor: &Redactor) -> ErrorClass {
        match self.cause.as_ref() {
            AsyncCreateCause::Create(error) => {
                error.error_class(&self.provider, &self.model, redactor)
            }
            AsyncCreateCause::CredentialBoundary(error) => error.class(),
            AsyncCreateCause::ProviderResolution(error) => {
                resolution_class(error, &self.model, redactor)
            }
            AsyncCreateCause::NullResponse => {
                null_response_class(&self.provider, &self.model, redactor)
            }
        }
    }
}
fn resolution_class(error: &ResolutionError, model: &str, redactor: &Redactor) -> ErrorClass {
    let context = ErrorContext {
        message: redactor.redact_string(&error.to_string()),
        model: Some(model.to_owned()),
        provider: Some(String::new()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(context, None)))
}
fn null_response_class(provider: &str, model: &str, redactor: &Redactor) -> ErrorClass {
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: AsyncCreateCause::NullResponse.to_string(),
        status_code: None,
        status_code_is_synthesized: false,
        message: None,
        body: None,
        exception_type: String::from("ValueError"),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
