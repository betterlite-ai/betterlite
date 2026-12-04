#![cfg(test)]

mod blocked_create_body_and_stream;
mod create_route_aliases;
mod create_stream_failure_and_security;
mod failure_reporter;
mod polling_admission_and_owner;

use self::create_stream_failure_and_security::{Pace, Terminal};

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::api::responses_routes::admission;
use crate::api::responses_routes::handler::create;
use crate::routes::router;
use crate::routes::tests::state_for;
use axum::Router;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","phase":null,"content":[{"type":"output_text","text":"hello","annotations":[],"logprobs":null}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

#[tokio::test]
async fn openai_provider_operation() {
    provider_exchange("openai/gpt-4o", "/v1/responses", Some("sk-provider")).await;
    create_stream_failure_and_security::stream_exchange(Terminal::Completed, Pace::Immediate).await;
}

#[tokio::test]
async fn hosted_vllm_provider_operation() {
    provider_exchange("hosted_vllm/test-responses", "/v1/responses", None).await;
}

async fn provider_exchange(model: &str, path: &str, key: Option<&str>) {
    let (router, upstream) = provider_fixture(model, key);
    let response = router
        .oneshot(
            Request::post(path)
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .header("x-litellm-call-id", "call-a")
                .body(Body::from(format!(
                    r#"{{"model":"{model}","input":"hello","enable_tag_filtering":true,"tools":[{{"type":"file_search","vector_store_ids":["vs_a"]}}]}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_provider_response(response, model).await;
    assert_provider_request(&upstream.finish().unwrap(), key);
}

#[rstest]
#[case::missing_key(
    None,
    r#"{"input":"hello"}"#,
    true,
    (401, "auth_error", "None", "Authentication Error, No api key passed in.")
)]
#[case::malformed_key(
    Some("sk-test-master"),
    r#"{"input":"hello"}"#,
    true,
    (401, "auth_error", "None", "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix.")
)]
#[case::missing_input(
    Some("Bearer sk-test-master"),
    "{}",
    false,
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::null_input(
    Some("Bearer sk-test-master"),
    r#"{"input":null}"#,
    false,
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::background_missing_input(
    Some("Bearer sk-test-master"),
    r#"{"background":true}"#,
    false,
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::empty_input(
    Some("Bearer sk-test-master"),
    r#"{"model":"gpt-4o","input":"","mock_response":"hello"}"#,
    false,
    (200, "", "", "")
)]
#[tokio::test]
async fn create_auth_and_required_input(
    #[case] auth: Option<&str>,
    #[case] body: &str,
    #[case] route_only: bool,
    #[case] expected_fields: (u16, &str, &str, &str),
) {
    let (status, kind, param, message) = expected_fields;
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("model_list:\n  - model_name: gpt-4o\n    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider}\ngeneral_settings:\n  master_key: sk-test-master\n  dangerously_allow_mock_testing_request_params: true\nlitellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\nrouter_settings:\n  redis_url: redis://127.0.0.1:1\n").unwrap();
    // the shared auth stage intercepts a missing key before this route when the whole proxy is
    // mounted, so the auth dependency's own answers are proven on the route alone
    let app = if route_only {
        Router::new()
            .route("/v1/responses", post(create))
            .with_state(Arc::new(blocked_create_body_and_stream::services(&config)))
    } else {
        router(
            state_for(&config),
            Arc::new(AtomicBool::new(false)),
            Router::new(),
            Router::new(),
        )
    };
    let mut request = Request::post("/v1/responses").header("content-type", "application/json");
    if let Some(value) = auth {
        request = request.header("authorization", value);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    if status == 200 {
        assert!(
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .contains("output_text")
        );
        return;
    }
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"{kind}","param":"{param}","code":"{status}"}}}}"#)).unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_non_empty_key_is_not_malformed() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer sk-test-master"),
    );
    let response = admission::key_failure(&headers);
    assert_eq!(response.status().as_u16(), 401);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(
        r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#,
    )
    .unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::queued("queued", 500, false)]
#[case::in_progress("in_progress", 500, false)]
#[case::completed("completed", 200, false)]
#[case::stream("completed", 200, true)]
#[tokio::test]
async fn native_background_without_managed_hook(
    #[case] status: &str,
    #[case] expected: u16,
    #[case] streaming: bool,
) {
    let upstream = background_fixture(status, streaming);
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
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello","background":true,"stream":{streaming}}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    if expected == 500 {
        assert_enterprise_failure(&bytes);
    }
    let captured = upstream.finish().unwrap();
    let sent: Json = serde_json::from_str(&captured.body).unwrap();
    let Json::Object(fields) = sent else {
        panic!("expected a request object")
    };
    assert_eq!(fields.get("background"), Some(&Json::Bool(true)));
}

fn provider_fixture(model: &str, key: Option<&str>) -> (Router, Serving) {
    response_fixture(model, key, RESPONSE)
}

fn response_fixture(model: &str, key: Option<&str>, response: &str) -> (Router, Serving) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], response),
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
    (router, upstream)
}

async fn assert_provider_response(response: Response, client_model: &str) {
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
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(RESPONSE).unwrap();
    let Json::Object(fields) = body else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(client_model.to_owned()))
    );
    let Json::Object(original) = expected else {
        panic!("expected a fixture object")
    };
    assert_eq!(fields.get("output"), original.get("output"));
}

fn assert_provider_request(captured: &CapturedRequest, key: Option<&str>) {
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
    assert!(captured.body.contains("hello"));
    assert!(captured.body.contains("file_search"));
    assert!(captured.body.contains("vs_a"));
    assert!(!captured.body.contains("enable_tag_filtering"));
    assert!(
        captured
            .head
            .contains(&format!("Bearer {}", key.unwrap_or("fake-api-key")))
    );
}

async fn answer_for(router: Router, model: &str) -> Response {
    router
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"{model}","input":"hello"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn typed_response_without_a_model_takes_the_client_model() {
    let missing = RESPONSE.replace(r#""model":"gpt-4o","#, "");
    assert!(!missing.contains(r#""model""#));
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), &missing);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn aliased_model_answers_with_the_client_model() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1/', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  model_alias_map:\n    client-model: gpt-4o\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = answer_for(app, "client-model").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("client-model")))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn undecodable_response_keeps_its_fields_and_takes_the_client_model() {
    let body = r#"{"id":7,"model":"provider-model","output":[]}"#;
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), body);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a raw response object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        fields.get("id"),
        Some(&Json::Number(serde_json::Number::from(7_i32)))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn undecodable_response_without_a_model_is_relayed_verbatim() {
    let body = r#"{"z":7,"id":7,"output":[]}"#;
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), body);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), body);
    upstream.finish().unwrap();
}

fn background_fixture(status: &str, streaming: bool) -> Serving {
    let body = if streaming {
        format!(
            "data: {{\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\ndata: [DONE]\n\n"
        )
    } else {
        RESPONSE.replace("completed", status)
    };
    let content_type = if streaming {
        "text/event-stream"
    } else {
        "application/json"
    };
    serve(
        reply("200 OK", &[("content-type", content_type)], &body),
        Duration::ZERO,
    )
    .unwrap()
}

fn assert_enterprise_failure(bytes: &[u8]) {
    let actual: Json = serde_json::from_slice(bytes).unwrap();
    let message = format!("No module named '{}{}'", "litellm_", "enterprise");
    let failure: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"internal_server_error","param":null,"code":"500"}}}}"#)).unwrap();
    assert_eq!(actual, failure);
}
