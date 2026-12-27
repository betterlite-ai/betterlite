use axum::http::StatusCode;
use betterlite_a2a::completion_bridge::A2A_USER_API_KEY_HASH_PARAM;
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use rstest::rstest;

use super::support::{AGENT_ID, Harness, MESSAGE, PROVIDER_ONLY, agent, json, post, rpc};

#[tokio::test]
async fn invoke_wrong_jsonrpc_answers_32600() {
    let harness = Harness::with_agent();
    let body = r#"{"jsonrpc":"1.0","id":7,"method":"message/send"}"#;
    let (status, answer) = harness.answer(post(body, &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let expected = r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32600,"message":"Invalid Request: jsonrpc must be '2.0'"}}"#;
    assert_eq!(answer, json(expected));
    assert!(harness.seen().pre_calls.is_empty());
}

#[tokio::test]
async fn invoke_unknown_agent_answers_32000_with_404() {
    let harness = Harness::new(None);
    let (status, answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let expected = r#"{"jsonrpc":"2.0","id":"req-1","error":{"code":-32000,"message":"Agent 'agent-1' not found"}}"#;
    assert_eq!(answer, json(expected));
}

#[tokio::test]
async fn invoke_agent_without_url_answers_32000_with_500() {
    let harness = Harness::new(Some(agent(r#"{"name":"helper"}"#, "")));
    let (status, answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let expected = r#"{"jsonrpc":"2.0","id":"req-1","error":{"code":-32000,"message":"Agent 'agent-1' has no URL configured"}}"#;
    assert_eq!(answer, json(expected));
    assert!(harness.seen().pre_calls.is_empty());
}

#[tokio::test]
async fn invoke_provider_agent_needs_no_url_and_gets_the_key_hash() {
    let harness = Harness::new(Some(agent(r#"{"name":"helper"}"#, PROVIDER_ONLY)));
    let (status, _answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::OK);
    let seen = harness.seen();
    assert_eq!(seen.sends[0].api_base, None);
    let params = &seen.sends[0].litellm_params;
    assert_eq!(params["custom_llm_provider"], json(r#""langflow""#));
    assert!(
        params.contains_key(A2A_USER_API_KEY_HASH_PARAM),
        "{params:?}"
    );
}

#[rstest]
#[case::pascal_send("SendMessage", 1)]
#[case::wire_send("message/send", 1)]
#[case::pascal_get("GetTask", 0)]
#[tokio::test]
async fn invoke_maps_pascal_case_methods(#[case] method: &str, #[case] sends: usize) {
    let harness = Harness::new(Some(agent(r#"{"name":"helper"}"#, PROVIDER_ONLY)));
    let (status, _answer) = harness.answer(post(&rpc(method, MESSAGE), &[])).await;
    assert_ne!(status, StatusCode::BAD_REQUEST);
    assert_eq!(harness.seen().sends.len(), sends);
}

#[tokio::test]
async fn invoke_lifts_litellm_params_except_id_and_metadata() {
    let harness = Harness::with_agent();
    let params = r#"{"guardrails":["g1"],"metadata":{"k":"v"},"id":"p-1","message":{}}"#;
    harness.answer(post(&rpc("nope", params), &[])).await;
    let seen = harness.seen();
    let data = &seen.pre_calls[0].data;
    assert_eq!(data["guardrails"], json(r#"["g1"]"#));
    let expected = r#"{"metadata":{"k":"v"},"id":"p-1","message":{}}"#;
    assert_eq!(data["params"], json(expected));
}

#[tokio::test]
async fn invoke_prepares_the_request_as_asend_message() {
    let harness = Harness::with_agent();
    harness.answer(post(&rpc("nope", "{}"), &[])).await;
    let seen = harness.seen();
    let called = &seen.pre_calls[0];
    assert_eq!(called.route, "asend_message");
    assert_eq!(called.invoked_agent.as_deref(), Some(AGENT_ID));
    assert_eq!(called.data["model"], json(r#""a2a_agent/helper""#));
    assert_eq!(called.data["custom_llm_provider"], json(r#""a2a_agent""#));
    assert_eq!(called.data["agent_id"], json(r#""agent-1""#));
    let metadata =
        r#"{"agent_id":"agent-1","model_group":"a2a_agent/helper","model_info":{"id":"agent-1"}}"#;
    assert_eq!(called.data["metadata"], json(metadata));
}

#[tokio::test]
async fn invoke_merges_the_agent_guardrails_after_the_pre_call() {
    let extra = r#","litellm_params":{"guardrails":["agent-g","shared"]}"#;
    let harness = Harness::new(Some(agent(
        r#"{"name":"helper","url":"http://agent.test/a2a"}"#,
        extra,
    )));
    let message =
        r#""message":{"messageId":"m-1","role":"user","parts":[{"kind":"text","text":"hi"}]}"#;
    let params = format!(r#"{{"guardrails":["shared","own"],{message}}}"#);
    harness
        .answer(post(&rpc("message/send", &params), &[]))
        .await;
    let seen = harness.seen();
    assert_eq!(
        seen.pre_calls[0].data["guardrails"],
        json(r#"["shared","own"]"#)
    );
    let merged = json(r#"["shared","own","agent-g"]"#);
    assert_eq!(seen.success_data[0]["guardrails"], merged);
}

async fn forwarded_headers() -> HeaderPairs {
    let extra = r#","extra_headers":["X-Tenant"],"static_headers":{"X-Static":"s"}"#;
    let harness = Harness::new(Some(agent(
        r#"{"name":"helper","url":"http://agent.test/a2a"}"#,
        extra,
    )));
    let headers = [
        ("x-tenant", "t-1"),
        ("x-a2a-helper-token", "tok"),
        ("x-a2a-agent-1-trace", "tr"),
        ("x-other", "no"),
    ];
    let (status, _answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &headers))
        .await;
    assert_eq!(status, StatusCode::OK);
    let seen = harness.seen();
    seen.sends[0].headers.clone().unwrap_or_default()
}

#[rstest]
#[case::extra_header("X-Tenant", "t-1")]
#[case::name_prefix("token", "tok")]
#[case::id_prefix("trace", "tr")]
#[case::static_header("X-Static", "s")]
#[case::caller_user("X-LiteLLM-User-Id", "user-1")]
#[case::caller_team("X-LiteLLM-Team-Id", "team-1")]
#[tokio::test]
async fn invoke_forwards_the_agent_and_caller_headers(#[case] name: &str, #[case] value: &str) {
    let forwarded = forwarded_headers().await;
    let pair = (name.to_owned(), value.to_owned());
    assert!(
        forwarded.contains(&pair),
        "{name} missing from {forwarded:?}"
    );
}

#[tokio::test]
async fn invoke_drops_headers_the_agent_did_not_ask_for() {
    let forwarded = forwarded_headers().await;
    assert!(
        !forwarded.iter().any(|(name, _value)| name == "x-other"),
        "{forwarded:?}"
    );
}
