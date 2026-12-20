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
pub struct ClassScope<'scope> {
    pub provider: &'scope str,
    pub model: &'scope str,
    pub redactor: &'scope Redactor,
    pub credential: Option<&'scope SecretString>,
}
pub trait OperationFailure: StdError + Send + Sync + 'static {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass;
}
impl OperationFailure for Infallible {
    fn operation_class(&self, _scope: &ClassScope<'_>) -> ErrorClass {
        match *self {}
    }
}
fn named_context(message: String, model: &str, provider: &str) -> ErrorContext {
    ErrorContext {
        message,
        model: Some(model.to_owned()),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}
fn create_class(error: &CreateError, scope: &ClassScope<'_>) -> ErrorClass {
    if let CreateError::Request(HttpCreateError::Provider(exception)) = error {
        // the class builder cuts provider text at 16 KiB, so a key split by that cut must go before it
        let scrubbed = CreateError::Request(HttpCreateError::Provider(BaseLlmException {
            message: without_credential(&exception.message, scope.credential),
            ..exception.clone()
        }));
        return scrubbed.error_class(scope.provider, scope.model, scope.redactor);
    }
    if let CreateError::Param(ResponsesParametersError::UnsupportedParams { .. }) = error {
        let message = scope.redactor.redact_string(&error.to_string());
        let details = named_context(message, scope.model, scope.provider);
        return ErrorClass::UnsupportedParams(Box::new(details));
    }
    error.error_class(scope.provider, scope.model, scope.redactor)
}
impl OperationFailure for CreateError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        create_class(self, scope)
    }
}
impl OperationFailure for AsyncCreateError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let own = ClassScope {
            provider: &self.provider,
            model: &self.model,
            ..*scope
        };
        match self.cause.as_ref() {
            AsyncCreateCause::Create(error) => create_class(error, &own),
            AsyncCreateCause::CredentialBoundary(error) => error.class(),
            AsyncCreateCause::ProviderResolution(error) => {
                let message = own.redactor.redact_string(&error.to_string());
                let details = named_context(message, own.model, "");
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
                dispatch(&DispatchInput::Raw(Box::new(raw)), scope.redactor)
            }
        }
    }
}
