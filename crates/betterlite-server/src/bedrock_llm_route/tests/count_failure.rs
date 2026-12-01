use std::collections::BTreeMap;

use axum::http::{HeaderMap, StatusCode};
use rstest::rstest;
use tracing::Level;

use super::support::{
    FakeRouter, FakeTokens, auth, body_json, capture_async_logs, captured, json, json_object,
};
use crate::bedrock_llm_route::count_tokens::handle_bedrock_count_tokens;
use crate::bedrock_llm_route::{BedrockRouter, CountTokensFailure};

const AUTH: &str = r#"{"api_key": "sk-test", "user_id": "user-1"}"#;

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for (name, value) in pairs {
        headers.insert((*name).to_owned(), (*value).to_owned());
    }
    headers
}

fn forwarded(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).unwrap().to_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_bedrock_failure_keeps_its_status_message_and_projected_headers() {
    let response_headers = headers(&[
        ("x-amzn-requestid", "abc"),
        ("llm_provider-x-custom", "kept"),
        ("x-ratelimit-limit-requests", "10"),
    ]);
    let tokens = FakeTokens::failing(CountTokensFailure::Bedrock {
        status: 429,
        message: String::from("Too many tokens"),
        response_headers: Some(response_headers),
    });
    let response =
        handle_bedrock_count_tokens(&auth(AUTH), &json_object(r#"{"model":"m"}"#), None, &tokens)
            .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let forwarded_headers = response.headers().clone();
    assert_eq!(
        forwarded(&forwarded_headers, "llm_provider-x-amzn-requestid"),
        "abc"
    );
    assert_eq!(
        forwarded(&forwarded_headers, "llm_provider-x-custom"),
        "kept"
    );
    assert_eq!(
        forwarded(&forwarded_headers, "x-ratelimit-limit-requests"),
        "10"
    );
    assert_eq!(
        forwarded(
            &forwarded_headers,
            "llm_provider-x-ratelimit-limit-requests"
        ),
        "10"
    );
    assert_eq!(
        body_json(response).await,
        json(r#"{"detail": {"error": "Too many tokens"}}"#)
    );
}

#[rstest]
#[case::no_headers(None)]
#[case::empty_headers(Some(BTreeMap::new()))]
#[tokio::test]
async fn a_bedrock_failure_without_response_headers_adds_none(
    #[case] response_headers: Option<BTreeMap<String, String>>,
) {
    let tokens = FakeTokens::failing(CountTokensFailure::Bedrock {
        status: 400,
        message: String::from("bad request"),
        response_headers,
    });
    let body = json_object(r#"{"model":"m"}"#);
    let (response, lines) = capture_async_logs(async {
        handle_bedrock_count_tokens(&auth(AUTH), &body, None, &tokens).await
    })
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        !response
            .headers()
            .keys()
            .any(|name| name.as_str().starts_with("llm_provider-"))
    );
    assert!(
        captured(&lines, Level::ERROR)
            .iter()
            .any(|line| line.contains("BedrockError in handle_bedrock_count_tokens: bad request"))
    );
}

#[tokio::test]
async fn another_failure_is_a_500_processing_error() {
    let tokens = FakeTokens::failing(CountTokensFailure::Other(String::from("boom")));
    let body = json_object(r#"{"model":"m"}"#);
    let (response, lines) = capture_async_logs(async {
        handle_bedrock_count_tokens(&auth(AUTH), &body, None, &tokens).await
    })
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(response).await,
        json(r#"{"detail": {"error": "CountTokens processing error: boom"}}"#)
    );
    assert!(
        captured(&lines, Level::ERROR)
            .iter()
            .any(|line| line.contains("Error in handle_bedrock_count_tokens: boom"))
    );
}

#[tokio::test]
async fn a_router_lookup_failure_is_a_500_processing_error() {
    let router = FakeRouter::failing_lookup();
    let catalog: &dyn BedrockRouter = &router;
    let tokens = FakeTokens::answering(json("{}"));
    let body = json_object(r#"{"model":"m"}"#);
    let response = handle_bedrock_count_tokens(&auth(AUTH), &body, Some(catalog), &tokens).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let answer = body_json(response).await;
    let message = answer["detail"]["error"].as_str().unwrap();
    assert!(message.starts_with("CountTokens processing error: "));
    assert!(message.contains("the catalog index points at row 0"));
    assert!(tokens.calls().is_empty());
}

#[tokio::test]
async fn the_model_required_error_passes_through_unchanged() {
    let tokens = FakeTokens::answering(json("{}"));
    let response =
        handle_bedrock_count_tokens(&auth(AUTH), &json_object("{}"), None, &tokens).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await,
        json(r#"{"detail": {"error": "Model is required in request body"}}"#)
    );
}
