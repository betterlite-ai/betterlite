use axum::http::StatusCode;

use super::super::bedrock::{agent_runtime_base, agent_target};
use super::support::{Harness, request, send};

const WEST_URL: &str = "https://bedrock-agent-runtime.us-west-2.amazonaws.com";

#[test]
fn agent_url_base_renders_a_missing_region_as_the_text_none() {
    assert_eq!(
        agent_runtime_base(None),
        "https://bedrock-agent-runtime.None.amazonaws.com"
    );
    assert_eq!(
        agent_runtime_base(Some("us-west-2")),
        "https://bedrock-agent-runtime.us-west-2.amazonaws.com"
    );
}

#[test]
fn agent_url_target_joins_the_endpoint_path_under_the_region_host() {
    let target = agent_target("agents/kb/invoke", Some("us-west-2")).unwrap();
    assert_eq!(target.url, format!("{WEST_URL}/agents/kb/invoke"));
    assert!(!target.streaming);
}

#[test]
fn agent_url_target_lowercases_the_none_region_host_as_httpx_does() {
    let target = agent_target("agents/x", None).unwrap();
    assert_eq!(
        target.url,
        "https://bedrock-agent-runtime.none.amazonaws.com/agents/x"
    );
}

#[test]
fn agent_url_target_drops_a_query_or_fragment_in_the_endpoint() {
    let query = agent_target("agents/x?trace=1", Some("us-west-2")).unwrap();
    assert_eq!(query.url, format!("{WEST_URL}/agents/x"));
    let fragment = agent_target("agents/x#frag", Some("us-west-2")).unwrap();
    assert_eq!(fragment.url, format!("{WEST_URL}/agents/x"));
}

#[test]
fn agent_url_target_uses_the_partition_dns_suffix() {
    let target = agent_target("agents/x", Some("cn-north-1")).unwrap();
    assert_eq!(
        target.url,
        "https://bedrock-agent-runtime.cn-north-1.amazonaws.com.cn/agents/x"
    );
}

#[tokio::test]
async fn agent_url_reads_only_aws_region_name() {
    let harness = Harness::with(
        &[
            ("AWS_REGION", "us-east-1"),
            ("AWS_DEFAULT_REGION", "eu-west-1"),
        ],
        "{}",
        None,
    );
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.routes.seen().is_empty());
    assert_eq!(harness.credentials.regions(), vec![None]);
}

#[tokio::test]
async fn agent_url_an_empty_aws_region_name_counts_as_unset() {
    let harness = Harness::with(
        &[("AWS_REGION_NAME", ""), ("AWS_REGION", "us-east-1")],
        "{}",
        None,
    );
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.credentials.regions(), vec![None]);
}

#[tokio::test]
async fn agent_url_aws_region_name_reaches_the_signed_target() {
    let harness = Harness::with(
        &[
            ("AWS_REGION_NAME", "eu-central-1"),
            ("AWS_REGION", "us-east-1"),
        ],
        "{}",
        None,
    );
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    assert_eq!(
        seen[0].target,
        "https://bedrock-agent-runtime.eu-central-1.amazonaws.com/agents/x"
    );
    // AWS_REGION_NAME reaches the signer through the target, never the credential lookup
    assert_eq!(harness.credentials.regions(), vec![None]);
}

#[tokio::test]
async fn agent_url_a_missing_region_answers_500_not_400() {
    let harness = Harness::new();
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
