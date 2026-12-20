use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_core::api::request_body::{OTLP_TRACE_METHOD, OTLP_TRACE_PATH};
use betterlite_error::normalize::Normalizer;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::span_error::ErrorInformationConfig;
use betterlite_models::decisions::Json as DecisionJson;
use opentelemetry::Value;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use opentelemetry_sdk::trace::{
    InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor, SpanData,
};
use serde::Deserialize;

use super::super::handlers::{
    http_exception_response, management_problem_response, proxy_exception_response,
    validation_error_response,
};
use super::super::request::{HttpException, ProxyFailure};
use super::super::unhandled::{UnhandledFailure, unhandled_error_response};
use super::{
    bug_report_notices, conflict_problem, otlp_headers, proxy_failure, request, response_parts,
    validation_errors,
};
use crate::request_error_span::ServerSpanLogger;

struct SpanRig {
    exporter: InMemorySpanExporter,
    provider: SdkTracerProvider,
}

impl SpanRig {
    fn new() -> Self {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
            .build();
        Self { exporter, provider }
    }

    fn span(&self) -> LiveSpan {
        LiveSpan::from(self.provider.tracer("litellm").start("server-span"))
    }

    fn finished(&self) -> Vec<SpanData> {
        self.exporter
            .get_finished_spans()
            .expect("the finished spans")
    }
}

fn span_data(rig: &SpanRig) -> SpanData {
    let mut spans = rig.finished();
    assert_eq!(spans.len(), 1, "the handler ends one span");
    spans.remove(0)
}

fn legacy_logger() -> ServerSpanLogger {
    ServerSpanLogger::Legacy(Box::new(ErrorInformationConfig {
        normalizer: Normalizer::new().expect("the normalizer"),
        redactor: None,
        log_client_error_tracebacks: false,
    }))
}

fn attribute<'span>(span: &'span SpanData, name: &str) -> Option<&'span Value> {
    span.attributes
        .iter()
        .find(|pair| pair.key.as_str() == name)
        .map(|pair| &pair.value)
}

fn attribute_text(span: &SpanData, name: &str) -> String {
    let value = attribute(span, name).unwrap_or_else(|| panic!("attribute {name} is missing"));
    let Value::String(text) = value else {
        panic!("attribute {name} is not text: {value:?}");
    };
    text.as_str().to_owned()
}

fn status_attribute(span: &SpanData) -> u16 {
    let value = attribute(span, "http.response.status_code")
        .unwrap_or_else(|| panic!("the status attribute is missing"));
    let Value::I64(number) = value else {
        panic!("the status attribute is not an integer: {value:?}");
    };
    u16::try_from(*number).expect("a status code")
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct InternalView {
    error: InternalErrorView,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct InternalErrorView {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
}

#[tokio::test]
async fn proxy_exception_response_closes_the_span_with_the_exception_facts() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = proxy_failure("model down", ExceptionCode::Status(400));
    let mut request_value = request(&method, "/v1/models", &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = proxy_exception_response(request_value, ProxyFailure::Exception(&failure));

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 400);
    assert_eq!(attribute_text(&data, "error.type"), "ProxyException");
}

#[tokio::test]
async fn http_exception_response_closes_the_span_for_the_otlp_answer() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::from_bytes(OTLP_TRACE_METHOD.as_bytes()).expect("the otlp method");
    let headers = otlp_headers();
    let exception = HttpException {
        status: StatusCode::NOT_FOUND,
        detail: DecisionJson::Text("missing".to_owned()),
        headers: HeaderMap::new(),
    };
    let mut request_value = request(&method, OTLP_TRACE_PATH, &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = http_exception_response(request_value, &exception);

    let (status, _, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 404);
    assert_eq!(attribute_text(&data, "error.type"), "HTTPException");
    assert_eq!(attribute_text(&data, "error.message"), "missing");
}

#[tokio::test]
async fn http_exception_response_leaves_the_span_open_off_the_otlp_path() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let exception = HttpException {
        status: StatusCode::NOT_FOUND,
        detail: DecisionJson::Null,
        headers: HeaderMap::new(),
    };
    // a second live handle, so the request view's drop does not end the span; only close_error_span ends it
    let live = rig.span();
    let mut request_value = request(&method, "/v1/models", &headers, &notices);
    request_value.span = Some(live.clone());
    request_value.span_logger = Some(&logger);

    let response = http_exception_response(request_value, &exception);

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(
        live.lock().is_recording(),
        "the handler leaves the span open off the otlp path"
    );
    assert!(
        rig.finished().is_empty(),
        "only the otlp branch closes the span"
    );
}

#[tokio::test]
async fn management_problem_response_closes_the_span_with_the_problem_status() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::GET;
    let headers = HeaderMap::new();
    let problem = conflict_problem();
    let mut request_value = request(&method, "/management/v1/models", &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = management_problem_response(request_value, &problem);

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 409);
    assert_eq!(attribute_text(&data, "error.type"), "ManagementProblem");
    assert_eq!(
        attribute_text(&data, "error.message"),
        "the row already exists"
    );
}

#[tokio::test]
async fn validation_error_response_closes_the_span_with_the_joined_message() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let errors = validation_errors();
    let mut request_value = request(&method, "/v1/models", &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = validation_error_response(request_value, &errors);

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 422);
    assert_eq!(
        attribute_text(&data, "error.type"),
        "RequestValidationError"
    );
    assert_eq!(
        attribute_text(&data, "error.message"),
        "Field required; Invalid input"
    );
}

#[tokio::test]
async fn unhandled_error_response_answers_the_500_envelope() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(true);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = UnhandledFailure {
        exception_type: "RuntimeError",
        message: "boom",
        cause: None,
    };
    let mut request_value = request(&method, "/v1/chat/completions", &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = unhandled_error_response(request_value, &failure);

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        serde_json::from_str::<InternalView>(&body).expect("the internal body"),
        InternalView {
            error: InternalErrorView {
                message: "Internal server error".to_owned(),
                error_type: "internal_server_error".to_owned(),
            }
        }
    );
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 500);
    assert_eq!(attribute_text(&data, "error.type"), "RuntimeError");
}

#[tokio::test]
async fn validation_error_response_closes_the_span_with_the_problem_status() {
    let rig = SpanRig::new();
    let logger = legacy_logger();
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let errors = validation_errors();
    let mut request_value = request(&method, "/management/v1/models", &headers, &notices);
    request_value.span = Some(rig.span());
    request_value.span_logger = Some(&logger);

    let response = validation_error_response(request_value, &errors);

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let data = span_data(&rig);
    assert_eq!(status_attribute(&data), 422);
    assert_eq!(
        attribute_text(&data, "error.type"),
        "RequestValidationError"
    );
    assert_eq!(
        attribute_text(&data, "error.message"),
        "Field required; Invalid input"
    );
}
