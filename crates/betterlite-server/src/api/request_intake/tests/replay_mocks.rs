#![cfg(test)]

use betterlite_openai::chat::ChatRequest;
use rstest::rstest;

use super::harness::request_fixture;
use super::{facts, json, json_text, run_core};
use crate::api::request_intake::replay;

const MOCK_BODY: &str = r#"{"model":"g","messages":[],"mock_response":"mock-text","mock_tool_calls":[{"id":"tool-1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}"#;

#[rstest]
#[case::key(r#"{"metadata":{"allow_client_mock_response":true}}"#, true)]
#[case::team(r#"{"team_metadata":{"allow_client_mock_response":true}}"#, true)]
#[case::denied("{}", false)]
fn replay_preserves_authorized_mocks(#[case] principal: &str, #[case] allowed: bool) {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let result = run_core(&fixture, json(MOCK_BODY), facts(), principal);
    let original = ChatRequest::parse(MOCK_BODY.as_bytes()).expect("client chat request");
    let replayed = replay(&result, &original).expect("intake replay");
    if allowed {
        assert_eq!(
            replayed
                .passthrough
                .get("mock_response")
                .map(json_text)
                .as_deref(),
            Some("\"mock-text\"")
        );
        assert_eq!(
            replayed
                .passthrough
                .get("mock_tool_calls")
                .map(json_text)
                .as_deref(),
            Some(
                r#"[{"id":"tool-1","type":"function","function":{"name":"lookup","arguments":"{}"}}]"#
            )
        );
    } else {
        assert!(!replayed.passthrough.contains_key("mock_response"));
        assert!(!replayed.passthrough.contains_key("mock_tool_calls"));
    }
}
