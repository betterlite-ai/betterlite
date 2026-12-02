#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_token_route::project;
use betterlite_core::api::request_body::{
    ParsedBody, ParsedJson, RequestBodyInput, parse_json_bytes,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::body::request_json_body;
use super::flow::{client_call_id, typed_body};
use super::{
    COUNT_TOKENS_PATH, EVENT_LOGGING_PATH, GATEWAY_COUNT_TOKENS_PATH, MessagesTokenRouteState,
};
use crate::routes::router;
use crate::routes::tests::state_for;

const AUTHORIZATION: &str = "Bearer oracle-master";
const WRONG_AUTHORIZATION: &str = "Bearer sk-not-the-master";

const MISSING_AUTH_BODY: &str = r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#;
const INVALID_AUTH_BODY: &str = r#"{"error":{"message":"the API key is not valid","type":"no_db_connection","param":null,"code":"400"}}"#;
const MISSING_MODEL_BODY: &str = r#"{"detail":{"error":"model parameter is required"}}"#;
const MISSING_MESSAGES_BODY: &str = r#"{"detail":{"error":"messages parameter is required"}}"#;
const GATEWAY_DISABLED_BODY: &str = r#"{"detail":"Claude Code gateway is not enabled"}"#;
const OK_ACK_BODY: &str = r#"{"status":"ok"}"#;
const PROVIDER_ERROR_BODY: &str =
    r#"{"detail":{"type":"error","error":{"type":"rate_limit_error","message":"busy"}}}"#;

const TOOL: &str = r#"{"type":"function","function":{"name":"get_weather","description":"weather for a city","parameters":{"type":"object"}}}"#;

struct Reply {
    status: StatusCode,
    text: String,
}

struct ProviderCall {
    method: String,
    path: String,
    authorization: Option<String>,
    body: String,
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .expect("the test config parses")
}

fn master_config() -> Config {
    config("general_settings:\n  master_key: oracle-master\n")
}

// the gateway alias answers its enable guard before authentication, so its auth cases need it enabled
fn gateway_config() -> Config {
    config(
        "general_settings:\n  master_key: oracle-master\n  enable_claude_code_gateway: true\nmodel_list:\n  - model_name: local-gpt\n    litellm_params:\n      model: vllm/gpt-4o\n      api_base: http://127.0.0.1:9\n",
    )
}

fn openai_config(address: SocketAddr, disabled: bool) -> Config {
    config(&format!(
        "general_settings:\n  master_key: oracle-master\nlitellm_settings:\n  disable_token_counter: {disabled}\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n      api_base: http://{address}\n"
    ))
}

fn application(configuration: &Config) -> Router {
    router(
        state_for(configuration),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

// a request the auth stage never saw, so the handler reads the stream itself
fn body_request(content_type: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(COUNT_TOKENS_PATH)
        .header("content-type", content_type)
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

// what the auth stage leaves in the extensions: the body it read, and the cache only when it parsed
fn extension_input(body: &str, cached_body: Option<ParsedBody>) -> RequestBodyInput {
    RequestBodyInput {
        method: String::from("POST"),
        route_path: String::from(COUNT_TOKENS_PATH),
        headers: BTreeMap::from([(
            String::from("content-type"),
            String::from("application/json"),
        )]),
        query_params: BTreeMap::new(),
        body: body.as_bytes().to_vec(),
        client_requested_model: None,
        cached_body,
        form_fields: None,
    }
}

fn post(path: &str, authorization: Option<&str>, body: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(value) = authorization {
        builder = builder.header("authorization", value);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

fn count_body(model: &str, content: &str) -> String {
    format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"{content}"}}]}}"#)
}

async fn send(application: &Router, request: Request<Body>) -> Reply {
    let response = application
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    Reply {
        status,
        text: String::from_utf8(bytes.to_vec()).expect("the response is UTF-8"),
    }
}

fn request_head(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position.saturating_add(4))
}

fn request_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            let value = lower.strip_prefix("content-length:")?;
            value.trim().parse().ok()
        })
        .unwrap_or(0_usize)
}

// one provider answer, with the request that reached the mock recorded
async fn accept_request(listener: TcpListener) -> (TcpStream, String, String) {
    let (mut socket, _) = listener
        .accept()
        .await
        .expect("the provider request arrives");
    let mut received = Vec::new();
    let mut chunk = [0_u8; 1024];
    let head_end = loop {
        if let Some(end) = request_head(&received) {
            break end;
        }
        let read = socket
            .read(&mut chunk)
            .await
            .expect("the request head reads");
        assert!(read > 0, "the provider closes before the request head ends");
        received.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8(received[..head_end].to_vec()).expect("the request head is UTF-8");
    let length = request_length(&head);
    while received.len() < head_end.saturating_add(length) {
        let read = socket
            .read(&mut chunk)
            .await
            .expect("the request body reads");
        assert!(read > 0, "the provider closes before the request body ends");
        received.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8(received[head_end..head_end.saturating_add(length)].to_vec())
        .expect("the request body is UTF-8");
    (socket, head, body)
}

async fn serve_once(
    listener: TcpListener,
    status: &'static str,
    answer: &'static str,
) -> ProviderCall {
    let (mut socket, head, body) = accept_request(listener).await;
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    socket
        .write_all(reply.as_bytes())
        .await
        .expect("the reply is written");
    socket.shutdown().await.expect("the reply is closed");
    let request_line = head.lines().next().expect("the request line is present");
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let authorization = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    ProviderCall {
        method,
        path,
        authorization,
        body,
    }
}

#[tokio::test]
async fn native_count_tokens() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let application = application(&openai_config(address, false));
    let request = post(
        COUNT_TOKENS_PATH,
        Some(AUTHORIZATION),
        &count_body("gpt-4o", "Hello Claude!"),
    );
    let (reply, served) = tokio::join!(
        send(&application, request),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, "200 OK", r#"{"input_tokens": 42}"#)
        )
    );
    let call = served.expect("the provider request arrives within the timeout");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, r#"{"input_tokens":42}"#);
    assert_eq!(call.method, "POST");
    assert_eq!(call.path, "/responses/input_tokens");
    assert_eq!(call.authorization.as_deref(), Some("Bearer sk-test"));
    assert_eq!(
        call.body,
        r#"{"model":"gpt-4o","input":[{"role":"user","content":"Hello Claude!"}]}"#
    );
}

#[tokio::test]
async fn local_count_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let application = application(&openai_config(address, false));
    let request = post(
        COUNT_TOKENS_PATH,
        Some(AUTHORIZATION),
        &count_body("gpt-4o", "hi"),
    );
    let (reply, served) = tokio::join!(
        send(&application, request),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, "429 Too Many Requests", r#"{"message":"busy"}"#)
        )
    );
    served.expect("the provider request arrives within the timeout");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, r#"{"input_tokens":8}"#);
}

#[tokio::test]
async fn count_tools_and_system() {
    let application = application(&gateway_config());
    let body = format!(
        r#"{{"model":"local-gpt","messages":[{{"role":"user","content":"Hello Claude!"}}],"tools":[{TOOL}],"system":"You are a terse assistant."}}"#
    );
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), &body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, r#"{"input_tokens":45}"#);
}

#[tokio::test]
async fn count_provider_error() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let application = application(&openai_config(address, true));
    let request = post(
        COUNT_TOKENS_PATH,
        Some(AUTHORIZATION),
        &count_body("gpt-4o", "hi"),
    );
    let (reply, served) = tokio::join!(
        send(&application, request),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, "429 Too Many Requests", r#"{"message":"busy"}"#)
        )
    );
    served.expect("the provider request arrives within the timeout");
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(reply.text, PROVIDER_ERROR_BODY);
}

#[tokio::test]
async fn event_logging_batch() {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(
            EVENT_LOGGING_PATH,
            Some(AUTHORIZATION),
            r#"{"events":[{"type":"metric"}]}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, OK_ACK_BODY);
}

#[rstest]
#[case::absent(r#"{"messages":[{"role":"user","content":"hi"}]}"#)]
#[case::null(r#"{"model":null,"messages":[{"role":"user","content":"hi"}]}"#)]
#[case::empty(r#"{"model":"","messages":[{"role":"user","content":"hi"}]}"#)]
#[tokio::test]
async fn count_missing_model(#[case] body: &str) {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text, MISSING_MODEL_BODY);
}

#[rstest]
#[case::absent(r#"{"model":"local-gpt"}"#)]
#[case::null(r#"{"model":"local-gpt","messages":null}"#)]
#[case::empty(r#"{"model":"local-gpt","messages":[]}"#)]
#[tokio::test]
async fn count_empty_messages(#[case] body: &str) {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text, MISSING_MESSAGES_BODY);
}

#[tokio::test]
async fn count_internal_error() {
    let application = application(&gateway_config());
    let body = r#"{"model":"local-gpt","messages":[{"role":"assistant","tool_calls":"nope"}]}"#;
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .text
            .starts_with(r#"{"detail":{"error":"Internal server error: "#),
        "{}",
        reply.text
    );
    assert!(reply.text.ends_with(r#""}}"#), "{}", reply.text);
}

#[tokio::test]
async fn event_logging_no_auth() {
    let application = application(&master_config());
    let reply = send(&application, post(EVENT_LOGGING_PATH, None, "")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, OK_ACK_BODY);
}

#[tokio::test]
async fn event_logging_invalid_body() {
    let application = application(&master_config());
    let reply = send(&application, post(EVENT_LOGGING_PATH, None, "not-json")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, OK_ACK_BODY);
}

#[rstest]
#[case::valid(Some(AUTHORIZATION))]
#[case::missing(None)]
#[case::invalid(Some(WRONG_AUTHORIZATION))]
#[tokio::test]
async fn gateway_count_disabled(#[case] authorization: Option<&str>) {
    let application = application(&master_config());
    let body = count_body("local-gpt", "Hello Claude!");
    let reply = send(
        &application,
        post(GATEWAY_COUNT_TOKENS_PATH, authorization, &body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.text, GATEWAY_DISABLED_BODY);
}

#[tokio::test]
async fn route_aliases() {
    let application = application(&gateway_config());
    let body = count_body("local-gpt", "Hello Claude!");
    let counted = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), &body),
    )
    .await;
    assert_eq!(counted.status, StatusCode::OK);
    assert_eq!(counted.text, r#"{"input_tokens":10}"#);
    let acked = send(
        &application,
        post(EVENT_LOGGING_PATH, Some(AUTHORIZATION), r#"{"events":[]}"#),
    )
    .await;
    assert_eq!(acked.status, StatusCode::OK);
    assert_eq!(acked.text, OK_ACK_BODY);
    let gateway = send(
        &application,
        post(GATEWAY_COUNT_TOKENS_PATH, Some(AUTHORIZATION), &body),
    )
    .await;
    assert_eq!(gateway.status, StatusCode::OK);
    assert_eq!(gateway.text, r#"{"input_tokens":10}"#);
}

#[rstest]
#[case::messages(COUNT_TOKENS_PATH)]
#[case::gateway(GATEWAY_COUNT_TOKENS_PATH)]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let application = application(&gateway_config());
    let request = post(path, None, &count_body("local-gpt", "Hello Claude!"));
    let reply = send(&application, request).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.text, MISSING_AUTH_BODY);
}

#[rstest]
#[case::messages(COUNT_TOKENS_PATH)]
#[case::gateway(GATEWAY_COUNT_TOKENS_PATH)]
#[tokio::test]
async fn auth_invalid(#[case] path: &str) {
    let application = application(&gateway_config());
    let request = post(
        path,
        Some(WRONG_AUTHORIZATION),
        &count_body("local-gpt", "Hello Claude!"),
    );
    let reply = send(&application, request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text, INVALID_AUTH_BODY);
}

#[rstest]
#[case::missing(None)]
#[case::invalid(Some(WRONG_AUTHORIZATION))]
#[tokio::test]
async fn unauthenticated_route_contract(#[case] authorization: Option<&str>) {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(EVENT_LOGGING_PATH, authorization, r#"{"events":[]}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, OK_ACK_BODY);
}

#[test]
fn call_id_projection() {
    let carried = Request::builder()
        .header("x-litellm-call-id", "call-1")
        .body(Body::empty())
        .expect("the request builds");
    assert_eq!(client_call_id(&carried), Some(String::from("call-1")));
    let absent = Request::builder()
        .body(Body::empty())
        .expect("the request builds");
    assert_eq!(client_call_id(&absent), None);
    let mut fields = JsonObject::new();
    fields.insert(String::from("model"), Json::Text(String::from("gpt-4o")));
    fields.insert(
        String::from("messages"),
        Json::List(vec![Json::Object(JsonObject::new())]),
    );
    let call = project(fields, Some(String::from("call-1")))
        .expect("the request projects")
        .required()
        .expect("the required fields are present");
    assert_eq!(call.call_id.as_deref(), Some("call-1"));
    assert_eq!(
        project(JsonObject::new(), None)
            .expect("the request projects")
            .call_id,
        None
    );
}

#[tokio::test]
async fn non_object_body_is_a_request_body_error() {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), "[]"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text,
        r#"{"error":{"message":"the request body must be a JSON object","type":"invalid_request_error","param":"request_body","code":"400"}}"#
    );
}

#[rstest]
#[case::model_number(
    r#"{"model":5,"messages":[{"role":"user","content":"hi"}]}"#,
    "model must be a string"
)]
#[case::messages_text(
    r#"{"model":"local-gpt","messages":"hi"}"#,
    "messages must be a list of objects"
)]
#[case::message_item(
    r#"{"model":"local-gpt","messages":["hi"]}"#,
    "messages must be a list of objects"
)]
#[case::tools_object(
    r#"{"model":"local-gpt","messages":[{"role":"user","content":"hi"}],"tools":{}}"#,
    "tools must be a list of objects"
)]
#[case::tool_item(
    r#"{"model":"local-gpt","messages":[{"role":"user","content":"hi"}],"tools":[1]}"#,
    "tools must be a list of objects"
)]
#[tokio::test]
async fn wrong_types_name_the_field(#[case] body: &str, #[case] expected: &str) {
    let application = application(&master_config());
    let reply = send(
        &application,
        post(COUNT_TOKENS_PATH, Some(AUTHORIZATION), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text,
        format!(r#"{{"detail":{{"error":"{expected}"}}}}"#)
    );
}

// int(e.code) only for a digit code, else 500 before the Anthropic mapping
#[tokio::test]
async fn a_non_numeric_exception_code_answers_500_with_the_anthropic_detail() {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: String::from("busy"),
        error_type: String::from("token_counting_error"),
        param: Some(String::from("model")),
        code: ExceptionCode::Text(String::from("token_counting_error")),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let response = super::flow::proxy_failure(&exception, ApiLimits::default());
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body reads");
    assert_eq!(
        String::from_utf8(bytes.to_vec()).expect("the error body is UTF-8"),
        r#"{"detail":{"type":"error","error":{"type":"api_error","message":"busy"}}}"#
    );
}

#[test]
fn typed_body_keeps_every_json_shape() {
    let fields = typed_body(BTreeMap::from([
        (String::from("null"), serde_json::json!(null)),
        (String::from("bool"), serde_json::json!(true)),
        (String::from("number"), serde_json::json!(7_i32)),
        (String::from("text"), serde_json::json!("hi")),
        (
            String::from("list"),
            serde_json::json!([1_i32, {"nested": false}]),
        ),
        (String::from("object"), serde_json::json!({"nested": "v"})),
    ]));
    assert_eq!(
        serde_json::to_string(&fields).unwrap(),
        r#"{"bool":true,"list":[1,{"nested":false}],"null":null,"number":7,"object":{"nested":"v"},"text":"hi"}"#
    );
}

#[tokio::test]
async fn a_form_body_is_read_through_the_urlencoded_branch() {
    let server = state_for(&master_config());
    let route_state = MessagesTokenRouteState::from_server(&server);
    let mut request = body_request(
        "application/x-www-form-urlencoded",
        "model=local-gpt&messages=hello",
    );
    let fields = request_json_body(&route_state, &mut request)
        .await
        .expect("the form body reads");
    assert!(fields.contains_key("model"));
    assert!(fields.contains_key("messages"));
}

#[tokio::test]
async fn an_extension_without_a_cached_body_is_re_read_from_the_request() {
    let server = state_for(&master_config());
    let route_state = MessagesTokenRouteState::from_server(&server);
    let mut request = body_request("application/json", r#"{"stream_marker":true}"#);
    request
        .extensions_mut()
        .insert(extension_input(r#"{"extension_marker":true}"#, None));
    let fields = request_json_body(&route_state, &mut request)
        .await
        .expect("the request body reads");
    assert!(fields.contains_key("stream_marker"));
    assert!(!fields.contains_key("extension_marker"));
}

#[tokio::test]
async fn a_cached_body_is_read_without_the_request_stream() {
    let server = state_for(&master_config());
    let route_state = MessagesTokenRouteState::from_server(&server);
    let ParsedJson::Object(cached) = parse_json_bytes(br#"{"cached_marker":true}"#) else {
        panic!("the cached test body parses");
    };
    let mut request = body_request("application/json", "");
    request.extensions_mut().insert(extension_input(
        r#"{"stream_marker":true}"#,
        Some(ParsedBody::from_client_body(cached)),
    ));
    let fields = request_json_body(&route_state, &mut request)
        .await
        .expect("the cached body reads");
    assert!(fields.contains_key("cached_marker"));
    assert!(!fields.contains_key("stream_marker"));
}
