#![cfg(test)]

use std::sync::Arc;

use betterlite_server_ops::policy_template_routes::model::CompetitorModelClient as _;

use super::{RouterCompetitorClient, RouterPortError, delta};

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
