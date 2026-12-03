#![cfg(test)]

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
#[case("/v1/responses")]
#[case("/responses")]
#[case("/openai/v1/responses")]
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
