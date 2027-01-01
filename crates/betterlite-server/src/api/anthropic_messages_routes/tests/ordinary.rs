use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::support::*;
use crate::api::anthropic_messages_routes::errors::FailureKind;
use crate::api::anthropic_messages_routes::errors::OrdinaryFailure;
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::errors::convert::converted;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::pipeline::failures::{RouteRequest, generic_error};
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::first_byte_sse::ProducedResponse;
use crate::sse_error_frames::SseFailure;

fn body_with_model_info() -> JsonMap {
    let mut model_info = JsonMap::new();
    model_info.insert("id".to_owned(), JsonValue::String("model_meta".to_owned()));
    let mut metadata = JsonMap::new();
    metadata.insert("model_info".to_owned(), JsonValue::Object(model_info));
    let mut body = messages_body(None);
    body.insert("litellm_metadata".to_owned(), JsonValue::Object(metadata));
    body
}

fn ordinary_reply(status: Option<u16>, timeout: Option<f64>) -> DispatchReply {
    DispatchReply::Ordinary {
        status,
        message: "boom",
        timeout,
    }
}

#[tokio::test]
async fn ordinary_errors_use_shared_header_projection() {
    let first_harness = harness(ordinary_reply(Some(500), Some(7.0_f64)));
    let answer = send(
        &first_harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&body_with_model_info()),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = answer.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["message"], "boom");
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers["x-litellm-key-spend"], "0.0");
    assert_eq!(answer.headers["x-litellm-response-cost"], "0");
    assert_eq!(answer.headers["x-litellm-model-id"], "model_meta");
    assert_eq!(answer.headers["x-litellm-timeout"], "7.0");
    let events = recorded(&first_harness.events);
    let failure = events
        .iter()
        .position(|event| event == "failure:other")
        .unwrap();
    let log = events
        .iter()
        .position(|event| event.starts_with("log:"))
        .unwrap();
    let close = events
        .iter()
        .position(|event| event.starts_with("close:"))
        .unwrap();
    assert!(failure < log);
    assert!(log < close);
    assert!(events[log].contains(CALL_ID));
    assert!(events[close].ends_with(":500"));
}

#[tokio::test]
async fn ordinary_errors_omit_absent_header_inputs() {
    let harness = harness(ordinary_reply(Some(500), None));
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(answer.headers.get("x-litellm-timeout").is_none());
    assert!(answer.headers.get("x-litellm-model-id").is_none());
}

#[tokio::test]
async fn not_found_errors_use_shared_header_projection() {
    let events = new_events();
    let routing = Arc::new(FakeRouting { recognized: false });
    let harness = harness_with(
        ordinary_reply(Some(500), None),
        FakeHooks::passthrough(Arc::clone(&events)),
        settings(&events),
        Some(routing),
        None,
    );
    let mut request_body = messages_body(None);
    request_body.insert(
        "model".to_owned(),
        JsonValue::String("unknown-model".to_owned()),
    );
    let answer = send(
        &harness.router(),
        request(Method::POST, MESSAGES_PATH, Some(&request_body), true),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let body = answer.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("Invalid model name passed in model=unknown-model"));
    assert_eq!(body["error"]["provider_specific_fields"]["error"], message);
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers["x-litellm-key-spend"], "0.0");
    assert_eq!(answer.headers["x-litellm-response-cost"], "0");
    assert!(answer.headers.get("x-litellm-model-id").is_none());
    assert!(harness.dispatch.calls().is_empty());
}

#[tokio::test]
async fn mock_gate_errors_use_shared_header_projection() {
    let harness = harness(ordinary_reply(Some(500), None));
    let mut request_body = messages_body(None);
    request_body.insert("mock_timeout".to_owned(), JsonValue::from(1_i64));
    let answer = send(
        &harness.router(),
        request(Method::POST, MESSAGES_PATH, Some(&request_body), true),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let body = answer.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message
            .starts_with("Mock testing request params are disabled on this proxy: mock_timeout.")
    );
    assert_eq!(body["error"]["provider_specific_fields"]["error"], message);
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers["x-litellm-response-cost"], "0");
    assert!(harness.dispatch.calls().is_empty());
}

fn proxy_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("retry-after".to_owned(), "2".to_owned()),
        ("x-litellm-call-id".to_owned(), CALL_ID.to_owned()),
    ])
}

fn provider_fields() -> BTreeMap<String, JsonValue> {
    BTreeMap::from([("zone".to_owned(), JsonValue::String("west".to_owned()))])
}

fn proxy_exception(
    code: ExceptionCode,
    headers: BTreeMap<String, String>,
    provider: BTreeMap<String, JsonValue>,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "limited".to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code,
        headers,
        openai_code: None,
        provider_specific_fields: provider,
    })
}

async fn plain_answer(produced: ProducedResponse) -> Answer {
    let ProducedResponse::Plain(response) = produced else {
        panic!("the error answer is not a plain response");
    };
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer {
        status,
        headers,
        body: body.to_vec(),
    }
}

fn proxy_harness(events: &Events, route_settings: MessagesSettings) -> Harness {
    harness_with(
        DispatchReply::Message {
            body: message_body("gpt-4o"),
            hidden: hidden(),
        },
        FakeHooks::passthrough(Arc::clone(events)),
        route_settings,
        None,
        Some("messages-test".to_owned()),
    )
}

#[tokio::test]
async fn proxy_errors_keep_headers_and_optional_details() {
    let events = new_events();
    let harness = proxy_harness(&events, settings(&events));
    let produced = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Proxy(Box::new(proxy_exception(
            ExceptionCode::Status(429),
            proxy_headers(),
            provider_fields(),
        ))),
    )
    .await;
    let answer = plain_answer(produced).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    let body = answer.json();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["message"], "limited");
    assert_eq!(body["error"]["provider_specific_fields"]["zone"], "west");
    assert!(body["error"].get("litellm_call_id").is_none());
    assert_eq!(answer.headers["retry-after"], "2");
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers.get("x-litellm-key-spend"), None);
    let completed = recorded(&harness.events);
    assert_eq!(completed.len(), 3);
    assert_eq!(completed[0], "failure:proxy");
    assert!(completed[1].starts_with("log:false:Some(\"call_fixed\")"));
    assert!(completed[1].ends_with(":limited"));
    assert_eq!(completed[2], "close:429");
}

#[tokio::test]
async fn proxy_errors_add_the_body_call_id_only_on_request() {
    let events = new_events();
    let mut with_body_id = settings(&events);
    with_body_id.include_call_id_in_error_body = true;
    let harness = proxy_harness(&events, with_body_id);
    let produced = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Proxy(Box::new(proxy_exception(
            ExceptionCode::Status(429),
            proxy_headers(),
            provider_fields(),
        ))),
    )
    .await;
    let body = plain_answer(produced).await.json();
    assert_eq!(body["error"]["litellm_call_id"], CALL_ID);
}

#[tokio::test]
async fn proxy_errors_omit_empty_body_call_id() {
    let events = new_events();
    let mut empty_header = proxy_headers();
    empty_header.insert("x-litellm-call-id".to_owned(), String::new());
    let mut route_settings = settings(&events);
    route_settings.include_call_id_in_error_body = true;
    let harness = proxy_harness(&events, route_settings);
    let produced = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Proxy(Box::new(proxy_exception(
            ExceptionCode::Status(429),
            empty_header,
            BTreeMap::new(),
        ))),
    )
    .await;
    let answer = plain_answer(produced).await;
    let body = answer.json();
    assert!(body["error"].get("litellm_call_id").is_none());
    assert!(body["error"].get("provider_specific_fields").is_none());
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
}

#[rstest]
#[case::absent(ExceptionCode::Absent)]
#[case::not_a_status(ExceptionCode::Text("bad".to_owned()))]
#[tokio::test]
async fn proxy_error_codes_that_are_not_statuses_answer_500(#[case] code: ExceptionCode) {
    let events = new_events();
    let harness = proxy_harness(&events, settings(&events));
    let produced = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Proxy(Box::new(proxy_exception(
            code,
            BTreeMap::new(),
            BTreeMap::new(),
        ))),
    )
    .await;
    let answer = plain_answer(produced).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer.json()["error"]["type"], "api_error");

    let numeric_result = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Proxy(Box::new(proxy_exception(
            ExceptionCode::Text("0400".to_owned()),
            BTreeMap::new(),
            BTreeMap::new(),
        ))),
    )
    .await;
    let numeric_answer = plain_answer(numeric_result).await;
    assert_eq!(numeric_answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        numeric_answer.json()["error"]["type"],
        "invalid_request_error"
    );
}

#[rstest]
#[case::http(DuringReply::Http { status: 429, detail: JsonValue::String("limited".to_owned()) }, 429_u16, "rate_limit_error", "failure:http")]
#[case::ordinary(DuringReply::Other("hook failed".to_owned()), 500_u16, "api_error", "failure:other")]
#[tokio::test]
async fn during_hook_failures_use_error_pipeline(
    #[case] reply: DuringReply,
    #[case] status: u16,
    #[case] error_type: &str,
    #[case] failure_event: &str,
) {
    let events = new_events();
    let fixture = harness_with(
        ordinary_reply(Some(503), None),
        FakeHooks::new(Arc::clone(&events), reply),
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let answer = send(
        &fixture.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status.as_u16(), status);
    assert_eq!(answer.json()["error"]["type"], error_type);
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(fixture.hooks.failures()[0]["litellm_call_id"], CALL_ID);
    let completed = recorded(&events);
    assert!(completed.iter().any(|event| event == failure_event));
    assert!(!completed.contains(&"status:success".to_owned()));
}

#[rstest]
#[case::carried(
    429_u16,
    Some("custom_error"),
    Some("team-1"),
    "custom_error",
    Some("team-1")
)]
#[case::stringified_none(400_u16, Some("None"), Some("None"), "invalid_request_error", None)]
#[case::unauthorized(401_u16, None, None, "authentication_error", None)]
#[case::forbidden(403_u16, None, None, "permission_error", None)]
#[case::rate_limited(429_u16, None, None, "rate_limit_error", None)]
#[case::client_error(400_u16, None, None, "invalid_request_error", None)]
#[case::server_error(500_u16, None, None, "internal_server_error", None)]
#[case::above_server_error(503_u16, None, None, "internal_server_error", None)]
fn ordinary_failures_convert_with_openai_error_fields(
    #[case] status: u16,
    #[case] error_type: Option<&str>,
    #[case] param: Option<&str>,
    #[case] expected_type: &str,
    #[case] expected_param: Option<&str>,
) {
    let events = new_events();
    let data = messages_body(None);
    let kind = FailureKind::Ordinary(Box::new(OrdinaryFailure {
        status,
        message: "failed".to_owned(),
        error_type: error_type.map(str::to_owned),
        param: param.map(str::to_owned),
        timeout: None,
    }));
    let (exception, class_name) =
        converted(kind, key().headers, None, &data, &settings(&events)).unwrap();
    assert_eq!(class_name, "Exception");
    assert_eq!(exception.error_type, expected_type);
    assert_eq!(exception.param.as_deref(), expected_param);
}

// open_sse_before_first_byte's produce future is infallible, so this wrapper has no route path to it
#[tokio::test]
async fn sse_wrap_failure_answers_the_payload_at_its_status() {
    let failure = SseFailure {
        status_code: Some(429),
        code: None,
        error_type: None,
        param: None,
        detail: Some(Box::new(JsonValue::String("limited".to_owned()))),
        provider_specific_fields: None,
    };
    let response = sse_wrap_failure(&failure);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["message"], "limited");
    assert_eq!(body["error"]["type"], "rate_limit_error");
}
