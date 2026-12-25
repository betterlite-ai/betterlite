use axum::response::{IntoResponse as _, Response};
use betterlite_ocr::ocr_error::OcrError;
use serde_json::json;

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
            return Self::from((400, json!({"error":error.to_string()})));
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

impl Call<'_> {
    pub(super) async fn failed(self, error: LlmApiFailure) -> Response {
        let sections = &self.server.config.sections;
        let notices = &self.server.proxy_diagnostics.notices;
        let call = FailureCall {
            key: self.key,
            data: self.data,
            call_id: self.call_id.as_deref(),
            model_id: None,
            version: Some(VERSION),
            redactor: &self.server.executor.redactor,
            notices,
            timing: sections.detailed_timing,
        };
        let answer = handle_llm_api_exception(error, call, &self.server.shared.proxy_logging).await;
        match answer {
            LlmApiAnswer::Status(status) => status.into_response(),
            LlmApiAnswer::Proxy(exception) => proxy_exception_response(
                ErrorRequest {
                    method: &self.parts.method,
                    path: self.parts.uri.path(),
                    headers: &self.parts.headers,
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
}
