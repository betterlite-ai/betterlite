use std::collections::BTreeMap;

use axum::Router;
use axum::http::StatusCode;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use bytes::Bytes;

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::super::error::RealtimeFailure;
use super::super::ports::UpstreamAnswer;
use super::support::{content_type, read, sdp_call, setup};
use super::{assert_created, body_json, error_field};

fn proxy_exception(
    message: &str,
    error_type: &str,
    param: Option<&str>,
    code: ExceptionCode,
) -> ProxyHookError {
    ProxyHookError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from(message),
        error_type: String::from(error_type),
        param: param.map(str::to_owned),
        code,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

async fn send_failure(application: &Router, authorization: &str) -> (StatusCode, Json) {
    let response = sdp_call(application, "/v1/realtime/calls", Some(authorization), None).await;
    let (status, headers, body) = read(response).await;
    assert_eq!(content_type(&headers), "application/json");
    (status, body_json(&body))
}

#[tokio::test]
async fn webrtc_dispatch_errors() {
    let (fake, application, authorization) = setup();
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;

    assert_created(response).await;
    assert_eq!(fake.events(), ["enrich", "pre_call", "route", "dispatch"]);
    assert_eq!(fake.exchanges().len(), 1);
    assert!(fake.post_failures().is_empty());
}

#[tokio::test]
async fn an_http_hook_failure_maps_forbidden_and_posts_the_failure() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(ProxyHookError::Http {
        status: 403,
        detail: String::from("denied"),
    });

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("403: denied"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("permission_error"))
    );
    assert_eq!(error_field(&envelope, "param"), Json::Null);
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("403"))
    );

    assert_eq!(fake.events(), ["enrich", "pre_call", "post_call_failure"]);
    assert_eq!(fake.post_failures().len(), 1);
    assert_eq!(fake.exchanges().len(), 0);
    let posted = fake.post_data();
    let last = posted.last().unwrap();
    assert_eq!(last.text_field("enriched").unwrap(), "yes");
}

#[tokio::test]
async fn hook_proxy_exception_keeps_type_param_and_code() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(proxy_exception(
        "rate limited",
        "provider_error",
        Some("session"),
        ExceptionCode::Status(429),
    ));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("rate limited"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("provider_error"))
    );
    assert_eq!(
        error_field(&envelope, "param"),
        Json::Text(String::from("session"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("429"))
    );
}

#[tokio::test]
async fn signed_hook_code_takes_the_generic_default() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(proxy_exception(
        "signed",
        "provider_error",
        None,
        ExceptionCode::Text(String::from("+429")),
    ));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("provider_error"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("500"))
    );
}

#[tokio::test]
async fn none_type_and_absent_status_normalize() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(proxy_exception(
        "plain",
        "None",
        Some("None"),
        ExceptionCode::Absent,
    ));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("plain"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("internal_server_error"))
    );
    assert_eq!(error_field(&envelope, "param"), Json::Null);
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("500"))
    );
}

#[tokio::test]
async fn guardrail_raised_keeps_its_message_and_status() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(ProxyHookError::GuardrailRaised {
        message: String::from("blocked"),
        guardrail_name: Some(String::from("pii")),
        status: 400,
        blocked_content: true,
    });

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("blocked"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("invalid_request_error"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("400"))
    );
}

#[tokio::test]
async fn other_hook_errors_are_plain_500s() {
    let (fake, application, authorization) = setup();
    fake.pre_call_failure(ProxyHookError::Other(String::from("weird")));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("weird"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("internal_server_error"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("500"))
    );
}

#[tokio::test]
async fn a_dispatch_failure_maps_the_envelope() {
    let (fake, application, authorization) = setup();
    fake.dispatch_failure(RealtimeFailure::internal(String::from("boom")));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("boom"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("500"))
    );
    assert_eq!(fake.post_failures().len(), 1);
    // The fake records the exchange before it raises, so one attempt reached the SDK and no retry followed.
    assert_eq!(fake.exchanges().len(), 1);
}

#[tokio::test]
async fn none_failure_fields_fall_back_to_the_status() {
    let (fake, application, authorization) = setup();
    fake.dispatch_failure(RealtimeFailure {
        message: String::from("no route"),
        error_type: Some(String::from("None")),
        param: Some(String::from("None")),
        status: Some(400),
    });

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("invalid_request_error"))
    );
    assert_eq!(error_field(&envelope, "param"), Json::Null);
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("400"))
    );
}

#[tokio::test]
async fn a_non_success_answer_is_copied_without_the_failure_hook() {
    let (fake, application, authorization) = setup();
    fake.answer(UpstreamAnswer {
        status: 402,
        content_type: Some(String::from("text/plain")),
        body: Bytes::from_static(b"no credit"),
    });
    let failures_before = fake.post_failures().len();

    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(content_type(&headers), "text/plain; charset=utf-8");
    assert_eq!(body.as_ref(), b"no credit");
    assert_eq!(fake.post_failures().len(), failures_before);
    assert_eq!(fake.exchanges().len(), 1);
}

#[tokio::test]
async fn an_sdk_raised_http_error_uses_the_envelope() {
    let (fake, application, authorization) = setup();
    fake.dispatch_failure(RealtimeFailure::http(
        400,
        String::from("provider exploded"),
    ));

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("provider exploded"))
    );
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("invalid_request_error"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("400"))
    );
}

#[tokio::test]
async fn a_routing_failure_calls_the_failure_hook_without_dispatching() {
    let (fake, application, authorization) = setup();
    fake.route_failure(RealtimeFailure::http(400, String::from("no model")));
    let routed_before = fake.routed_models().len();
    let failures_before = fake.post_failures().len();

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("no model"))
    );
    assert_eq!(fake.routed_models().len(), routed_before + 1);
    assert_eq!(fake.post_failures().len(), failures_before + 1);
    assert_eq!(fake.exchanges().len(), 0);
}

#[tokio::test]
async fn an_enrichment_failure_posts_the_pre_enrichment_data() {
    let (fake, application, authorization) = setup();
    fake.enrich_failure(RealtimeFailure::internal(String::from("enrich broke")));
    let routed_before = fake.routed_models().len();

    let (status, envelope) = send_failure(&application, &authorization).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&envelope, "message"),
        Json::Text(String::from("enrich broke"))
    );
    assert_eq!(fake.post_failures().len(), 1);
    assert_eq!(fake.routed_models().len(), routed_before);
    let posted = fake.post_data();
    let last = posted.last().unwrap();
    assert_eq!(last.fields.get("enriched"), None);
}
