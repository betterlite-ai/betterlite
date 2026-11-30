use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use rstest::rstest;
use tracing::Level;

use super::support::{
    FakeProcessor, FakeRouter, FakeTokens, auth, capture_async_logs, captured, deps, json,
    json_object, request,
};
use crate::bedrock_llm_route::BedrockRouter;
use crate::bedrock_llm_route::router_model::{BedrockRouterModelCall, handle_bedrock_router_model};

const AUTH: &str = r#"{"api_key": "sk-test", "user_id": "user-1"}"#;

fn call<'call>(auth: &'call UserAPIKeyAuth, endpoint: &'call str) -> BedrockRouterModelCall<'call> {
    let (parts, _body) = request("POST", endpoint, "{}").into_parts();
    BedrockRouterModelCall {
        model: "router-model",
        endpoint,
        request: parts,
        body: json_object(r#"{"prompt":"hi"}"#),
        auth,
    }
}

#[tokio::test]
async fn the_record_lists_model_method_endpoint_data_and_provider() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let response = handle_bedrock_router_model(call(&auth, "/model/router-model/converse"), &deps)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = processor.take_calls();
    assert_eq!(calls.len(), 1);
    let record = &calls[0].record;
    let keys: Vec<&str> = record.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["model", "method", "endpoint", "data", "custom_llm_provider"]
    );
    assert_eq!(record.get("model"), Some(&json(r#""router-model""#)));
    assert_eq!(record.get("method"), Some(&json(r#""POST""#)));
    assert_eq!(
        record.get("endpoint"),
        Some(&json(r#""/model/router-model/converse""#))
    );
    assert_eq!(record.get("data"), Some(&json(r#"{"prompt":"hi"}"#)));
    assert_eq!(
        record.get("custom_llm_provider"),
        Some(&json(r#""bedrock""#))
    );
    assert_eq!(calls[0].model.as_deref(), Some("router-model"));
    assert!(calls[0].response_headers.is_empty());
    assert!(calls[0].router.is_some());
}

#[rstest]
#[case::invoke_stream("/model/router-model/invoke-with-response-stream", true)]
#[case::converse_stream("/model/router-model/converse-stream", true)]
#[case::converse("/model/router-model/converse", false)]
#[case::invoke("/model/router-model/invoke", false)]
#[tokio::test]
async fn the_streaming_debug_flag_follows_the_endpoint_action(
    #[case] endpoint: &str,
    #[case] streaming: bool,
) {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let (_, lines) = capture_async_logs(async {
        handle_bedrock_router_model(call(&auth, endpoint), &deps).await
    })
    .await;
    let expected = format!(
        "Bedrock router passthrough: model='router-model', endpoint='{endpoint}', streaming={streaming}"
    );
    assert!(
        captured(&lines, Level::DEBUG)
            .iter()
            .any(|line| line.contains(&expected)),
        "{endpoint}"
    );
}

#[tokio::test]
async fn the_processor_response_comes_back_unchanged() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::done();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let response = handle_bedrock_router_model(call(&auth, "/model/router-model/converse"), &deps)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        response
            .headers()
            .get("x-processor")
            .unwrap()
            .to_str()
            .unwrap(),
        "yes"
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"processed");
}

#[tokio::test]
async fn the_processor_error_comes_back_unchanged() {
    let auth = auth(AUTH);
    let processor = FakeProcessor::failed();
    let tokens = FakeTokens::answering(json("{}"));
    let hop: Arc<dyn BedrockRouter> = Arc::new(FakeRouter::new(&[], Vec::new()));
    let deps = deps(&processor, &tokens, Some(hop));
    let outcome =
        handle_bedrock_router_model(call(&auth, "/model/router-model/converse"), &deps).await;
    assert_eq!(outcome.err(), Some(String::from("processor failure")));
}
