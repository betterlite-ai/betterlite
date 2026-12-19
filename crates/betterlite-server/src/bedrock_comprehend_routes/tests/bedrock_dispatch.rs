use axum::http::StatusCode;
use axum::response::Response;

use super::support::{
    Harness, body_json, body_text, caller_key, json, request, send, serialized, with_key,
};

const MODEL_ENDPOINT: &str = "/bedrock/model/amazon.titan/invoke";
const MODEL_BODY: &str = r#"{"inputText":"hi"}"#;

async fn dispatch(harness: &Harness) -> Response {
    let request = with_key(request("POST", MODEL_ENDPOINT, MODEL_BODY), &caller_key());
    send(&harness.app, request).await
}

#[tokio::test]
async fn bedrock_dispatch_a_model_endpoint_reaches_the_processor() {
    let harness = Harness::new();
    let response = dispatch(&harness).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(body_text(response).await, "processed");
    let calls = harness.processor.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.method, "POST");
    assert_eq!(call.model.as_deref(), Some("amazon.titan"));
    assert!(call.router);
    assert_eq!(
        call.record.get("endpoint").and_then(|value| value.as_str()),
        Some("model/amazon.titan/invoke")
    );
    assert_eq!(
        call.record
            .get("custom_llm_provider")
            .and_then(|value| value.as_str()),
        Some("bedrock")
    );
    assert_eq!(call.record.get("data"), Some(&json(MODEL_BODY)));
    assert_eq!(call.auth, serialized(&caller_key()));
}

#[tokio::test]
async fn bedrock_dispatch_the_agent_route_never_runs_for_a_model_endpoint() {
    let harness = Harness::new();
    let response = dispatch(&harness).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(harness.routes.seen().is_empty());
    assert!(harness.credentials.regions().is_empty());
}

#[tokio::test]
async fn bedrock_dispatch_the_disabled_setting_does_not_block_a_model_endpoint() {
    let harness = Harness::with(
        &[],
        r#"{"disable_bedrock_agent_runtime_passthrough": true}"#,
        None,
    );
    let response = dispatch(&harness).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(body_text(response).await, "processed");
    assert_eq!(harness.processor.calls().len(), 1);
}

#[tokio::test]
async fn bedrock_dispatch_a_body_error_is_the_model_paths_own_400() {
    let harness = Harness::new();
    let request = request("POST", MODEL_ENDPOINT, "{");
    let response = send(&harness.app, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(
        body.get("error")
            .and_then(|error| error.get("message"))
            .and_then(|message| message.as_str()),
        Some("the request body is not valid JSON")
    );
    assert!(harness.processor.calls().is_empty());
}
