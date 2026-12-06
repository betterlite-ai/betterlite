use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use rstest::rstest;

use super::support::{
    FakeBody, FakeRouter, Fakes, MALFORMED_BODY_MESSAGE, assert_request_body_failure, body_request,
    error_message, internal_body_error, json, malformed_body, send,
};

fn routed() -> (Fakes, Arc<FakeRouter>) {
    let router = Arc::new(FakeRouter::new(&["gpt-group"]));
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::clone(&router));
    (fakes, router)
}

fn json_body(text: &str) -> Request {
    body_request(
        "POST",
        "/azure/chat/completions",
        Some("application/json"),
        text,
    )
}

#[tokio::test]
async fn relays_the_body_model_on_an_inference_endpoint() {
    let (mut fakes, router) = routed();
    let text = r#"{"model":"gpt-group","messages":[]}"#;
    fakes.body = Arc::new(FakeBody::new(json(text)));
    let response = send(&fakes, json_body(text)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = router.relays();
    assert_eq!(relays[0].model, "gpt-group");
    assert_eq!(relays[0].endpoint, "chat/completions");
    assert_eq!(relays[0].body, json(text));
    assert_eq!(relays[0].ping, None);
}

#[rstest]
#[case::json(Some("application/json"), true)]
#[case::json_with_charset(Some("application/json; charset=utf-8"), true)]
#[case::form(Some("application/x-www-form-urlencoded"), false)]
#[case::missing(None, false)]
#[tokio::test]
async fn relays_only_json_bodies(#[case] content_type: Option<&str>, #[case] relayed: bool) {
    let (mut fakes, router) = routed();
    fakes.body = Arc::new(FakeBody::new(json(r#"{"model":"gpt-group"}"#)));
    let response = send(
        &fakes,
        body_request(
            "POST",
            "/azure/chat/completions",
            content_type,
            r#"{"model":"gpt-group"}"#,
        ),
    )
    .await;
    assert_eq!(router.relays().len(), usize::from(relayed));
    assert_eq!(
        response.status(),
        if relayed {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        }
    );
}

#[rstest]
#[case::plain("chat/completions", true)]
#[case::under_prefix("v1/chat/completions", true)]
#[case::not_inference("v1/vector_stores", false)]
#[case::deployment("openai/deployments/dep-a/chat/completions", false)]
#[tokio::test]
async fn relays_only_on_body_model_inference_endpoints(
    #[case] endpoint: &str,
    #[case] relayed: bool,
) {
    let (mut fakes, router) = routed();
    fakes.body = Arc::new(FakeBody::new(json(r#"{"model":"gpt-group"}"#)));
    let uri = format!("/azure/{endpoint}");
    let response = send(
        &fakes,
        body_request(
            "POST",
            &uri,
            Some("application/json"),
            r#"{"model":"gpt-group"}"#,
        ),
    )
    .await;
    assert_eq!(router.relays().len(), usize::from(relayed));
    assert_eq!(
        response.status(),
        if relayed {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        }
    );
}

#[rstest]
#[case::missing("{}")]
#[case::number(r#"{"model":7}"#)]
#[case::unknown(r#"{"model":"other"}"#)]
#[tokio::test]
async fn continues_when_the_body_model_is_not_a_router_model(#[case] text: &str) {
    let (mut fakes, router) = routed();
    fakes.body = Arc::new(FakeBody::new(json(text)));
    let response = send(&fakes, json_body(text)).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(router.relays().is_empty());
}

#[tokio::test]
async fn a_streaming_body_model_relay_carries_the_keepalive_interval() {
    let mut router = FakeRouter::new(&["gpt-group"]);
    router.streaming = true;
    let shared = Arc::new(router);
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::clone(&shared));
    fakes.ping = Some(PingSetting::Seconds(15.0));
    fakes.body = Arc::new(FakeBody::new(json(
        r#"{"model":"gpt-group","stream":true}"#,
    )));
    let response = send(&fakes, json_body(r#"{"model":"gpt-group","stream":true}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relays = shared.relays();
    assert!(relays[0].streaming);
    assert_eq!(relays[0].ping, Some(PingSetting::Seconds(15.0)));
}

#[tokio::test]
async fn a_body_model_read_failure_is_internal() {
    let (mut fakes, _router) = routed();
    fakes.body = Arc::new(FakeBody::error(internal_body_error(
        "the body could not be read",
    )));
    let response = send(&fakes, json_body(r#"{"model":"gpt-group"}"#)).await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the body could not be read".to_owned()
        )
    );
}

#[tokio::test]
async fn a_malformed_body_model_is_a_request_body_error() {
    let (mut fakes, _router) = routed();
    fakes.body = Arc::new(FakeBody::error(malformed_body(MALFORMED_BODY_MESSAGE)));
    let response = send(&fakes, json_body(r#"{"model":"gpt-group"}"#)).await;
    assert_request_body_failure(response, MALFORMED_BODY_MESSAGE).await;
}
