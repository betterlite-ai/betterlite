use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_openai::openai_base_config::Object;

use super::{Call, VERSION};
use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::ocr_request::error::OcrRequestError;
use crate::custom_headers::input::CustomHeadersError;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};

#[derive(Debug, thiserror::Error)]
pub(super) enum RouteError {
    #[error(transparent)]
    Parse(#[from] OcrRequestError),
    #[error("could not convert the OCR payload")]
    Payload(#[from] serde_json::Error),
    #[error(transparent)]
    Headers(#[from] CustomHeadersError),
    #[error(transparent)]
    Dispatch(#[from] OcrError),
}

impl From<RouteError> for LlmApiFailure {
    fn from(error: RouteError) -> Self {
        if let RouteError::Parse(OcrRequestError::InvalidRequestFormat(_)) = &error {
            let mut detail = Object::new();
            detail.insert("error".to_owned(), JsonValue::String(error.to_string()));
            return Self::from((400, JsonValue::Object(detail)));
        }
        let mut failure = PlainFailure::from(Raised {
            status: None,
            message: error.to_string(),
        });
        if let RouteError::Dispatch(source) = error {
            failure.status = source.http_status_code();
            if let OcrError::Provider { headers, .. } = source {
                failure.response_headers = headers.into_iter().collect();
            }
        }
        Self::Other(Box::new(failure))
    }
}

pub(super) async fn failed(request: Call<'_>, error: LlmApiFailure) -> Response {
    let sections = &request.server.config.sections;
    let notices = &request.server.proxy_diagnostics.notices;
    let call = FailureCall {
        key: request.key,
        data: request.data,
        call_id: request.id.as_deref(),
        model_id: None,
        version: Some(VERSION),
        redactor: &request.server.executor.redactor,
        notices,
        timing: sections.detailed_timing,
        logging: None,
    };
    let answer = handle_llm_api_exception(error, call, &request.server.shared.proxy_logging).await;
    match answer {
        LlmApiAnswer::Status(status) => status.into_response(),
        LlmApiAnswer::Proxy(exception) => proxy_exception_response(
            ErrorRequest {
                method: &request.parts.method,
                path: request.parts.uri.path(),
                headers: &request.parts.headers,
                span: None,
                span_logger: None,
                otel_v2: false,
                notices,
                include_call_id_in_error_body: sections
                    .error_body_call_id
                    .include_call_id_in_error_body,
            },
            ProxyFailure::Exception(&exception),
        ),
    }
}
