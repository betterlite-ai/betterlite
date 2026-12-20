use super::sanitize::without_credential;
use crate::api::responses_create::error::CreateError;
use crate::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use crate::api::responses_create_http::error::CreateError as HttpCreateError;
use crate::api::responses_parameters::error::ResponsesParametersError;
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
// the key goes before the redactor runs, since a configured key often has no prefix the redactor knows
fn scoped_context(text: &str, scope: &ClassScope<'_>, provider: &str) -> ErrorContext {
    ErrorContext {
        message: scope
            .redactor
            .redact_string(&without_credential(text, scope.credential)),
        model: Some(scope.model.to_owned()),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}
fn create_class(error: &CreateError, scope: &ClassScope<'_>) -> ErrorClass {
    if let CreateError::Param(ResponsesParametersError::UnsupportedParams { .. }) = error {
        let details = scoped_context(&error.to_string(), scope, scope.provider);
        return ErrorClass::UnsupportedParams(Box::new(details));
    }
    if let CreateError::Compatibility(_) | CreateError::Affinity(_) = error {
        return error.error_class(scope.provider, scope.model, scope.redactor);
    }
    // the dispatcher cuts provider and bridge text at 16 KiB, so a key split by that cut must go before it
    let (text, status_code, status_code_is_synthesized) =
        if let CreateError::Request(HttpCreateError::Provider(exception)) = error {
            (
                without_credential(&exception.message, scope.credential),
                Some(exception.status_code),
                exception.status_code_is_synthesized,
            )
        } else {
            (
                without_credential(&error.to_string(), scope.credential),
                None,
                false,
            )
        };
    let raw = RawException {
        model: scope.model.to_owned(),
        custom_llm_provider: scope.provider.to_owned(),
        error_str: text.clone(),
        status_code,
        status_code_is_synthesized,
        message: Some(text),
        body: None,
        exception_type: String::new(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), scope.redactor)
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
                let details = scoped_context(&error.to_string(), &own, "");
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
