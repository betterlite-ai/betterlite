use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use rstest::rstest;
use tower::ServiceExt as _;

use super::support::transcription_form;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app};

const MASTER: &str = "general_settings:\n  master_key: sk-master\n";
pub(super) const CALL_ID: &str = "audio-call";
const SPEECH_REQUEST: &str = r#"{"model":"routed","input":"hello","voice":"alloy"}"#;
pub(super) const PROVIDER_FAILURE: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

// one audio route as the booted proxy serves it: the deployment routed is this model at the mock upstream
#[derive(Clone, Copy)]
pub(super) struct Route {
    pub(super) model: &'static str,
    pub(super) path: &'static str,
    pub(super) content_type: &'static str,
    pub(super) answer: &'static str,
}

pub(super) const SPEECH: Route = Route {
    model: "openai/tts-1",
    path: "/v1/audio/speech",
    content_type: "audio/mpeg",
    answer: "spoken-bytes",
};

pub(super) const TRANSCRIPTION: Route = Route {
    model: "openai/whisper-1",
    path: "/v1/audio/transcriptions",
    content_type: "application/json",
    answer: r#"{"text":"hello"}"#,
};

// the master key authenticates the call, so the preparation has a key to write into the metadata
pub(super) fn request(route: Route) -> Request<Body> {
    let (content_type, body) = if route.path == SPEECH.path {
        (
            String::from("application/json"),
            SPEECH_REQUEST.as_bytes().to_vec(),
        )
    } else {
        transcription_form("routed")
    };
    Request::post(route.path)
        .header("content-type", content_type)
        .header("authorization", "Bearer sk-master")
        .header("x-litellm-call-id", CALL_ID)
        .body(Body::from(body))
        .unwrap()
}

#[rstest]
#[case::speech(SPEECH)]
#[case::transcription(TRANSCRIPTION)]
#[tokio::test]
async fn handler_hooks_pre_call_sees_the_keys_metadata(#[case] route: Route) {
    let answer = reply(
        "200 OK",
        &[("content-type", route.content_type)],
        route.answer,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(route.model, upstream.address, MASTER).await;
    let exchange = exchanged(app, request(route), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let seen = test.hooks.pre_call_data();
    assert_eq!(seen.len(), 1);
    let data = seen[0].clone().unwrap();
    let hash = data
        .get("metadata")
        .and_then(|metadata| metadata.get("user_api_key_hash"))
        .and_then(JsonValue::as_str);
    assert!(hash.is_some_and(|text| !text.is_empty()));
}

#[rstest]
#[case::speech(SPEECH)]
#[case::transcription(TRANSCRIPTION)]
#[tokio::test]
async fn handler_hooks_pre_call_refusal_never_reaches_the_upstream(#[case] route: Route) {
    let answer = reply(
        "200 OK",
        &[("content-type", route.content_type)],
        route.answer,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(route.model, upstream.address, MASTER).await;
    test.hooks.set_pre_call(Err(ProxyHookError::Http {
        status: 400,
        detail: String::from("blocked by a guardrail"),
    }));
    let exchange = exchanged(app, request(route), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(
        exchange.body.contains("blocked by a guardrail"),
        "{}",
        exchange.body
    );
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert_eq!(test.hooks.calls().failures, 1);
}

#[rstest]
#[case::speech(SPEECH)]
#[case::transcription(TRANSCRIPTION)]
#[tokio::test]
async fn handler_hooks_served_call_writes_success_and_the_hooks_header(#[case] route: Route) {
    let answer = reply(
        "200 OK",
        &[("content-type", route.content_type)],
        route.answer,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(route.model, upstream.address, MASTER).await;
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-hooked"),
        String::from("1"),
    )]));
    let exchange = exchanged(app, request(route), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hooked"].to_str().unwrap(), "1");
    drain_tasks(&state).await;
    let expected = vec![(String::from(CALL_ID), RequestStatus::Success)];
    assert_eq!(test.statuses.statuses(), expected);
    assert_eq!(test.hooks.calls().failures, 0);
}

#[rstest]
#[case::speech(SPEECH)]
#[case::transcription(TRANSCRIPTION)]
#[tokio::test]
async fn handler_hooks_upstream_failure_runs_the_failure_hook_once(#[case] route: Route) {
    let headers = [("content-type", "application/json")];
    let answer = reply("500 Internal Server Error", &headers, PROVIDER_FAILURE);
    // the provider client may retry a 500, so every attempt it makes gets the same answer
    let upstream = serve_each(vec![answer; 3]).unwrap();
    let (app, state, test) = hooked_app(route.model, upstream.address, MASTER).await;
    let response = app.oneshot(request(route)).await.unwrap();
    assert!(!response.status().is_success());
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}
