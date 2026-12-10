#![cfg(test)]

use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;

use super::policy_agent;

const GUARDED: &str = r#"{"agent_id":"agent-1","agent_name":"writer","agent_card_params":{},"kill_switch":{"url":"https://hooks.example.com/stop","auth":{"type":"bearer","token":"secret-token"}}}"#;
const PLAIN: &str = r#"{"agent_id":"agent-1","agent_name":"writer","agent_card_params":{}}"#;

fn agent(fields: &str) -> AgentResponse {
    serde_json::from_str(fields).unwrap()
}

#[test]
fn the_registry_record_carries_the_agent_fields_and_the_kill_switch_secret() {
    let policy = policy_agent(&agent(GUARDED)).unwrap();
    assert_eq!(policy.agent_id, "agent-1");
    assert_eq!(policy.agent_name, "writer");
    assert!(policy.kill_switch.is_some());
    let value = serde_json::to_value(&policy).unwrap();
    assert_eq!(
        value
            .pointer("/kill_switch/url")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "https://hooks.example.com/stop"
    );
    assert_eq!(
        value
            .pointer("/kill_switch/auth/token")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "secret-token"
    );
}

#[test]
fn an_agent_without_a_kill_switch_keeps_none() {
    let policy = policy_agent(&agent(PLAIN)).unwrap();
    assert!(policy.kill_switch.is_none());
}
