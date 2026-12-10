use std::io;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_models::decisions::Json;
use bytes::Bytes;
use futures_util::stream;
use tower::ServiceExt as _;

use super::support::{
    RequestSpec, app, call, content_type, fake, read, sdp_call, services, setup,
    small_body_services,
};
use super::{assert_created, body_json, encoded, error_field};

#[tokio::test]
async fn webrtc_bounded_body() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","expires_at":5000}"#,
    );
    let authorization = format!("Bearer {token}");
    let oversized = vec![b'x'; 16 * 1024 * 1024 + 1];
    let request = RequestSpec {
        uri: "/v1/realtime/calls",
        authorization: Some(&authorization),
        content_type: None,
        body: &oversized,
    };

    let response = call(&application, request).await;
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(content_type(&headers), "application/json");
    let envelope = body_json(&body);
    assert_eq!(
        error_field(&envelope, "type"),
        Json::Text(String::from("invalid_request_error"))
    );
    assert_eq!(
        error_field(&envelope, "param"),
        Json::Text(String::from("body"))
    );
    assert_eq!(
        error_field(&envelope, "code"),
        Json::Text(String::from("request_too_large"))
    );
    assert!(fake.events().is_empty());
    assert!(fake.exchanges().is_empty());
    assert!(fake.post_failures().is_empty());
}

#[tokio::test]
async fn body_size_is_checked_before_token_expiry() {
    let fake = fake();
    let application = app(&small_body_services(&fake));
    let token = encoded(
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","expires_at":999}"#,
    );
    let authorization = format!("Bearer {token}");
    let request = RequestSpec {
        uri: "/v1/realtime/calls",
        authorization: Some(&authorization),
        content_type: None,
        body: &[b'x'; 9],
    };

    let response = call(&application, request).await;
    let (status, _headers, body) = read(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        error_field(&body_json(&body), "code"),
        Json::Text(String::from("request_too_large"))
    );
    assert_eq!(fake.exchanges().len(), 0);
}

#[tokio::test]
async fn an_unreadable_body_answers_400() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed"}"#);
    let authorization = format!("Bearer {token}");
    let failing = stream::iter([Err::<Bytes, io::Error>(io::Error::other(
        "the client vanished",
    ))]);
    let request = Request::builder()
        .method("POST")
        .uri("/v1/realtime/calls")
        .header("authorization", authorization)
        .body(Body::from_stream(failing))
        .unwrap();

    let response = application.oneshot(request).await.unwrap();
    let (status, _headers, body) = read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body.as_ref(), b"Failed to buffer the request body");
}

#[tokio::test]
async fn ordinary_bodies_reach_the_provider() {
    let (fake, application, authorization) = setup();
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;

    assert_created(response).await;
    assert_eq!(fake.exchanges().len(), 1);
}
