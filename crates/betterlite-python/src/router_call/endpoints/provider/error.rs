use crate::images::error::context;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::error::ErrorClass;
use betterlite_error::openai::{
    OpenaiExceptionInput, body::OpenaiErrorBody, map_openai_exception, map_openai_sdk_status,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::files::error::StatusError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use std::{error::Error, str};
#[derive(Debug, thiserror::Error)]
pub(super) enum EndpointError<E> {
    #[error("router endpoint request failed: {0}")]
    Invalid(#[source] E),
}
impl<E: Error> From<EndpointError<E>> for GenericError {
    fn from(error: EndpointError<E>) -> Self {
        status(Some(400), error.to_string())
    }
}
pub(super) fn internal<E>(source: E) -> GenericError
where
    E: Error,
{
    GenericError::from(ErrorClass::InternalServer(Box::new(context(
        source.to_string(),
        None,
        None,
    ))))
}
pub(super) fn status(status_code: Option<u16>, message: String) -> GenericError {
    GenericError::from(map_openai_exception(&OpenaiExceptionInput {
        model: String::new(),
        custom_llm_provider: "openai".to_owned(),
        error_str: message,
        status_code,
        status_code_is_synthesized: false,
        message: None,
        body: None,
    }))
}
pub(super) fn provider_status(
    error: StatusError,
    model: &str,
    redactor: &Redactor,
    sdk_headers: Option<ResponseHeaders>,
) -> GenericError {
    let input = OpenaiExceptionInput {
        model: model.to_owned(),
        custom_llm_provider: "openai".to_owned(),
        error_str: redactor.redact_internal_details(&error.message),
        status_code: Some(error.status),
        status_code_is_synthesized: false,
        message: None,
        body: Some(OpenaiErrorBody {
            kind: error.error_type,
            param: error.param,
            code: error.code,
            message: None,
            error: None,
        }),
    };
    sdk_headers.map_or_else(
        || GenericError::from(map_openai_exception(&input)),
        |headers| GenericError::from(map_openai_sdk_status(&input)).with_response_headers(headers),
    )
}
pub(super) fn openai(
    model: &str,
    provider: &str,
    status_code: Option<u16>,
    error_str: String,
    body: Option<OpenaiErrorBody>,
) -> ErrorClass {
    map_openai_exception(&OpenaiExceptionInput {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str,
        status_code,
        status_code_is_synthesized: false,
        message: None,
        body,
    })
}
#[derive(Clone, Copy)]
pub(super) enum UpstreamMode {
    Raw,
    Wrapped,
}

pub(super) fn upstream(
    response: &UpstreamResponse,
    model: &str,
    redactor: &Redactor,
    mode: UpstreamMode,
) -> GenericError {
    match mode {
        UpstreamMode::Wrapped => {
            let message = str::from_utf8(&response.body).unwrap_or("invalid UTF-8");
            GenericError::from(openai(
                model,
                "openai",
                Some(response.status),
                redactor.redact_internal_details(message),
                None,
            ))
        }
        UpstreamMode::Raw => {
            let details = StatusError::from_response(response.status, &response.body);
            provider_status(details, model, redactor, None)
                .with_response_headers(ResponseHeaders::from(&response.headers))
        }
    }
}
pub(super) fn transport(error: TransportError) -> GenericError {
    if matches!(
        error,
        TransportError::Deadline(_) | TransportError::ConnectTimeout(_)
    ) {
        status(Some(408), error.to_string())
    } else {
        internal(error)
    }
}
pub(super) fn dispatch(error: DispatchError, model: &str, redactor: &Redactor) -> GenericError {
    let status_code = dispatch_code(&error);
    let DispatchError::Rejected {
        error_type,
        param,
        code,
        message,
        ..
    } = error
    else {
        return status(Some(status_code), error.to_string());
    };
    provider_status(
        StatusError {
            status: status_code,
            error_type: (!error_type.is_empty()).then_some(error_type),
            param,
            code: Some(code),
            message,
        },
        model,
        redactor,
        None,
    )
}
const fn dispatch_code(error: &DispatchError) -> u16 {
    match error {
        DispatchError::DeadlineExpired { .. } => 408,
        DispatchError::Native { status, .. } | DispatchError::Rejected { status, .. } => *status,
        DispatchError::MissingDeployment { .. }
        | DispatchError::Rules { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. }
        | DispatchError::Chat { .. }
        | DispatchError::Embedding { .. } => 400,
    }
}
