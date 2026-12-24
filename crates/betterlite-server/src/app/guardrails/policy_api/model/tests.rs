#![cfg(test)]

use std::sync::Arc;

use betterlite_server_ops::policy_template_routes::model::CompetitorModelClient as _;
use rstest::rstest;

use super::{AsyncAnswer, RouterCompetitorClient, RouterPortError, completion_text, delta};

#[tokio::test]
async fn completion_reports_missing_router_before_setup_failure() {
    let client = RouterCompetitorClient {
        router: Arc::default(),
        completion: Err(Arc::new(RouterPortError::MissingTokenLimits)),
    };
    let error = client.complete("chat", "names", 0.3_f64).await.unwrap_err();
    assert_eq!(error.message, "LLM router not initialized");
}

#[test]
fn projects_only_the_first_delta() {
    let chunk = serde_json::from_str(
        r#"{"choices":[{"delta":{"content":"first"}},{"delta":{"content":"second"}}]}"#,
    )
    .unwrap();
    assert_eq!(delta(chunk).unwrap(), "first");
}

#[test]
fn role_only_delta_is_empty() {
    let role = serde_json::from_str(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#).unwrap();
    assert_eq!(delta(role).unwrap(), "");
}

#[rstest]
#[case::text(r#"{"role":"assistant","content":"first"}"#, "first")]
#[case::missing(r#"{"role":"assistant"}"#, "")]
#[case::null(r#"{"role":"assistant","content":null}"#, "")]
#[tokio::test]
async fn projects_first_message(#[case] message: &str, #[case] expected: &str) {
    let response = serde_json::from_str(&format!(
        r#"{{"id":"chat","object":"chat.completion","created":1,"model":"chat","choices":[
            {{"index":0,"message":{message}}},
            {{"index":1,"message":{{"role":"assistant","content":"ignored"}}}}
        ]}}"#,
    ))
    .unwrap();
    let text = completion_text(AsyncAnswer::Response(response))
        .await
        .unwrap();
    assert_eq!(text, expected);
}
