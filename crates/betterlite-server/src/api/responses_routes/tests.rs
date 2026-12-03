#![cfg(test)]

mod blocked_create_body_and_stream;
mod polling_admission_and_owner;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::routes::router;
use crate::routes::tests::state_for;
use axum::Router;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

#[rstest]
#[case::versioned("/v1/responses")]
#[case::bare("/responses")]
#[case::openai_alias("/openai/v1/responses")]
#[tokio::test]
async fn create_route_aliases(#[case] path: &str) {
    provider_exchange("openai/gpt-4o", path, Some("sk-provider")).await;
}

#[tokio::test]
async fn openai_provider_operation() {
    provider_exchange("openai/gpt-4o", "/v1/responses", Some("sk-provider")).await;
}

#[tokio::test]
async fn hosted_vllm_provider_operation() {
    provider_exchange("hosted_vllm/test-responses", "/v1/responses", None).await;
}

async fn provider_exchange(model: &str, path: &str, key: Option<&str>) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .unwrap();
    let credentials = key.map_or_else(String::new, |value| format!(", api_key: {value}"));
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: '{model}'\n    litellm_params: {{model: '{model}', api_base: 'http://{}/v1/'{credentials}}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let router = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = router
        .oneshot(
            Request::post(path)
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .header("x-litellm-call-id", "call-a")
                .body(Body::from(format!(
                    r#"{{"model":"{model}","input":"hello"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "call-a"
    );
    assert_eq!(
        response.headers().get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        response
            .headers()
            .get("x-litellm-model-api-base")
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("/v1/")
    );
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    let body: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(RESPONSE).unwrap();
    let Json::Object(fields) = body else {
        panic!("expected a Responses object")
    };
    let Json::Object(original) = expected else {
        panic!("expected a fixture object")
    };
    assert_eq!(fields.get("output"), original.get("output"));
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
    assert!(captured.body.contains("hello"));
    assert!(
        captured
            .head
            .contains(&format!("Bearer {}", key.unwrap_or("fake-api-key")))
    );
}

#[rstest]
#[case::missing_key(
    None,
    r#"{"input":"hello"}"#,
    401,
    "auth_error",
    "None",
    "Authentication Error, No api key passed in."
)]
#[case::malformed_key(
    Some("sk-test-master"),
    r#"{"input":"hello"}"#,
    401,
    "auth_error",
    "None",
    "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
)]
#[case::missing_input(
    Some("Bearer sk-test-master"),
    "{}",
    400,
    "invalid_request_error",
    "input",
    "/responses: Missing required parameter: 'input'."
)]
#[case::null_input(
    Some("Bearer sk-test-master"),
    r#"{"input":null}"#,
    400,
    "invalid_request_error",
    "input",
    "/responses: Missing required parameter: 'input'."
)]
#[case::background_missing_input(
    Some("Bearer sk-test-master"),
    r#"{"background":true}"#,
    400,
    "invalid_request_error",
    "input",
    "/responses: Missing required parameter: 'input'."
)]
#[tokio::test]
async fn create_auth_and_required_input(
    #[case] auth: Option<&str>,
    #[case] body: &str,
    #[case] status: u16,
    #[case] kind: &str,
    #[case] param: &str,
    #[case] message: &str,
) {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("general_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\n").unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let mut request = Request::post("/v1/responses").header("content-type", "application/json");
    if let Some(value) = auth {
        request = request.header("authorization", value);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"{kind}","param":"{param}","code":"{status}"}}}}"#)).unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::queued("queued", 500)]
#[case::in_progress("in_progress", 500)]
#[case::completed("completed", 200)]
#[tokio::test]
async fn native_background_without_managed_hook(#[case] status: &str, #[case] expected: u16) {
    let body = RESPONSE.replace("completed", status);
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":"hello","background":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    if expected == 500 {
        let actual: Json = serde_json::from_slice(&bytes).unwrap();
        let message = format!("No module named '{}{}'", "litellm_", "enterprise");
        let failure: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"internal_server_error","param":null,"code":"500"}}}}"#)).unwrap();
        assert_eq!(actual, failure);
    }
    let captured = upstream.finish().unwrap();
    let sent: Json = serde_json::from_str(&captured.body).unwrap();
    let Json::Object(fields) = sent else {
        panic!("expected a request object")
    };
    assert_eq!(fields.get("background"), Some(&Json::Bool(true)));
}

#[rstest]
#[case::failed(false, false)]
#[case::terminal_suppresses_failure(true, false)]
#[case::keepalive_before_provider(false, true)]
#[tokio::test]
async fn create_stream_failure_and_security(#[case] terminal: bool, #[case] delayed: bool) {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{RESPONSE}}}"#);
    let last = if terminal {
        format!(r#"{{"type":"response.completed","sequence_number":1,"response":{RESPONSE}}}"#)
    } else {
        String::from("not-json")
    };
    let stream = format!("data: {created}\n\ndata: {last}\n\n");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        if delayed {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        },
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 0.01\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    if delayed {
        assert!(text.starts_with(": ping\n\n"));
    }
    let events: Vec<Json> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|payload| *payload != "[DONE]")
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    let Json::Object(first) = &events[0] else {
        panic!("expected event")
    };
    let Json::Object(last_event) = &events[1] else {
        panic!("expected event")
    };
    assert_eq!(
        last_event.get("type"),
        Some(&Json::Text(String::from(if terminal {
            "response.completed"
        } else {
            "response.failed"
        })))
    );
    let Some(Json::Object(first_response)) = first.get("response") else {
        panic!("expected response")
    };
    let Some(Json::Object(last_response)) = last_event.get("response") else {
        panic!("expected response")
    };
    assert_eq!(first_response.get("id"), last_response.get("id"));
    assert_eq!(
        last_event.get("sequence_number"),
        Some(&Json::Number(serde_json::Number::from(1_i64)))
    );
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}
