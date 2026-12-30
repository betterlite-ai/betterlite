use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rstest::rstest;

use super::support::{CARD, Harness, json, request, rpc};

#[rstest]
#[case::card(Method::GET, CARD)]
#[case::legacy_card(Method::GET, "/a2a/agent-1/.well-known/agent.json")]
#[tokio::test]
async fn route_card_paths_answer_get(#[case] method: Method, #[case] path: &str) {
    let harness = Harness::with_agent();
    let (status, card) = harness.answer(request(method, path, "", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(card["name"], json(r#""helper""#));
}

#[rstest]
#[case::invoke("/a2a/agent-1")]
#[case::send("/a2a/agent-1/message/send")]
#[case::v1_send("/v1/a2a/agent-1/message/send")]
#[tokio::test]
async fn route_invoke_paths_answer_post(#[case] path: &str) {
    let harness = Harness::with_agent();
    let body = rpc("nope", "{}");
    let (status, answer) = harness
        .answer(request(Method::POST, path, &body, &[]))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["error"]["code"], json("-32601"));
}

#[rstest]
#[case::post_card(Method::POST, CARD)]
#[case::get_invoke(Method::GET, "/a2a/agent-1")]
#[case::put_send(Method::PUT, "/a2a/agent-1/message/send")]
#[tokio::test]
async fn route_paths_refuse_other_methods(#[case] method: Method, #[case] path: &str) {
    let harness = Harness::with_agent();
    let (status, _body) = harness.text(request(method, path, "", &[])).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[rstest]
#[case::card(Method::GET, CARD)]
#[case::invoke(Method::POST, "/a2a/agent-1")]
#[case::v1_send(Method::POST, "/v1/a2a/agent-1/message/send")]
#[tokio::test]
async fn route_requests_without_a_key_answer_401(#[case] method: Method, #[case] path: &str) {
    let harness = Harness::with_agent();
    let unauthenticated = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(rpc("message/send", "{}")))
        .unwrap();
    let (status, _body) = harness.text(unauthenticated).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(harness.seen().pre_calls.is_empty());
}
