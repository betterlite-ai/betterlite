use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{
    DispatchReply, FakeHooks, FakeRouting, harness_with, hidden, message_body, messages_body,
    new_events, request, send, settings,
};
use crate::auth_context::testing::caller_through_key_stage;

#[rstest]
#[case::by_name("support", "agent-1", StatusCode::OK)]
#[case::by_id("agent-1", "agent-1", StatusCode::OK)]
#[case::denied("support", "other", StatusCode::FORBIDDEN)]
#[case::unknown("missing", "agent-1", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn messages_agent_access(
    #[case] agent: &str,
    #[case] grant: &str,
    #[case] status: StatusCode,
) {
    let events = new_events();
    let harness = harness_with(
        DispatchReply::Message {
            body: message_body("support"),
            hidden: hidden(),
        },
        FakeHooks::passthrough(Arc::clone(&events)),
        settings(&events),
        Some(Arc::new(FakeRouting { recognized: false })),
        None,
    );
    let row = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"support","agent_card_params":{"url":"https://agent.example/send"}}"#,
    ).unwrap();
    harness.server.shared.agents.registry.register_agent(row);
    let mut data = messages_body(None);
    data.insert(
        "model".to_owned(),
        JsonValue::String(format!("a2a/{agent}")),
    );
    let caller = caller_through_key_stage(&format!(
        r#"{{"object_permission":{{"object_permission_id":"permission","agents":["{grant}"]}}}}"#
    ));
    let mut asked = request(Method::POST, "/v1/messages", Some(&data), false);
    asked.extensions_mut().insert(caller);
    let answer = send(&harness.router(), asked).await;
    assert_eq!(answer.status, status, "{}", answer.text());
    let calls = harness.dispatch.calls();
    if status == StatusCode::OK {
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["api_base"], "https://agent.example/send");
        assert_eq!(calls[0]["model"], format!("a2a/{agent}"));
        assert_eq!(harness.dispatch.states(), [Some("call_fixed".to_owned())]);
    } else {
        assert!(calls.is_empty());
    }
}
