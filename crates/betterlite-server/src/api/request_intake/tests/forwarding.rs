#![cfg(test)]

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::harness::{auth_for, key, listener_fixture, post, router, upstream};
use super::{AUTH_HEADERS, CHAT, json, object};

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn forwarding_is_request_local(#[case] streamed: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(
        &listener,
        "general_settings:\n  forward_llm_provider_auth_headers: true\n",
    );
    let auth = auth_for(key(r#"{"api_key":"sk-proxy"}"#));
    let app = router(&fixture, &auth, None);
    assert_forwarded(&app, &listener, streamed, &AUTH_HEADERS, "provider-key").await;
    assert_forwarded(&app, &listener, streamed, &[], "deployment-key").await;
}

async fn assert_forwarded(
    app: &Router,
    listener: &TcpListener,
    streamed: bool,
    headers: &[(&str, &str)],
    expected: &str,
) {
    let mut body = object(json(CHAT));
    body.insert(String::from("stream"), Json::Bool(streamed));
    let request = post("/v1/chat/completions", &Json::Object(body), headers);
    let (sent, answered) = tokio::join!(upstream(listener), app.clone().oneshot(request));
    let response = answered.expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let captured = sent.expect("the provider is called");
    assert!(
        captured
            .head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {expected}\r\n")),
        "the request uses its own selected credential"
    );
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the answer");
    let text = String::from_utf8(bytes.to_vec()).expect("UTF-8 response");
    if streamed {
        assert!(text.contains("data: [DONE]"));
    } else {
        assert!(text.contains("chat.completion"));
    }
}
