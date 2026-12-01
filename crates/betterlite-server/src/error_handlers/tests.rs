#![cfg(test)]

mod otel;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use betterlite_core::api::request_body::{OTLP_TRACE_METHOD, OTLP_TRACE_PATH};
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_availability::projection::SERVICE_UNAVAILABLE_STATUS;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_reporting::bug_report::notice::NOTICE_PREFIX;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;
use tempfile::NamedTempFile;
use tracing::Level;
use tracing::subscriber::with_default;

use super::handlers::{
    http_exception_response, management_problem_response, proxy_exception_response,
    validation_error_response,
};
use super::request::{
    ErrorRequest, HttpException, LocationPart, ProxyFailure, ValidationIssue, failure_facts,
};
use super::unhandled::{UnhandledFailure, proxy_call, unhandled_error_response};
use crate::admin_settings_views::denial::ModelAccessError as _;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::list_api::problem::PROBLEM_CONTENT_TYPE;
use crate::management_envelopes::ProblemDetail;

const CALL_ID_HEADER: &str = "x-litellm-call-id";

fn bug_report_notices(enabled: bool) -> BugReportNotices {
    BugReportNotices {
        enabled,
        snapshot: ProxyConfigSnapshot::default(),
        dockerenv: PathBuf::from("/nonexistent/.dockerenv"),
    }
}

fn request<'request>(
    method: &'request Method,
    path: &'request str,
    headers: &'request HeaderMap,
    notices: &'request BugReportNotices,
) -> ErrorRequest<'request> {
    ErrorRequest {
        method,
        path,
        headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices,
        include_call_id_in_error_body: false,
    }
}

fn proxy_failure(message: &str, code: ExceptionCode) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "proxy_error".to_owned(),
        param: Some("model".to_owned()),
        code,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn denial() -> ModelAccessDeniedProxyException {
    ModelAccessDeniedProxyException::new(
        "denied message".to_owned(),
        "the internal cause".to_owned(),
        "proxy_error".to_owned(),
        None,
        ExceptionCode::Status(403),
    )
}

fn database_error(error_type: ErrorType, message: &str) -> DbError {
    DbError {
        error_type,
        message: message.to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

#[derive(Debug, thiserror::Error)]
#[error("link")]
struct ChainError(#[source] Box<dyn Error + 'static>);

fn wrapped_chain(links: usize, inner: Box<dyn Error + 'static>) -> Box<dyn Error + 'static> {
    let mut current = inner;
    for _ in 0..links {
        current = Box::new(ChainError(current));
    }
    current
}

fn otlp_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
}

async fn response_parts(response: Response) -> (StatusCode, HeaderMap, String) {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("the response body");
    (
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec()).expect("a utf-8 body"),
    )
}

fn header_value<'headers>(headers: &'headers HeaderMap, name: &str) -> Option<&'headers str> {
    let value = headers.get(name)?;
    value.to_str().ok()
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct ErrorEnvelopeView {
    error: ErrorBodyView,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct ErrorBodyView {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
    litellm_call_id: Option<String>,
}

fn error_envelope(body: &str) -> ErrorEnvelopeView {
    serde_json::from_str(body).expect("the error envelope")
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct DetailText {
    detail: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct DetailJson {
    detail: DecisionJson,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct ValidationView {
    detail: Vec<ValidationIssue>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct ProblemView {
    #[serde(rename = "type")]
    problem_type: String,
    title: String,
    status: u16,
    detail: String,
    allowed: Option<Vec<String>>,
}

fn problem_view(body: &str) -> ProblemView {
    serde_json::from_str(body).expect("the problem document")
}

fn conflict_problem() -> ProblemDetail {
    ProblemDetail {
        r#type: "urn:litellm:error:conflict".to_owned(),
        title: "Conflict".to_owned(),
        status: 409,
        detail: "the row already exists".to_owned(),
        allowed: Some(vec!["GET".to_owned()]),
    }
}

fn validation_errors() -> Vec<ValidationIssue> {
    vec![
        ValidationIssue {
            error_type: "missing".to_owned(),
            loc: vec![
                LocationPart::Field("body".to_owned()),
                LocationPart::Field("model".to_owned()),
            ],
            msg: "Field required".to_owned(),
        },
        ValidationIssue {
            error_type: "int_parsing".to_owned(),
            loc: vec![
                LocationPart::Field("body".to_owned()),
                LocationPart::Index(0),
            ],
            msg: "Invalid input".to_owned(),
        },
    ]
}

#[tokio::test]
async fn proxy_exception_response_uses_the_code_as_status() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = proxy_failure("model down", ExceptionCode::Status(400));

    let response = proxy_exception_response(
        request(&method, "/v1/chat/completions", &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let view = error_envelope(&body);
    assert_eq!(
        view,
        ErrorEnvelopeView {
            error: ErrorBodyView {
                message: "model down".to_owned(),
                error_type: "proxy_error".to_owned(),
                param: Some("model".to_owned()),
                code: "400".to_owned(),
                litellm_call_id: None,
            },
        }
    );
}

#[tokio::test]
async fn proxy_exception_response_answers_500_for_a_non_numeric_code() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = proxy_failure("model down", ExceptionCode::Text("oops".to_owned()));

    let response = proxy_exception_response(
        request(&method, "/v1/models", &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_envelope(&body).error.code, "oops");
}

#[tokio::test]
async fn proxy_exception_response_answers_500_for_an_absent_code() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = proxy_failure("model down", ExceptionCode::Absent);

    let response = proxy_exception_response(
        request(&method, "/v1/models", &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_envelope(&body).error.code, "None");
}

#[tokio::test]
async fn proxy_exception_response_answers_a_model_denial() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let denied = denial();

    let response = proxy_exception_response(
        request(&method, "/v1/chat/completions", &headers, &notices),
        ProxyFailure::ModelDenied(&denied),
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let view = error_envelope(&body);
    assert_eq!(view.error.message, "denied message");
    assert_eq!(view.error.error_type, "proxy_error");
    assert_eq!(view.error.code, "403");
}

#[tokio::test]
async fn proxy_exception_response_stamps_the_call_id_when_asked() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let mut failure = proxy_failure("model down", ExceptionCode::Status(503));
    failure
        .headers
        .insert(CALL_ID_HEADER.to_owned(), "call-1".to_owned());
    let mut request_value = request(&method, "/v1/models", &headers, &notices);
    request_value.include_call_id_in_error_body = true;

    let response = proxy_exception_response(request_value, ProxyFailure::Exception(&failure));

    let (status, response_headers, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        error_envelope(&body).error.litellm_call_id.as_deref(),
        Some("call-1")
    );
    assert_eq!(
        header_value(&response_headers, CALL_ID_HEADER),
        Some("call-1")
    );
}

#[tokio::test]
async fn proxy_exception_response_skips_headers_it_cannot_forward() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let mut failure = proxy_failure("model down", ExceptionCode::Status(500));
    failure.headers = BTreeMap::from([
        ("x-extra".to_owned(), "yes".to_owned()),
        ("bad name".to_owned(), "no".to_owned()),
        ("x-bad".to_owned(), "bad\nvalue".to_owned()),
    ]);

    let response = proxy_exception_response(
        request(&method, "/v1/models", &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (_, response_headers, _) = response_parts(response).await;
    assert_eq!(header_value(&response_headers, "x-extra"), Some("yes"));
    assert!(response_headers.get("bad name").is_none());
    assert!(response_headers.get("x-bad").is_none());
}

#[tokio::test]
async fn proxy_exception_response_omits_the_call_id_when_disabled() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let mut failure = proxy_failure("model down", ExceptionCode::Status(500));
    failure
        .headers
        .insert(CALL_ID_HEADER.to_owned(), "call-1".to_owned());

    let response = proxy_exception_response(
        request(&method, "/v1/models", &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (_, response_headers, body) = response_parts(response).await;
    assert_eq!(error_envelope(&body).error.litellm_call_id, None);
    assert_eq!(
        header_value(&response_headers, CALL_ID_HEADER),
        Some("call-1"),
        "the exception headers are forwarded either way"
    );
}

#[tokio::test]
async fn proxy_exception_response_answers_the_otlp_request() {
    let notices = bug_report_notices(false);
    let method = Method::from_bytes(OTLP_TRACE_METHOD.as_bytes()).expect("the otlp method");
    let headers = otlp_headers();
    let failure = proxy_failure("model down", ExceptionCode::Status(429));

    let response = proxy_exception_response(
        request(&method, OTLP_TRACE_PATH, &headers, &notices),
        ProxyFailure::Exception(&failure),
    );

    let (status, response_headers, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        header_value(&response_headers, header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
}

#[test]
fn proxy_failure_names_the_class_and_reaches_the_denial() {
    let failure = proxy_failure("model down", ExceptionCode::Status(400));
    let denied = denial();

    assert_eq!(
        ProxyFailure::Exception(&failure).class_name(),
        "ProxyException"
    );
    assert_eq!(
        ProxyFailure::ModelDenied(&denied).class_name(),
        "ModelAccessDeniedProxyException"
    );
    assert!(
        ProxyFailure::Exception(&failure)
            .model_access_denial()
            .is_none()
    );
    assert!(
        ProxyFailure::ModelDenied(&denied)
            .model_access_denial()
            .is_some()
    );
    assert_eq!(
        ProxyFailure::ModelDenied(&denied).exception().message,
        "denied message"
    );
    assert_eq!(ProxyFailure::ModelDenied(&denied).exception().code, "403");
}

#[test]
fn failure_facts_keep_the_class_message_and_status() {
    let facts = failure_facts("HTTPException", "gone".to_owned(), Some(404));

    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.message.as_deref(), Some("gone"));
    assert_eq!(facts.status_code, Some(404));
    assert_eq!(facts.response_status_code, Some(404));
    assert!(facts.class.is_none());
    assert!(facts.code.is_none());
    assert!(facts.headers.is_none());
    let empty = failure_facts("RuntimeError", "boom".to_owned(), None);
    assert!(empty.status_code.is_none());
    assert!(empty.response_status_code.is_none());
}

#[tokio::test]
async fn http_exception_response_answers_the_starlette_detail() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let mut headers = HeaderMap::new();
    headers.insert(header::ALLOW, HeaderValue::from_static("GET, POST"));
    let exception = HttpException {
        status: StatusCode::METHOD_NOT_ALLOWED,
        detail: DecisionJson::Text("Method Not Allowed".to_owned()),
        headers,
    };

    let response = http_exception_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &exception,
    );

    let (status, response_headers, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header_value(&response_headers, header::ALLOW.as_str()),
        Some("GET, POST")
    );
    assert_eq!(
        serde_json::from_str::<DetailText>(&body).expect("the detail body"),
        DetailText {
            detail: "Method Not Allowed".to_owned()
        }
    );
}

#[tokio::test]
async fn http_exception_response_keeps_a_json_detail() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let detail = DecisionJson::Object(IndexMap::from([(
        "reason".to_owned(),
        DecisionJson::Text("why".to_owned()),
    )]));
    let exception = HttpException {
        status: StatusCode::NOT_FOUND,
        detail,
        headers: HeaderMap::new(),
    };

    let response = http_exception_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &exception,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let parsed = serde_json::from_str::<DetailJson>(&body).expect("the detail body");
    let DecisionJson::Object(fields) = parsed.detail else {
        panic!("the object detail is not an object")
    };
    assert_eq!(
        fields.get("reason"),
        Some(&DecisionJson::Text("why".to_owned()))
    );
}

#[rstest]
#[case::no_content(StatusCode::NO_CONTENT)]
#[case::reset_content(StatusCode::RESET_CONTENT)]
#[case::not_modified(StatusCode::NOT_MODIFIED)]
#[tokio::test]
async fn http_exception_response_writes_no_body_for_204_205_and_304(#[case] status: StatusCode) {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let exception = HttpException {
        status,
        detail: DecisionJson::Text("hidden".to_owned()),
        headers: HeaderMap::new(),
    };
    let response = http_exception_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &exception,
    );
    let (returned, _, body) = response_parts(response).await;

    assert_eq!(returned, status);
    assert!(body.is_empty(), "status {status} carries no body");
}

#[tokio::test]
async fn http_exception_response_writes_no_body_below_200_and_one_at_200() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let early = HttpException {
        status: StatusCode::from_u16(199).expect("the status"),
        detail: DecisionJson::Text("hidden".to_owned()),
        headers: HeaderMap::new(),
    };
    let ok = HttpException {
        status: StatusCode::OK,
        detail: DecisionJson::Text("shown".to_owned()),
        headers: HeaderMap::new(),
    };

    let early_response = http_exception_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &early,
    );
    let ok_response = http_exception_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &ok,
    );

    let (_, _, early_body) = response_parts(early_response).await;
    let (_, _, ok_body) = response_parts(ok_response).await;
    assert!(early_body.is_empty());
    assert_eq!(
        serde_json::from_str::<DetailText>(&ok_body)
            .expect("the detail body")
            .detail,
        "shown"
    );
}

#[tokio::test]
async fn management_problem_response_answers_problem_json() {
    let notices = bug_report_notices(false);
    let method = Method::GET;
    let problem = conflict_problem();

    let response = management_problem_response(
        request(
            &method,
            "/management/v1/models",
            &HeaderMap::new(),
            &notices,
        ),
        &problem,
    );

    let (status, response_headers, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        header_value(&response_headers, header::CONTENT_TYPE.as_str()),
        Some(PROBLEM_CONTENT_TYPE)
    );
    assert_eq!(
        problem_view(&body),
        ProblemView {
            problem_type: "urn:litellm:error:conflict".to_owned(),
            title: "Conflict".to_owned(),
            status: 409,
            detail: "the row already exists".to_owned(),
            allowed: Some(vec!["GET".to_owned()]),
        }
    );
}

#[tokio::test]
async fn validation_error_response_answers_422_detail_outside_management() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let errors = validation_errors();

    let response = validation_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &errors,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_str::<ValidationView>(&body).expect("the validation body"),
        ValidationView { detail: errors }
    );
}

#[tokio::test]
async fn validation_error_response_answers_the_body_problem_under_management() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let errors = validation_errors();

    let response = validation_error_response(
        request(
            &method,
            "/management/v1/models",
            &HeaderMap::new(),
            &notices,
        ),
        &errors,
    );

    let (status, response_headers, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        header_value(&response_headers, header::CONTENT_TYPE.as_str()),
        Some(PROBLEM_CONTENT_TYPE)
    );
    assert_eq!(
        problem_view(&body),
        ProblemView {
            problem_type: "urn:litellm:error:invalid-request-body".to_owned(),
            title: "Invalid request body".to_owned(),
            status: 422,
            detail: "model: Field required; 0: Invalid input".to_owned(),
            allowed: None,
        }
    );
}

#[tokio::test]
async fn validation_error_response_answers_the_query_problem_under_management() {
    let notices = bug_report_notices(false);
    let method = Method::GET;
    let errors = [ValidationIssue {
        error_type: "int_parsing".to_owned(),
        loc: vec![
            LocationPart::Field("query".to_owned()),
            LocationPart::Field("page".to_owned()),
        ],
        msg: "Invalid input".to_owned(),
    }];

    let response = validation_error_response(
        request(
            &method,
            "/management/v1/models",
            &HeaderMap::new(),
            &notices,
        ),
        &errors,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_view(&body),
        ProblemView {
            problem_type: "urn:litellm:error:invalid-query-parameter".to_owned(),
            title: "Invalid query parameter".to_owned(),
            status: 400,
            detail: "page: Invalid input".to_owned(),
            allowed: None,
        }
    );
}

#[tokio::test]
async fn validation_error_response_answers_the_otlp_request() {
    let notices = bug_report_notices(false);
    let method = Method::from_bytes(OTLP_TRACE_METHOD.as_bytes()).expect("the otlp method");
    let headers = otlp_headers();
    let errors = validation_errors();

    let response = validation_error_response(
        request(&method, OTLP_TRACE_PATH, &headers, &notices),
        &errors,
    );

    let (status, response_headers, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        header_value(&response_headers, header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
}

#[tokio::test]
async fn unhandled_error_response_answers_a_transient_outage_as_503() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::Connect, "connection refused");
    let failure = UnhandledFailure {
        exception_type: "DBAPIError",
        message: "wrapped",
        cause: Some(&database),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status.as_u16(), SERVICE_UNAVAILABLE_STATUS);
    let view = error_envelope(&body);
    assert_eq!(view.error.error_type, "no_db_connection");
    assert_eq!(view.error.param.as_deref(), Some("None"));
    assert_eq!(view.error.code, "503");
    assert_eq!(view.error.message, TRANSIENT_MESSAGE);
}

#[tokio::test]
async fn unhandled_error_response_answers_a_permanent_fault_as_503() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::Prisma, "engine binary missing");
    let failure = UnhandledFailure {
        exception_type: "DBAPIError",
        message: "wrapped",
        cause: Some(&database),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status.as_u16(), SERVICE_UNAVAILABLE_STATUS);
    let message = error_envelope(&body).error.message;
    assert_ne!(message, TRANSIENT_MESSAGE);
    assert!(message.contains("Prisma"));
    assert!(message.contains("will not clear by retrying"));
}

#[tokio::test]
async fn unhandled_error_response_keeps_a_data_error_at_500() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::RecordNotFound, "no row");
    let failure = UnhandledFailure {
        exception_type: "DBAPIError",
        message: "wrapped",
        cause: Some(&database),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn unhandled_error_response_follows_an_io_error_to_503() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let io_error = io::Error::new(io::ErrorKind::ConnectionRefused, "refused");
    let failure = UnhandledFailure {
        exception_type: "OSError",
        message: "wrapped",
        cause: Some(&io_error),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status.as_u16(), SERVICE_UNAVAILABLE_STATUS);
    assert_eq!(error_envelope(&body).error.message, TRANSIENT_MESSAGE);
}

#[tokio::test]
async fn unhandled_error_response_follows_a_wrapped_database_error() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::Connect, "connection refused");
    let wrapped = wrapped_chain(1, Box::new(database));
    let failure = UnhandledFailure {
        exception_type: "RuntimeError",
        message: "wrapped",
        cause: Some(wrapped.as_ref()),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, body) = response_parts(response).await;
    assert_eq!(status.as_u16(), SERVICE_UNAVAILABLE_STATUS);
    assert_eq!(error_envelope(&body).error.message, TRANSIENT_MESSAGE);
}

#[tokio::test]
async fn unhandled_error_response_walks_nineteen_links() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::Connect, "connection refused");
    let wrapped = wrapped_chain(19, Box::new(database));
    let failure = UnhandledFailure {
        exception_type: "RuntimeError",
        message: "wrapped",
        cause: Some(wrapped.as_ref()),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, _) = response_parts(response).await;
    assert_eq!(status.as_u16(), SERVICE_UNAVAILABLE_STATUS);
}

#[tokio::test]
async fn unhandled_error_response_stops_after_twenty_links() {
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let database = database_error(ErrorType::Connect, "connection refused");
    let wrapped = wrapped_chain(20, Box::new(database));
    let failure = UnhandledFailure {
        exception_type: "RuntimeError",
        message: "wrapped",
        cause: Some(wrapped.as_ref()),
    };

    let response = unhandled_error_response(
        request(&method, "/v1/models", &HeaderMap::new(), &notices),
        &failure,
    );

    let (status, _, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn unhandled_error_response_answers_the_otlp_request() {
    let notices = bug_report_notices(false);
    let method = Method::from_bytes(OTLP_TRACE_METHOD.as_bytes()).expect("the otlp method");
    let headers = otlp_headers();
    let failure = UnhandledFailure {
        exception_type: "RuntimeError",
        message: "boom",
        cause: None,
    };

    let response = unhandled_error_response(
        request(&method, OTLP_TRACE_PATH, &headers, &notices),
        &failure,
    );

    let (status, response_headers, _) = response_parts(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        header_value(&response_headers, header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
}

#[test]
fn unhandled_error_response_logs_the_stripped_exception_type() {
    let log = NamedTempFile::new().expect("the log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .with_writer(Arc::new(log.reopen().expect("the log handle")))
        .finish();
    let notices = bug_report_notices(false);
    let reporting = bug_report_notices(true);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let failure = UnhandledFailure {
        exception_type: "RuntimeError\nsecond line",
        message: "boom",
        cause: None,
    };

    let (plain, reported) = with_default(subscriber, || {
        (
            unhandled_error_response(request(&method, "/v1/models", &headers, &notices), &failure),
            unhandled_error_response(
                request(&method, "/v1/models", &headers, &reporting),
                &failure,
            ),
        )
    });

    assert_eq!(plain.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reported.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = fs::read_to_string(log.path()).expect("the log text");
    assert!(
        text.contains("Unhandled exception in request: RuntimeErrorsecond line"),
        "the log text: {text}"
    );
    assert!(text.contains(NOTICE_PREFIX), "the log text: {text}");
}

#[test]
fn unhandled_error_response_logs_the_outage_warning() {
    let log = NamedTempFile::new().expect("the log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .with_writer(Arc::new(log.reopen().expect("the log handle")))
        .finish();
    let notices = bug_report_notices(false);
    let method = Method::POST;
    let headers = HeaderMap::new();
    let database = database_error(ErrorType::Connect, "connection refused");
    let outage = UnhandledFailure {
        exception_type: "DBAPIError",
        message: "wrapped",
        cause: Some(&database),
    };

    let response = with_default(subscriber, || {
        unhandled_error_response(request(&method, "/v1/models", &headers, &notices), &outage)
    });

    assert_eq!(response.status().as_u16(), SERVICE_UNAVAILABLE_STATUS);
    let text = fs::read_to_string(log.path()).expect("the log text");
    assert!(
        text.contains("Database unavailable during request: DBAPIError"),
        "the log text: {text}"
    );
}

#[test]
fn proxy_call_keeps_a_known_route_and_drops_an_unknown_one() {
    assert_eq!(
        proxy_call("/v1/chat/completions").call_type.as_deref(),
        Some("/v1/chat/completions")
    );
    assert!(proxy_call("/not-a-route").call_type.is_none());
    assert!(
        proxy_call("v1/chat/completions").call_type.is_none(),
        "a route must start with a slash"
    );
}
