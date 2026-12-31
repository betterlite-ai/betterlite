use betterlite_core::api::vector_file_http_read::error::ReadError;
use betterlite_core::api::vector_file_http_write::error::FileWriteError;
use betterlite_core::api::vector_file_read::error::{VectorFileReadError, failure as read_failure};
use betterlite_core::api::vector_file_write::error::{
    VectorFileWriteError, VectorFileWriteFailure,
};
use betterlite_core::api::vector_store_http_write::error::BaseLlmException;
use betterlite_core::api::vector_store_search::error::SdkFailure;
use betterlite_error::dispatch::RawExceptionBody;
use betterlite_error::envelope::WireField;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_call_contract::error::GenericError;

use crate::app::inference::router_routing::failure::wire_text;

// The OpenAI transports carry the response text, which can be a nested error, a flat error or plain text.
fn provider(error: &BaseLlmException, redactor: &Redactor) -> GenericError {
    let body = serde_json::from_str::<RawExceptionBody>(&error.message).unwrap_or_default();
    let (message, kind, param, code) = match body.error {
        Some(inner) => (inner.message, inner.kind, inner.param, inner.code),
        None => (body.message, body.kind, body.param, body.code),
    };
    let context = ErrorContext {
        message: redactor.redact_string(message.as_deref().unwrap_or(&error.message)),
        model: None,
        provider: Some("openai".to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: kind,
        body_param: param,
        body_code: code,
    };
    let headers = error.headers.iter().filter_map(|(name, value)| {
        if let Json::Text(text) = value {
            Some((name.clone(), text.clone()))
        } else {
            None
        }
    });
    let details = ApiDetails {
        context,
        status: error.status_code,
    };
    GenericError::from(ErrorClass::Api(Box::new(details))).with_response_headers(headers.collect())
}

pub(super) fn create(
    error: SdkFailure,
    original: Option<&BaseLlmException>,
    redactor: &Redactor,
) -> GenericError {
    if let Some(response) = original {
        return provider(response, redactor);
    }
    sdk_error(
        error.status,
        redactor.redact_string(&error.message),
        error.kind,
        error.param,
        error.code,
    )
}

pub(super) fn read(error: &VectorFileReadError, redactor: &Redactor) -> GenericError {
    if let VectorFileReadError::Read {
        source: ReadError::Provider(original),
        ..
    } = error
    {
        return provider(original, redactor);
    }
    let sdk = read_failure(error, redactor);
    sdk_error(
        sdk.status,
        redactor.redact_string(&sdk.message),
        sdk.kind,
        sdk.param,
        sdk.code,
    )
}

fn sdk_error(
    status: u16,
    message: String,
    kind: WireField,
    param: WireField,
    code: WireField,
) -> GenericError {
    let context = ErrorContext {
        message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: wire_text(kind),
        body_param: wire_text(param),
        body_code: wire_text(code),
    };
    GenericError::from(ErrorClass::Api(Box::new(ApiDetails { status, context })))
}

pub(super) fn write(error: VectorFileWriteFailure, redactor: &Redactor) -> GenericError {
    if let VectorFileWriteError::Write(FileWriteError::Provider(original)) = &error.error {
        return provider(original, redactor);
    }
    GenericError::from(error.class)
}
