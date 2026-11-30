use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;

use super::super::router_relay::{
    RouterPassthroughError, RouterPassthroughReply, RouterRelayCall, RouterRelayDeps,
    relay_router_model,
};
use super::support::{
    RecordingKeepalive, RecordingRouter, auth as key_auth, body as raw_body, bytes, chunks,
    json_object, request as build_request, response_bytes, upstream,
};

struct Harness {
    router: RecordingRouter,
    keepalive: RecordingKeepalive,
    settings: assistant_keepalive::Settings,
}

impl Harness {
    fn new(reply: Result<RouterPassthroughReply, RouterPassthroughError>) -> Self {
        Self {
            router: RecordingRouter::replying(reply),
            keepalive: RecordingKeepalive::new(),
            settings: assistant_keepalive::Settings::default(),
        }
    }

    async fn relay(&self, request: Request, body: &JsonObject, streaming: bool) -> Response {
        let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
        relay_router_model(
            &RouterRelayDeps {
                router: &self.router,
                keepalive: &self.keepalive,
                settings: &self.settings,
            },
            RouterRelayCall {
                model: "gpt-4o",
                endpoint: "chat/completions",
                request,
                body,
                streaming,
                auth: &key,
            },
        )
        .await
    }
}

fn json_request() -> Request {
    build_request(
        "POST",
        "/v1/chat/completions",
        &[("content-type", "application/json")],
        raw_body(""),
    )
}

async fn body_json(response: Response) -> JsonValue {
    serde_json::from_slice(&response_bytes(response).await).unwrap()
}

fn header(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn error_field<'body>(body: &'body JsonValue, field: &str) -> Option<&'body str> {
    body.get("error")
        .and_then(|error| error.get(field))
        .and_then(JsonValue::as_str)
}

async fn json_sent(content_type: Option<&str>) -> bool {
    let harness = Harness::new(Ok(RouterPassthroughReply::Buffered(upstream(
        200,
        &[],
        "{}",
    ))));
    let headers: Vec<(&str, &str)> = content_type
        .into_iter()
        .map(|value| ("content-type", value))
        .collect();
    let incoming = build_request("POST", "/v1/x", &headers, raw_body(""));
    let payload = json_object(r#"{"model": "m"}"#);
    harness.relay(incoming, &payload, false).await;
    let calls = harness.router.take_calls();
    calls[0].json.is_some()
}

async fn recorded_ping(setting: assistant_keepalive::PingSetting) -> Option<f64> {
    let mut harness = Harness::new(Ok(RouterPassthroughReply::ByteStream(chunks(Vec::new()))));
    harness.settings.sse_keepalive_ping_interval_seconds = Some(setting);
    let incoming = json_request();
    let payload = JsonObject::new();
    harness.relay(incoming, &payload, true).await;
    let seen = harness.keepalive.take();
    seen[0].0
}

#[tokio::test]
async fn relay_router_model_passes_the_call_facts_to_the_router() {
    let harness = Harness::new(Ok(RouterPassthroughReply::ByteStream(chunks(Vec::new()))));
    let incoming = build_request(
        "POST",
        "/v1/chat/completions?a=1&b=2&a=3",
        &[
            ("content-type", "application/json; charset=utf-8"),
            ("x-test", "first"),
            ("x-test", "second"),
        ],
        raw_body(""),
    );
    let payload = json_object(r#"{"stream": true, "model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = harness.router.take_calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.model, "gpt-4o");
    assert_eq!(call.method, "POST");
    assert_eq!(call.endpoint, "chat/completions");
    assert!(call.stream);
    assert_eq!(
        call.request_query_params.get("a").map(String::as_str),
        Some("3")
    );
    assert_eq!(
        call.request_query_params.get("b").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        call.request_headers.get("x-test").map(String::as_str),
        Some("first")
    );
    assert_eq!(
        call.request_headers.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
}

#[tokio::test]
async fn relay_router_model_sends_the_body_and_the_metadata() {
    let harness = Harness::new(Ok(RouterPassthroughReply::ByteStream(chunks(Vec::new()))));
    let incoming = json_request();
    let payload = json_object(r#"{"stream": true, "model": "gpt-4o"}"#);
    harness.relay(incoming, &payload, true).await;
    let calls = harness.router.take_calls();
    let forwarded = calls[0].json.as_ref().unwrap();
    assert_eq!(forwarded.get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        serde_json::to_value(&calls[0].litellm_metadata)
            .unwrap()
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str),
        Some("user-1")
    );
}

#[tokio::test]
async fn relay_router_model_sends_json_only_for_the_json_content_type() {
    assert!(json_sent(Some("application/json")).await);
    assert!(json_sent(Some("application/json; charset=utf-8")).await);
    assert!(!json_sent(Some("text/plain")).await);
    assert!(!json_sent(None).await);
}

#[tokio::test]
async fn relay_router_model_relays_a_buffered_answer() {
    let harness = Harness::new(Ok(RouterPassthroughReply::Buffered(upstream(
        201,
        &[
            ("content-type", "application/json"),
            ("x-upstream", "1"),
            ("transfer-encoding", "chunked"),
            ("server", "upstream"),
        ],
        r#"{"ok": true}"#,
    ))));
    let incoming = json_request();
    let payload = json_object(r#"{"model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, false).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        header(&response, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(header(&response, "x-upstream").as_deref(), Some("1"));
    assert!(header(&response, "transfer-encoding").is_none());
    assert!(header(&response, "server").is_none());
    assert_eq!(
        String::from_utf8(response_bytes(response).await).unwrap(),
        r#"{"ok": true}"#
    );
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_relays_an_upstream_status_error() {
    let harness = Harness::new(Err(RouterPassthroughError::UpstreamStatus(upstream(
        429,
        &[("content-type", "application/json")],
        r#"{"error": "rate limited"}"#,
    ))));
    let incoming = json_request();
    let payload = json_object(r#"{"model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        header(&response, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        String::from_utf8(response_bytes(response).await).unwrap(),
        r#"{"error": "rate limited"}"#
    );
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_answers_500_for_another_router_error() {
    let harness = Harness::new(Err(RouterPassthroughError::Other("boom".to_owned())));
    let incoming = json_request();
    let payload = json_object(r#"{"model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(error_field(&body, "message"), Some("Internal server error"));
    assert_eq!(error_field(&body, "type"), Some("internal_server_error"));
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_relays_a_bare_byte_stream_when_streaming() {
    let harness = Harness::new(Ok(RouterPassthroughReply::ByteStream(chunks(vec![
        Ok(bytes("a")),
        Ok(bytes("b")),
    ]))));
    let incoming = json_request();
    let payload = json_object(r#"{"stream": true, "model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().len(), 1);
    assert_eq!(
        header(&response, "content-type").as_deref(),
        Some("text/event-stream")
    );
    let seen = harness.keepalive.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, None);
    assert_eq!(
        seen[0]
            .1
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        String::from_utf8(response_bytes(response).await).unwrap(),
        "ab"
    );
}

#[tokio::test]
async fn relay_router_model_relays_a_status_stream_when_streaming() {
    let harness = Harness::new(Ok(RouterPassthroughReply::StatusStream {
        status: 202,
        headers: vec![
            ("content-type".to_owned(), "text/event-stream".to_owned()),
            ("x-upstream".to_owned(), "1".to_owned()),
            ("transfer-encoding".to_owned(), "chunked".to_owned()),
        ],
        stream: chunks(vec![Ok(bytes("data: x\n\n"))]),
    }));
    let incoming = json_request();
    let payload = json_object(r#"{"stream": true, "model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        header(&response, "content-type").as_deref(),
        Some("text/event-stream")
    );
    assert_eq!(header(&response, "x-upstream").as_deref(), Some("1"));
    assert!(header(&response, "transfer-encoding").is_none());
    let seen = harness.keepalive.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0]
            .1
            .get("transfer-encoding")
            .and_then(|value| value.to_str().ok()),
        Some("chunked")
    );
    assert_eq!(
        String::from_utf8(response_bytes(response).await).unwrap(),
        "data: x\n\n"
    );
}

#[tokio::test]
async fn relay_router_model_answers_500_for_a_buffer_to_a_streaming_request() {
    let harness = Harness::new(Ok(RouterPassthroughReply::Buffered(upstream(
        200,
        &[],
        "{}",
    ))));
    let incoming = json_request();
    let payload = json_object(r#"{"stream": true, "model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, true).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_field(&body_json(response).await, "message"),
        Some("Internal server error")
    );
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_answers_500_for_a_stream_to_a_buffered_request() {
    let harness = Harness::new(Ok(RouterPassthroughReply::ByteStream(chunks(vec![Ok(
        bytes("a"),
    )]))));
    let incoming = json_request();
    let payload = json_object(r#"{"model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, false).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_answers_500_for_a_status_stream_to_a_buffered_request() {
    let harness = Harness::new(Ok(RouterPassthroughReply::StatusStream {
        status: 200,
        headers: Vec::new(),
        stream: chunks(vec![Ok(bytes("a"))]),
    }));
    let incoming = json_request();
    let payload = json_object(r#"{"model": "gpt-4o"}"#);
    let response = harness.relay(incoming, &payload, false).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.keepalive.take().is_empty());
}

#[tokio::test]
async fn relay_router_model_reads_the_keepalive_ping_from_the_setting() {
    assert_eq!(
        recorded_ping(assistant_keepalive::PingSetting::Seconds(15.0)).await,
        Some(15.0_f64)
    );
    assert_eq!(
        recorded_ping(assistant_keepalive::PingSetting::Text("15".to_owned())).await,
        Some(15.0_f64)
    );
    assert_eq!(
        recorded_ping(assistant_keepalive::PingSetting::Seconds(0.0)).await,
        None
    );
    assert_eq!(
        recorded_ping(assistant_keepalive::PingSetting::Text("abc".to_owned())).await,
        None
    );
}
