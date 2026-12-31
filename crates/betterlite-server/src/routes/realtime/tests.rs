#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_secrets::secret_codec::StoredValue;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use crate::app::inference::router_calls::realtime_executors::tests::{
    add_live, assert_header_order, assert_provider_cooldown, configured, header_deployment,
    limited_attempts, retry_upstream, signed_config,
};
use crate::cache_settings_read::route::stored_cipher;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

async fn offer(state: &Arc<ServerState>, model: &str, body: Body) -> Response {
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let plain = StoredValue::<()>::Text(SecretString::from("ephemeral".to_owned()));
    let StoredValue::Text(token) = cipher.encrypt_value(plain, None).unwrap() else {
        panic!("the encrypted token is text");
    };
    let request = Request::post(format!("/v1/realtime/calls?model={model}"))
        .header("authorization", format!("Bearer {}", token.expose_secret()))
        .header("content-type", "application/sdp")
        .body(body)
        .unwrap();
    super::routes(state).oneshot(request).await.unwrap()
}

#[tokio::test]
async fn router_retries_webrtc() {
    let upstream = retry_upstream("application/sdp", "answer");
    let state = configured(upstream.address);
    let response = offer(&state, "voice", Body::from("v=0\r\n")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/sdp");
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), "answer");
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.head.contains("Bearer ephemeral")
                && request.head.to_lowercase().contains("x-tenant: voice")
                && request.body.contains("gpt-4o-realtime-preview")
                && request.body.contains("v=0"))
    );
}

#[tokio::test]
async fn router_exhausted_webrtc_429_uses_the_provider_cooldown() {
    let (state, upstream) = limited_attempts();
    let response = offer(&state, "voice", Body::from("v=0\r\n")).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(!response.headers().contains_key("x-litellm-version"));
    assert!(!response.headers().contains_key("x-litellm-response-cost"));
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("rate_limit_error"), "{body}");
    assert_eq!(upstream.finish().unwrap().len(), 2);
    assert_provider_cooldown(&state);
}

#[tokio::test]
async fn router_webrtc_live_deployment() {
    let upstream = serve(
        reply(
            "201 Created",
            &[("content-type", "application/custom")],
            "created",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = configured("127.0.0.1:1".parse().unwrap());
    add_live(&state, upstream.address, "openai/gpt-realtime");
    let response = offer(&state, "fresh", Body::from("v=0\r\n")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], "application/custom");
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/v1/realtime/calls"));
    assert!(request.body.contains("gpt-realtime"));
    assert!(request.head.contains("Bearer ephemeral"));
}

#[rstest]
#[case::text(b"v=0\r\n")]
#[case::invalid_utf8(&[255_u8])]
#[tokio::test]
async fn router_unknown_webrtc_model(#[case] offer_bytes: &'static [u8]) {
    let state = configured("127.0.0.1:1".parse().unwrap());
    let response = offer(&state, "unknown", Body::from(offer_bytes)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("invalid_request_error"), "{body}");
    assert!(body.contains("unknown"), "{body}");
}

#[rstest]
#[case::configured(
    "multipart/form-data; boundary=TestBoundary; charset=utf-8",
    Some("TestBoundary")
)]
#[case::space_before_semicolon("multipart/form-data ; boundary=TestBoundary", Some("TestBoundary"))]
#[case::quoted("multipart/form-data; boundary=\"Quoted\"", Some("Quoted"))]
#[case::generated("multipart/form-data", None)]
#[case::other_media("application/custom; boundary=Unrelated", None)]
#[tokio::test]
async fn router_webrtc_preserves_case_variant_headers(
    #[case] media: &str,
    #[case] boundary: Option<&str>,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/sdp")], "answer"),
        Duration::ZERO,
    )
    .unwrap();
    let state = configured("127.0.0.1:1".parse().unwrap());
    header_deployment(&state, upstream.address, media);
    let response = offer(&state, "fresh", Body::from("v=0\r\n")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert_header_order(&sent, media);
    let first = sent.body.lines().next().unwrap();
    let separator = first.strip_prefix("--").unwrap();
    if let Some(expected) = boundary {
        assert_eq!(separator, expected);
    } else {
        assert_eq!(separator.len(), 32);
    }
    assert!(sent.body.ends_with(&format!("--{separator}--\r\n")));
}

#[tokio::test]
async fn router_direct_webrtc_rejects_an_unresolvable_legacy_token_model() {
    let config = signed_config("model_list: []\n");
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.cli.user_model = Some(String::from("openai/gpt-realtime"));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    assert!(state.shared.router.get().is_none());
    let response = offer(&state, "unknown-direct-model", Body::from("v=0\r\n")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("invalid_request_error"), "{body}");
    assert!(body.contains("unknown-direct-model"), "{body}");
    assert!(body.contains("LLM Provider"), "{body}");
}

#[tokio::test]
async fn router_rejects_non_utf8_offers() {
    let state = configured("127.0.0.1:1".parse().unwrap());
    let response = offer(&state, "voice", Body::from(vec![255_u8])).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("the SDP offer is not UTF-8"), "{body}");
}
