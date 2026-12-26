use crate::batch_calls::convert::ConvertError as BatchConvertError;
use crate::batch_listing::convert::ConvertError as ListingConvertError;
use crate::embeddings::session::header_map;
use crate::images::convert::ConvertError as ImageConvertError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::embedding::EmbeddingFailure;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::openai::{OpenaiExceptionInput, body::OpenaiErrorBody, map_openai_exception};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::embedding::EmbeddingError;
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::image_edits::error::ImageEditError;
use betterlite_openai::vector_stores::error::VectorStoreError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use std::{error::Error, time::TryFromFloatSecsError};
#[derive(Debug, thiserror::Error)]
pub(super) enum EndpointError {
    #[error("router endpoint request failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid base64 file: {0}")]
    File(#[from] base64::DecodeError),
    #[error("invalid router endpoint: {0}")]
    Target(#[from] DeploymentError),
    #[error("invalid endpoint URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("invalid file client configuration: {0}")]
    FilesClient(#[from] FilesError),
    #[error("invalid endpoint timeout: {0}")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("invalid image edit parameter: {0}")]
    ImageConvert(#[from] ImageConvertError),
    #[error("invalid image edit environment: {0}")]
    ImageEdit(#[from] ImageEditError),
    #[error("invalid batch payload: {0}")]
    BatchConvert(#[from] BatchConvertError),
    #[error("invalid batch listing payload: {0}")]
    ListingConvert(#[from] ListingConvertError),
    #[error("invalid vector store request: {0}")]
    VectorStore(#[from] VectorStoreError),
}
impl From<EndpointError> for GenericError {
    fn from(error: EndpointError) -> Self {
        status(Some(400), error.to_string())
    }
}
pub(super) fn internal<E>(source: E) -> GenericError
where
    E: Error,
{
    GenericError::from(ErrorClass::InternalServer(Box::new(ErrorContext {
        message: source.to_string(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    })))
}
pub(super) fn status(status_code: Option<u16>, message: String) -> GenericError {
    let details = OpenaiExceptionInput {
        model: String::new(),
        custom_llm_provider: "openai".to_owned(),
        error_str: message,
        status_code,
        status_code_is_synthesized: false,
        message: None,
        body: None,
    };
    GenericError::from(map_openai_exception(&details))
}
pub(super) fn provider(error: StatusError, model: &str, redactor: &Redactor) -> ErrorClass {
    let body = OpenaiErrorBody {
        kind: error.error_type,
        param: error.param,
        code: error.code,
        message: None,
        error: None,
    };
    map_openai_exception(&OpenaiExceptionInput {
        model: model.to_owned(),
        custom_llm_provider: "openai".to_owned(),
        error_str: redactor.redact_internal_details(&error.message),
        status_code: Some(error.status),
        status_code_is_synthesized: false,
        message: None,
        body: Some(body),
    })
}
pub(super) fn upstream(
    response: &UpstreamResponse,
    model: &str,
    redactor: &Redactor,
) -> GenericError {
    let details = StatusError::from_response(response.status, &response.body);
    let mut class = provider(details, model, redactor);
    let headers = header_map(&response.headers);
    if let ErrorClass::RateLimit(limit) = &mut class {
        limit.headers.clone_from(&headers);
    }
    let mut error = GenericError::from(class);
    if let GenericError::Failed(failure) = &mut error {
        failure.response_headers = Some(Box::new(ResponseHeaders(headers.into_iter().collect())));
    }
    error
}
pub(super) fn dispatch(error: DispatchError, model: &str, redactor: &Redactor) -> GenericError {
    match error {
        DispatchError::Embedding {
            source: EmbeddingFailure::Route(EmbeddingError::Provider { response }),
        } => upstream(&response, model, redactor),
        DispatchError::Embedding { source } => {
            let route = source.route(redactor);
            status(Some(route.failure.status), route.message)
        }
        DispatchError::Rejected {
            status,
            error_type,
            param,
            code,
            message,
        } => {
            let failure = StatusError {
                status,
                error_type: Some(error_type),
                param,
                code: Some(code),
                message,
            };
            GenericError::from(provider(failure, model, redactor))
        }
        DispatchError::DeadlineExpired { .. } => status(Some(408), error.to_string()),
        DispatchError::Native { status: code, .. } => status(Some(code), error.to_string()),
        DispatchError::MissingDeployment { .. }
        | DispatchError::Rules { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. }
        | DispatchError::Chat { .. } => status(Some(400), error.to_string()),
    }
}
