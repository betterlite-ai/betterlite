use super::sanitize::without_credential;
use crate::api::responses_create::error::CreateError;
use crate::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use crate::api::responses_create_http::error::CreateError as HttpCreateError;
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::vector_store_http_write::error::BaseLlmException;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use std::convert::Infallible;
use std::error::Error as StdError;
pub trait OperationFailure: StdError + Send + Sync + 'static {
    fn operation_class(
        &self,
        provider: &str,
        model: &str,
        redactor: &Redactor,
        credential: Option<&SecretString>,
    ) -> ErrorClass;
}
impl OperationFailure for Infallible {
    fn operation_class(
        &self,
        _provider: &str,
        _model: &str,
        _redactor: &Redactor,
        _credential: Option<&SecretString>,
    ) -> ErrorClass {
        match *self {}
    }
}
fn create_class(
    error: &CreateError,
    provider: &str,
    model: &str,
    redactor: &Redactor,
    credential: Option<&SecretString>,
) -> ErrorClass {
    if let CreateError::Request(HttpCreateError::Provider(exception)) = error {
        // the class builder cuts provider text at 16 KiB, so a key split by that cut must go before it
        let scrubbed = CreateError::Request(HttpCreateError::Provider(BaseLlmException {
            message: without_credential(&exception.message, credential),
            ..exception.clone()
        }));
        return scrubbed.error_class(provider, model, redactor);
    }
    if let CreateError::Param(ResponsesParametersError::UnsupportedParams { .. }) = error {
        return ErrorClass::UnsupportedParams(Box::new(ErrorContext {
            message: redactor.redact_string(&error.to_string()),
            model: Some(model.to_owned()),
            provider: Some(provider.to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }));
    }
    error.error_class(provider, model, redactor)
}
impl OperationFailure for CreateError {
    fn operation_class(
        &self,
        provider: &str,
        model: &str,
        redactor: &Redactor,
        credential: Option<&SecretString>,
    ) -> ErrorClass {
        create_class(self, provider, model, redactor, credential)
    }
}
impl OperationFailure for AsyncCreateError {
    fn operation_class(
        &self,
        _provider: &str,
        _model: &str,
        redactor: &Redactor,
        credential: Option<&SecretString>,
    ) -> ErrorClass {
        match self.cause.as_ref() {
            AsyncCreateCause::Create(error) => {
                create_class(error, &self.provider, &self.model, redactor, credential)
            }
            AsyncCreateCause::CredentialBoundary(error) => error.class(),
            AsyncCreateCause::ProviderResolution(error) => {
                let details = ErrorContext {
                    message: redactor.redact_string(&error.to_string()),
                    model: Some(self.model.clone()),
                    provider: Some(String::new()),
                    max_retries: None,
                    num_retries: None,
                    body_type: None,
                    body_param: None,
                    body_code: None,
                };
                ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(details, None)))
            }
            AsyncCreateCause::NullResponse => {
                let raw = RawException {
                    model: self.model.clone(),
                    custom_llm_provider: self.provider.clone(),
                    error_str: AsyncCreateCause::NullResponse.to_string(),
                    status_code: None,
                    status_code_is_synthesized: false,
                    message: None,
                    body: None,
                    exception_type: String::from("ValueError"),
                };
                dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
            }
        }
    }
}
