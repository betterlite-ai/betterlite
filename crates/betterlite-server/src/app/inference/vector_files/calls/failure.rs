use betterlite_core::api::vector_file_create::error::{self as create_error, FileCallError};
use betterlite_core::api::vector_file_http_create_list::error::FileTransportError;
use betterlite_core::api::vector_file_http_read::error::ReadError;
use betterlite_core::api::vector_file_http_write::error::FileWriteError;
use betterlite_core::api::vector_file_read::error::{VectorFileReadError, exception_class};
use betterlite_core::api::vector_file_write::error::{
    VectorFileWriteError, VectorFileWriteFailure,
};
use betterlite_core::api::vector_store_http_write::error::BaseLlmException;
use betterlite_core::api::vector_store_search::error::SdkFailure;
use betterlite_error::dispatch::RawExceptionBody;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::message::set_class_message;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_call_contract::error::GenericError;

use crate::app::inference::router_routing::failure::wire_text;

#[must_use]
pub fn provider_message(text: &str) -> String {
    let body = serde_json::from_str::<RawExceptionBody>(text).unwrap_or_default();
    body.error
        .and_then(|detail| detail.message)
        .or(body.message)
        .unwrap_or_else(|| text.to_owned())
}

fn provider(mut class: ErrorClass, error: &BaseLlmException, redactor: &Redactor) -> GenericError {
    set_class_message(
        &mut class,
        redactor.redact_string(&provider_message(&error.message)),
    );
    let headers = error.headers.iter().filter_map(|(name, value)| {
        if let Json::Text(text) = value {
            Some((name.clone(), text.clone()))
        } else {
            None
        }
    });
    GenericError::from(class).with_response_headers(headers.collect())
}

pub(super) fn create(
    error: SdkFailure,
    original: Option<&BaseLlmException>,
    redactor: &Redactor,
) -> GenericError {
    if let Some(response) = original {
        let source = FileCallError::Service(FileTransportError::Provider(response.clone()));
        let (class, _) = create_error::exception_class(&source, "openai", redactor);
        return provider(class, response, redactor);
    }
    let context = ErrorContext {
        message: redactor.redact_string(&error.message),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: wire_text(error.kind),
        body_param: wire_text(error.param),
        body_code: wire_text(error.code),
    };
    GenericError::from(ErrorClass::Api(Box::new(ApiDetails {
        status: error.status,
        context,
    })))
}

pub(super) fn read(error: &VectorFileReadError, redactor: &Redactor) -> GenericError {
    let (mut class, message) = exception_class(error, redactor);
    if let VectorFileReadError::Read {
        source: ReadError::Provider(original),
        ..
    } = error
    {
        return provider(class, original, redactor);
    }
    set_class_message(&mut class, redactor.redact_string(&message));
    GenericError::from(class)
}

pub(super) fn write(error: VectorFileWriteFailure, redactor: &Redactor) -> GenericError {
    if let VectorFileWriteError::Write(FileWriteError::Provider(original)) = &error.error {
        return provider(error.class, original, redactor);
    }
    GenericError::from(error.class)
}
