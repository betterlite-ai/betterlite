use std::str;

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
    let agent: AgentResponse = serde_json::from_str(SUPPORT).unwrap();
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
    assert_eq!(status == StatusCode::FORBIDDEN, refused, "{status} {text}");
    assert_eq!(text.contains(REFUSAL), refused, "{text}");
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}
