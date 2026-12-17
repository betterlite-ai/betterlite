#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::{IntoFuture as _, pending};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::routing::post;
use futures_util::stream;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::support::{Vendor, fixture, guard};
use super::wire::Reply;
use crate::generic_guardrail_contracts::GuardrailInputType::{Request, Response};
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_message_scope::Object;

#[tokio::test]
async fn picks_verdict_side() {
    let mock = fixture(r#"{"result":{"prompt":{"action":"block"},"response":{"action":"modify","modified_text":"safe"}}}"#).await;
    let input = r#"{"texts":["original"]}"#;
    assert_eq!(
        mock.scan(Request, input).await.unwrap_err(),
        GuardrailFailure::Http {
            status: 400,
            detail: "Blocked by Prompt Security, Violations: ".to_owned()
        }
    );
    assert_eq!(
        mock.scan(Response, input).await.unwrap().texts.unwrap(),
        ["safe"]
    );
    assert_eq!(mock.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejects_failed_status() {
    let vendor = Vendor {
        reply: "{}".to_owned(),
        choices: BTreeMap::new(),
        poll: "",
        status: StatusCode::UNAUTHORIZED,
    };
    let mock = vendor.start().await;
    let failure = mock
        .scan(Request, r#"{"texts":["text"]}"#)
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::Http { status: 401, .. }
    ));
    assert!(failure.to_string().contains("401"));
}

#[rstest]
#[case::headers(true, "Prompt Security request failed")]
#[case::body(false, "the response body could not be read")]
#[tokio::test]
async fn stalled_protect_returns_408(#[case] stall_headers: bool, #[case] detail: &str) {
    let app = Router::new().route(
        "/api/protect",
        post(move || async move {
            if stall_headers {
                return pending::<Body>().await;
            }
            Body::from_stream(stream::pending::<Result<Bytes, io::Error>>())
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut protection = guard();
    protection.files.settings.api_base = format!("http://{}", listener.local_addr().unwrap());
    protection.files.settings.request_timeout = Duration::from_millis(500);
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    let input = serde_json::from_str(r#"{"texts":["text"]}"#).unwrap();
    let failure = protection
        .apply_guardrail(input, &mut Object::new(), Response, None)
        .await
        .unwrap_err();
    assert_eq!(
        failure,
        GuardrailFailure::Http {
            status: 408,
            detail: detail.to_owned()
        }
    );
}

#[tokio::test]
async fn invalid_url_is_not_a_timeout() {
    let mut mock = fixture("{}").await;
    mock.guard.files.settings.api_base.clear();
    let failure = mock
        .scan(Request, r#"{"texts":["text"]}"#)
        .await
        .unwrap_err();
    assert_eq!(
        failure,
        GuardrailFailure::Other("Prompt Security request failed".to_owned())
    );
}

#[tokio::test]
async fn bounds_and_decodes() {
    let mut mock = fixture("{}").await;
    let body = r#"{"texts":["test"]}"#;
    mock.guard.files.settings.max_response_bytes = 2;
    mock.scan(Request, body).await.unwrap();
    mock.guard.files.settings.max_response_bytes = 1;
    let error = mock.scan(Response, body).await.unwrap_err();
    assert!(matches!(error, GuardrailFailure::Other(_)));
    assert!(error.to_string().contains("1 bytes"));
    let invalid = fixture("invalid").await;
    let json_error = invalid.scan(Request, body).await.unwrap_err();
    assert!(json_error.to_string().contains("JSON"));
}

#[rstest]
fn replays_the_prompt_security_protect_corpus(
    #[files("fuzz/corpus/prompt_security_protect/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let result = serde_json::from_slice::<Reply>(&bytes);
    if path.ends_with("invalid") {
        result.unwrap_err();
    } else {
        result.unwrap();
    }
}
