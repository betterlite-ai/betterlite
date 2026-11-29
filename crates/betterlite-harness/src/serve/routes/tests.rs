#![cfg(test)]

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use bytes::Bytes;
use futures_util::stream;
use http::Method;
use http::header::AUTHORIZATION;
use rstest::rstest;
use serde::Deserialize;

use super::{missing_route, request_body};
use crate::endpoint::route::Route;
use crate::serve::EndpointServer;
use crate::serve::body::MAX_BODY_BYTES;
use crate::serve::tests::support::{self, FakeGateway, FakeSdk, TestClient};
use crate::types::JsonObject;

#[derive(Deserialize)]
struct WireError {
    error: WireDetail,
}

#[derive(Deserialize)]
struct WireDetail {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
}

#[derive(Deserialize)]
struct ModelsList {
    object: String,
    data: Vec<ModelRow>,
}

#[derive(Deserialize)]
struct ModelRow {
    id: String,
    object: String,
    created: u64,
    owned_by: String,
}

struct SdkCase {
    server: EndpointServer,
    sdk: Arc<FakeSdk>,
    token: String,
}

async fn sdk_case(model: Option<&str>, sdk: Arc<FakeSdk>) -> SdkCase {
    let endpoint = support::endpoint(model, false);
    let token = support::token(&endpoint);
    let server = support::sdk_server(endpoint, Arc::clone(&sdk)).await;
    SdkCase { server, sdk, token }
}

#[rstest]
#[case::messages("/messages", Route::Messages)]
#[case::v1_messages("/v1/messages", Route::Messages)]
#[case::chat("/chat/completions", Route::Chat)]
#[case::v1_chat("/v1/chat/completions", Route::Chat)]
#[case::responses("/responses", Route::Responses)]
#[case::v1_responses("/v1/responses", Route::Responses)]
#[tokio::test]
async fn a_post_on_each_route_reaches_the_sdk(#[case] path: &str, #[case] route: Route) {
    let answer = support::object(r#"{"ok":true}"#);
    let mut case = sdk_case(
        Some(support::ENDPOINT_MODEL),
        FakeSdk::complete(answer.clone()),
    )
    .await;
    let mut client = TestClient::connect(case.server.port).await;
    let body = support::object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let encoded = serde_json::to_vec(&body).unwrap();
    let reply = support::call_with_token(&mut client, &case.token, "POST", path, &encoded).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json(), answer);
    let calls = case.sdk.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, route);
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn the_sdk_arguments_carry_the_body_and_the_endpoint_settings() {
    let mut case = sdk_case(
        Some(support::ENDPOINT_MODEL),
        FakeSdk::complete(support::object("{}")),
    )
    .await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(
        &mut client,
        &case.token,
        "POST",
        "/v1/messages",
        br#"{"max_tokens":5}"#,
    )
    .await;
    assert_eq!(reply.status, 200);
    let calls = case.sdk.calls();
    let args = &calls[0].1;
    assert_eq!(
        args.get("model"),
        Some(&Json::Text(support::ENDPOINT_MODEL.to_owned()))
    );
    assert_eq!(
        args.get("api_key"),
        Some(&Json::Text(support::SESSION_KEY.to_owned()))
    );
    assert_eq!(
        args.get("api_base"),
        Some(&Json::Text(support::API_BASE.to_owned()))
    );
    assert!(args.contains_key("max_tokens"));
    case.server.stop().await.unwrap();
}

#[rstest]
#[case::models("/models")]
#[case::v1_models("/v1/models")]
#[tokio::test]
async fn the_models_list_holds_the_endpoint_model(#[case] path: &str) {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(&mut client, &case.token, "GET", path, b"").await;
    assert_eq!(reply.status, 200);
    let list: ModelsList = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(list.object, "list");
    assert_eq!(list.data.len(), 1);
    assert_eq!(list.data[0].id, support::ENDPOINT_MODEL);
    assert_eq!(list.data[0].object, "model");
    assert_eq!(list.data[0].created, 0);
    assert_eq!(list.data[0].owned_by, "litellm");
    case.server.stop().await.unwrap();
}

#[rstest]
#[case::models("/models")]
#[case::v1_models("/v1/models")]
#[tokio::test]
async fn the_models_list_is_empty_without_a_model(#[case] path: &str) {
    let mut case = sdk_case(None, FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(&mut client, &case.token, "GET", path, b"").await;
    assert_eq!(reply.status, 200);
    let list: ModelsList = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(list.object, "list");
    assert!(list.data.is_empty());
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn an_unknown_path_is_not_found() {
    let mut case = sdk_case(None, FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply =
        support::call_with_token(&mut client, &case.token, "POST", "/v1/unknown", b"{}").await;
    assert_eq!(reply.status, 404);
    assert!(reply.body.is_empty());
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn a_trailing_slash_is_not_a_route() {
    let mut case = sdk_case(None, FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply =
        support::call_with_token(&mut client, &case.token, "POST", "/messages/", b"{}").await;
    assert_eq!(reply.status, 404);
    assert!(reply.body.is_empty());
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[rstest]
#[case::get_on_messages("GET", "/messages")]
#[case::post_on_models("POST", "/models")]
#[tokio::test]
async fn a_wrong_method_is_not_allowed(#[case] method: &str, #[case] path: &str) {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(&mut client, &case.token, method, path, b"{}").await;
    assert_eq!(reply.status, 405);
    assert!(reply.body.is_empty());
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[rstest]
#[case::missing(None)]
#[case::wrong(Some("sk-wrong-token"))]
#[tokio::test]
async fn a_bad_token_on_a_post_is_unauthorized(#[case] session: Option<&str>) {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = match session {
        Some(session) => {
            support::call_with_token(&mut client, session, "POST", "/messages", b"{}").await
        }
        None => client.call("POST", "/messages", &[], b"{}").await,
    };
    assert_eq!(reply.status, 401);
    let error: WireError = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.error.error_type, "authentication_error");
    assert_eq!(error.error.message, "invalid token");
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn the_models_list_requires_the_token() {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = client.call("GET", "/models", &[], b"").await;
    assert_eq!(reply.status, 401);
    let error: WireError = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.error.error_type, "authentication_error");
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn the_token_is_accepted_as_an_api_key() {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = client
        .call("GET", "/models", &[("x-api-key", case.token.as_str())], b"")
        .await;
    assert_eq!(reply.status, 200);
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn a_bearer_header_wins_over_an_api_key() {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let wrong = support::bearer("sk-wrong-token");
    let reply = client
        .call(
            "GET",
            "/models",
            &[
                ("Authorization", wrong.as_str()),
                ("x-api-key", case.token.as_str()),
            ],
            b"",
        )
        .await;
    assert_eq!(reply.status, 401);
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn an_unauthorized_request_is_answered_before_its_body_arrives() {
    let mut case = sdk_case(None, FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let head = "POST /messages HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: 100\r\n\r\n";
    client.send_raw(head.as_bytes()).await;
    let reply = client.read_reply().await;
    assert_eq!(reply.status, 401);
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[rstest]
#[case::invalid_json(b"{", "JSONDecodeError")]
#[case::empty(b"", "JSONDecodeError")]
#[case::invalid_utf8(b"{\"a\":\"\xff\"}", "UnicodeDecodeError")]
#[case::array(b"[]", "ValueError")]
#[case::string(b"\"x\"", "ValueError")]
#[case::number(b"42", "ValueError")]
#[case::null(b"null", "ValueError")]
#[tokio::test]
async fn a_body_that_is_not_one_json_object_is_a_bad_request(
    #[case] body: &[u8],
    #[case] error_type: &str,
) {
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), FakeSdk::pending()).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(&mut client, &case.token, "POST", "/messages", body).await;
    assert_eq!(reply.status, 400);
    let error: WireError = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.error.error_type, error_type);
    if error_type == "ValueError" {
        assert_eq!(error.error.message, "request body must be a JSON object");
    }
    let text = String::from_utf8(reply.body).unwrap();
    assert!(!text.contains(support::SESSION_KEY));
    assert!(!text.contains(support::GATEWAY_KEY));
    assert!(!text.contains(case.token.as_str()));
    assert!(case.sdk.calls().is_empty());
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn a_gateway_endpoint_forwards_its_request_and_relays_the_answer() {
    let gateway = FakeGateway::new(
        201,
        support::headers(&[("x-upstream", "relayed")]),
        vec![Bytes::from_static(b"{\"up\":1}")],
    );
    let endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), true);
    let token = support::token(&endpoint);
    let mut server = support::gateway_server(endpoint, Arc::clone(&gateway)).await;
    let mut client = TestClient::connect(server.port).await;
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        support::call_with_token(
            &mut client,
            &token,
            "POST",
            "/v1/messages",
            br#"{"model":"other","input":"hi"}"#,
        ),
    )
    .await
    .expect("the gateway answers the forwarded request");
    assert_eq!(reply.status, 201);
    assert_eq!(reply.header("x-upstream"), Some("relayed"));
    assert_eq!(reply.body, b"{\"up\":1}".to_vec());
    let sent = gateway.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::POST);
    assert_eq!(
        sent[0].url,
        format!("{}/v1/messages", support::GATEWAY_BASE)
    );
    let forwarded: JsonObject = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(
        forwarded.get("model").and_then(|value| value.as_str()),
        Some(support::ENDPOINT_MODEL)
    );
    assert_eq!(
        forwarded.get("input").and_then(|value| value.as_str()),
        Some("hi")
    );
    let authorization = sent[0]
        .headers
        .get(AUTHORIZATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(authorization, format!("Bearer {}", support::GATEWAY_KEY));
    assert_ne!(authorization, format!("Bearer {token}"));
    server.stop().await.unwrap();
}

#[tokio::test]
async fn a_streaming_sdk_reply_keeps_its_chunks_and_media_type() {
    let sdk = FakeSdk::chunks(vec![
        Bytes::from_static(b"first"),
        Bytes::from_static(b"second"),
    ]);
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), sdk).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(
        &mut client,
        &case.token,
        "POST",
        "/messages",
        br#"{"stream":true}"#,
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-type"), Some("text/event-stream"));
    assert_eq!(reply.body, b"firstsecond".to_vec());
    assert_eq!(case.sdk.calls().len(), 1);
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn a_failed_sdk_call_keeps_its_status_and_error_type() {
    let sdk = FakeSdk::failing("BadRequestError", "the model said no", Some(422));
    let mut case = sdk_case(Some(support::ENDPOINT_MODEL), sdk).await;
    let mut client = TestClient::connect(case.server.port).await;
    let reply = support::call_with_token(
        &mut client,
        &case.token,
        "POST",
        "/messages",
        br#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(reply.status, 422);
    let error: WireError = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.error.error_type, "BadRequestError");
    assert_eq!(error.error.message, "the model said no");
    case.server.stop().await.unwrap();
}

#[tokio::test]
async fn a_body_past_the_limit_is_answered_with_413() {
    let endpoint = support::endpoint(None, false);
    let oversized = Bytes::from(vec![b'a'; MAX_BODY_BYTES.saturating_add(1)]);
    let response = request_body(&endpoint, Body::from(oversized))
        .await
        .unwrap_err();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let error: WireError = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error.error.error_type, "PayloadTooLarge");
    assert_eq!(
        error.error.message,
        "the request body is larger than 64 MiB"
    );
}

#[tokio::test]
async fn a_body_that_cannot_be_read_is_a_bad_request() {
    let endpoint = support::endpoint(None, false);
    let failing = stream::iter([Err::<Bytes, io::Error>(io::Error::other(
        "the client vanished",
    ))]);
    let response = request_body(&endpoint, Body::from_stream(failing))
        .await
        .unwrap_err();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let error: WireError = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error.error.error_type, "ValueError");
    let message = &error.error.message;
    assert!(message.starts_with("the request body could not be read"));
}

#[tokio::test]
async fn a_path_that_matches_no_route_is_not_found() {
    let endpoint = support::endpoint(None, false);
    let response = missing_route(&endpoint);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let error: WireError = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error.error.error_type, "HarnessError");
}
