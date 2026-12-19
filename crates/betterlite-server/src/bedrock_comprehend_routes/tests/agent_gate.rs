use axum::http::StatusCode;
use rstest::rstest;

use super::support::{Harness, assert_detail, request, send};

const DISABLED_DETAIL: &str = "bedrock-agent-runtime pass-through is disabled on this proxy.";
const DISABLED_ON: &str = r#"{"disable_bedrock_agent_runtime_passthrough": true}"#;

#[tokio::test]
async fn agent_gate_disabled_answers_403_with_the_message() {
    let harness = Harness::with(&[("AWS_REGION_NAME", "us-west-2")], DISABLED_ON, None);
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_detail(response, StatusCode::FORBIDDEN, DISABLED_DETAIL).await;
    assert!(harness.routes.seen().is_empty());
    assert!(harness.credentials.regions().is_empty());
}

#[tokio::test]
async fn agent_gate_the_string_true_disables_after_trimming_and_lowercasing() {
    let settings = r#"{"disable_bedrock_agent_runtime_passthrough": " TRUE "}"#;
    let harness = Harness::with(&[("AWS_REGION_NAME", "us-west-2")], settings, None);
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_detail(response, StatusCode::FORBIDDEN, DISABLED_DETAIL).await;
}

#[tokio::test]
async fn agent_gate_a_false_setting_lets_the_agent_route_through() {
    let settings = r#"{"disable_bedrock_agent_runtime_passthrough": false}"#;
    let harness = Harness::with(&[("AWS_REGION_NAME", "us-west-2")], settings, None);
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.routes.seen().len(), 1);
}

#[rstest]
#[case("/bedrock/agents/x")]
#[case("/bedrock/knowledgebases/x")]
#[case("/bedrock/flows/x")]
#[case("/bedrock/retrieveAndGenerate/x")]
#[case("/bedrock/rerank/x")]
#[case("/bedrock/generateQuery/x")]
#[case("/bedrock/optimize-prompt/x")]
#[tokio::test]
async fn agent_gate_covers_every_agent_runtime_fragment(#[case] endpoint: &str) {
    let harness = Harness::with(&[("AWS_REGION_NAME", "us-west-2")], DISABLED_ON, None);
    let response = send(&harness.app, request("POST", endpoint, "{}")).await;
    assert_detail(response, StatusCode::FORBIDDEN, DISABLED_DETAIL).await;
}
