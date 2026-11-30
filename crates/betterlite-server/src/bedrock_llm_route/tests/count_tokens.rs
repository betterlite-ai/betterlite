use axum::http::StatusCode;
use rstest::rstest;
use tracing::Level;

use super::support::{
    FakeRouter, FakeTokens, auth, body_json, capture_async_logs, captured, deployment, json,
    json_object,
};
use crate::bedrock_llm_route::BedrockRouter;
use crate::bedrock_llm_route::count_tokens::handle_bedrock_count_tokens;

const AUTH: &str = r#"{"api_key": "sk-test", "user_id": "user-1"}"#;

#[rstest]
#[case::missing("{}")]
#[case::empty(r#"{"model":""}"#)]
#[case::null(r#"{"model":null}"#)]
#[case::number(r#"{"model":1}"#)]
#[case::flag(r#"{"model":true}"#)]
#[case::array(r#"{"model":[]}"#)]
#[case::object(r#"{"model":{}}"#)]
#[tokio::test]
async fn the_model_must_be_a_non_empty_json_string(#[case] body: &str) {
    let auth = auth(AUTH);
    let tokens = FakeTokens::answering(json("{}"));
    let response = handle_bedrock_count_tokens(&auth, &json_object(body), None, &tokens).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body_json(response).await,
        json(r#"{"detail": {"error": "Model is required in request body"}}"#),
        "{body}"
    );
    assert!(tokens.calls().is_empty(), "{body}");
}

#[tokio::test]
async fn without_a_router_the_backend_gets_the_requested_model_and_the_key() {
    let auth = auth(AUTH);
    let tokens = FakeTokens::answering(json(r#"{"inputTokens":7}"#));
    let body = json_object(r#"{"model":"anthropic.claude-v2","max_tokens":5}"#);
    let response = handle_bedrock_count_tokens(&auth, &body, None, &tokens).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json(r#"{"inputTokens":7}"#));
    let calls = tokens.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request_data, body);
    assert_eq!(calls[0].resolved_model, "anthropic.claude-v2");
    assert_eq!(calls[0].litellm_params.len(), 1);
    assert_eq!(
        calls[0].litellm_params.get("user_api_key_dict"),
        Some(&serde_json::to_value(&auth).unwrap())
    );
}

#[tokio::test]
async fn the_first_deployment_supplies_the_params_and_the_model() {
    let auth = auth(AUTH);
    let router = FakeRouter::new(
        &["router-model"],
        vec![
            deployment(
                "router-model",
                r#"{"model":"anthropic.claude-v2","aws_region":"us-east-1","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG"}"#,
            ),
            deployment(
                "router-model",
                r#"{"model":"second-model","aws_region":"eu-west-1"}"#,
            ),
        ],
    );
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"router-model"}"#);
    handle_bedrock_count_tokens(&auth, &body, Some(catalog), &tokens).await;
    let calls = tokens.calls();
    assert_eq!(calls[0].resolved_model, "anthropic.claude-v2");
    assert_eq!(calls[0].litellm_params.len(), 4);
    assert_eq!(
        calls[0].litellm_params.get("model"),
        Some(&json(r#""anthropic.claude-v2""#))
    );
    assert_eq!(
        calls[0].litellm_params.get("aws_region"),
        Some(&json(r#""us-east-1""#))
    );
}

#[tokio::test]
async fn a_deployment_key_named_user_api_key_dict_keeps_the_authenticated_key() {
    let auth = auth(AUTH);
    let router = FakeRouter::new(
        &["router-model"],
        vec![deployment(
            "router-model",
            r#"{"model":"resolved-model","user_api_key_dict":{"spoofed":true}}"#,
        )],
    );
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"router-model"}"#);
    handle_bedrock_count_tokens(&auth, &body, Some(catalog), &tokens).await;
    let calls = tokens.calls();
    assert_eq!(calls[0].resolved_model, "resolved-model");
    assert_eq!(
        calls[0].litellm_params.get("user_api_key_dict"),
        Some(&serde_json::to_value(&auth).unwrap())
    );
}

#[tokio::test]
async fn a_deployment_without_a_model_keeps_the_requested_model() {
    let auth = auth(AUTH);
    let router = FakeRouter::new(
        &["router-model"],
        vec![deployment("router-model", r#"{"aws_region":"us-east-1"}"#)],
    );
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"router-model"}"#);
    handle_bedrock_count_tokens(&auth, &body, Some(catalog), &tokens).await;
    let calls = tokens.calls();
    assert_eq!(calls[0].resolved_model, "router-model");
    assert_eq!(
        calls[0].litellm_params.get("aws_region"),
        Some(&json(r#""us-east-1""#))
    );
}

#[tokio::test]
async fn an_empty_model_list_keeps_the_requested_model() {
    let auth = auth(AUTH);
    let router = FakeRouter::new(&["other-model"], Vec::new());
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"router-model"}"#);
    handle_bedrock_count_tokens(&auth, &body, Some(catalog), &tokens).await;
    let calls = tokens.calls();
    assert_eq!(calls[0].resolved_model, "router-model");
    assert_eq!(calls[0].litellm_params.len(), 1);
}

#[tokio::test]
async fn the_params_debug_line_is_redacted() {
    let auth = auth(AUTH);
    let router = FakeRouter::new(
        &["router-model"],
        vec![deployment(
            "router-model",
            r#"{"model":"resolved-model","aws_region":"us-east-1","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG"}"#,
        )],
    );
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"router-model"}"#);
    let (_, lines) = capture_async_logs(async {
        handle_bedrock_count_tokens(&auth, &body, Some(catalog), &tokens).await
    })
    .await;
    let debug = captured(&lines, Level::DEBUG).join("\n");
    assert!(debug.contains("Count tokens litellm_params:"));
    assert!(debug.contains("us-east-1"));
    assert!(!debug.contains("wJalrXUtnFEMI/K7MDENG"));
    assert!(debug.contains("Resolved model: resolved-model"));
}
