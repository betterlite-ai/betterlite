use super::super::agent::AgentCompletion;
use super::generation;
use crate::messages_call::outcome::MessagesDispatch as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_provider::ollama_chat::ids::IdSource;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_http_fixture::error::FixtureError;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    FakePreCall, GEMINI_ANSWER, JSON_HEADERS, LOGGING, harness, installed, plain_body, upstream,
};

const AGENT_PATH: &str = "/v1beta/models/a2a/support:generateContent";
const SUPPORT: &str = r#"{"agent_id":"agent-1","agent_name":"support","agent_card_params":{"url":"http://127.0.0.1:1/a2a"}}"#;
const GRANTED: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-1"]}}"#;
const OTHER: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-2"]}}"#;
const REFUSAL: &str = "Agent 'support' is not allowed for your key/team";

// the pipeline hands the caller's key to the A2A gate over the shared agent registry
#[rstest]
#[case::denied(OTHER, true)]
#[case::granted(GRANTED, false)]
#[tokio::test]
async fn a2a_route_checks_the_callers_key(#[case] fields: &str, #[case] refused: bool) {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let fixture = upstream(
        "200 OK",
        &JSON_HEADERS,
        r#"{"jsonrpc":"2.0","id":"one","result":{"kind":"message","role":"agent","parts":[{"kind":"text","text":"agent-ok"}]}}"#,
    );
    let registration = SUPPORT.replace("127.0.0.1:1", &fixture.address.to_string());
    let agent: AgentResponse = serde_json::from_str(&registration).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let key =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap();
    let request = Request::post(AGENT_PATH)
        .header("content-type", "application/json")
        .extension(key)
        .body(Body::from(plain_body("")))
        .unwrap();
    let response = harness.router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = str::from_utf8(&body).unwrap();
    if refused {
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        assert!(matches!(fixture.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("agent-ok"), "{text}");
        let sent = fixture.finish().unwrap();
        assert_eq!(sent.line, "POST /a2a HTTP/1.1");
        assert!(sent.body.contains("message/send"), "{}", sent.body);
        assert!(sent.body.contains("hi"), "{}", sent.body);
    }
    assert_eq!(text.contains(REFUSAL), refused, "{text}");
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

struct FixedIds(AtomicUsize);

impl IdSource for FixedIds {
    fn next_id(&self) -> String {
        format!("test-{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

#[rstest]
#[case::camel("systemInstruction")]
#[case::snake("system_instruction")]
#[tokio::test]
async fn a2a_bridge_keeps_instructions_and_uses_supplied_ids(#[case] field: &str) {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let fixture = upstream(
        "200 OK",
        &JSON_HEADERS,
        r#"{"jsonrpc":"2.0","id":"test-0","result":{"kind":"message","role":"agent","parts":[{"kind":"text","text":"ok"}]}}"#,
    );
    let sdk = generation(&state, &Arc::new(FakePreCall::passing(LOGGING))).sdk_call;
    let bridge = AgentCompletion(sdk, Arc::new(FixedIds(AtomicUsize::new(0))));
    let extra = format!(
        r#","model":"a2a/support","api_base":"http://{}/a2a","{field}":{{"parts":[{{"text":"be concise"}}]}}"#,
        fixture.address
    );
    let data = serde_json::from_str(&plain_body(&extra)).unwrap();
    bridge.dispatch(data, None).await.unwrap();
    let sent = fixture.finish().unwrap();
    let request: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(request["id"], "test-0");
    let message = &request["params"]["message"];
    assert_eq!(message["messageId"], "test-1");
    assert_eq!(message["parts"][0]["text"], "system: be concise\nuser: hi");
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}
