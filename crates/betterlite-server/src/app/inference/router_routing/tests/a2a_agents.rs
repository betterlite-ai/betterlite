use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::{FACTS, call_failure, generic, installed, request};
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::app::inference::router_routing::{RouterRouting, RouterTarget};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting as _};
use crate::router_views::RouterViews;

const SUPPORT: &str = r#"{"agent_id":"agent-1","agent_name":"support","agent_card_params":{"url":"http://agent.example/a2a","name":"support","description":"answers"}}"#;
const SILENT: &str =
    r#"{"agent_id":"agent-3","agent_name":"silent","agent_card_params":{"name":"silent"}}"#;
const NULLED: &str =
    r#"{"agent_id":"agent-4","agent_name":"nulled","agent_card_params":{"url":null}}"#;
const GRANTED: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-1"]}}"#;
const OTHER: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-2"]}}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin","object_permission":{"object_permission_id":"perm","agents":["agent-2"]}}"#;
const OPEN: &str = r#"{"user_id":"bob"}"#;
const AGENT_URL: &str = "http://agent.example/a2a";

// the route's direct dispatch, which only records the data it was handed
#[derive(Default)]
struct Recording {
    seen: Mutex<Vec<JsonMap>>,
}

impl Recording {
    fn seen(&self) -> Vec<JsonMap> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl MessagesDispatch for Recording {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data);
        Ok(MessagesOutcome::Message {
            body: JsonMap::new(),
            hidden: JsonMap::new(),
        })
    }
}

fn key(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

// the shared registry holds the agents, and the routing reads it with the caller's key
fn agent_routing(fields: &str, bridge: &Arc<Recording>) -> RouterRouting {
    let state = installed(FACTS);
    for wire in [SUPPORT, SILENT, NULLED] {
        let agent: AgentResponse = serde_json::from_str(wire).unwrap();
        state.shared.agents.registry.register_agent(agent);
    }
    RouterRouting {
        route_type: "agenerate_content",
        views: RouterViews {
            handle: Arc::clone(&state.shared.router),
        },
        target: RouterTarget::Generic(generic(&state)),
        completion: None,
        agents: Some(AgentRoute {
            services: state.jwt_team_authorization.agents.clone(),
            key: Some(key(fields)),
            bridge: Arc::<Recording>::clone(bridge),
        }),
        single: None,
    }
}

#[rstest]
#[case::granted_by_name(GRANTED, "a2a/support")]
#[case::granted_by_id(GRANTED, "a2a/agent-1")]
#[case::proxy_admin(ADMIN, "a2a/support")]
#[case::unrestricted_key(OPEN, "a2a/support")]
#[tokio::test]
async fn a2a_allowed_key_dispatches_with_the_agent_url(#[case] fields: &str, #[case] model: &str) {
    let bridge = Arc::new(Recording::default());
    let routing = agent_routing(fields, &bridge);
    let answer = routing.a2a_agent(request(model)).await;
    assert!(matches!(answer, Some(Ok(MessagesOutcome::Message { .. }))));
    let seen = bridge.seen();
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(
        seen[0].get("api_base").and_then(JsonValue::as_str),
        Some(AGENT_URL)
    );
    assert_eq!(
        seen[0].get("model").and_then(JsonValue::as_str),
        Some(model)
    );
    assert!(seen[0].contains_key("contents"));
}

#[tokio::test]
async fn a2a_denied_key_is_refused_without_dispatch() {
    let bridge = Arc::new(Recording::default());
    let routing = agent_routing(OTHER, &bridge);
    let failure = call_failure(routing.a2a_agent(request("a2a/support")).await.unwrap());
    assert_eq!(failure.status, Some(403));
    assert_eq!(
        failure.message,
        "Agent 'support' is not allowed for your key/team. Contact proxy admin for access."
    );
    assert_eq!(failure.error_type, None);
    assert!(bridge.seen().is_empty());
}

// the gate runs before the url check, so the agent with no url is asked for by an admin
#[rstest]
#[case::unknown_agent(GRANTED, "a2a/missing")]
#[case::agent_without_a_url(ADMIN, "a2a/silent")]
#[case::agent_with_a_null_url(ADMIN, "a2a/nulled")]
#[tokio::test]
async fn a2a_agent_without_a_url_is_not_found(#[case] fields: &str, #[case] model: &str) {
    let bridge = Arc::new(Recording::default());
    let routing = agent_routing(fields, &bridge);
    let answer = routing.a2a_agent(request(model)).await;
    let Some(Err(MessagesCallError::NotFound(missing))) = answer else {
        panic!("the agent was not answered as not found");
    };
    assert!(missing.to_string().contains(model), "{missing}");
    assert!(bridge.seen().is_empty());
}

#[tokio::test]
async fn a2a_check_skips_a_model_outside_the_prefix() {
    let bridge = Arc::new(Recording::default());
    let routing = agent_routing(GRANTED, &bridge);
    assert!(routing.a2a_agent(request("primary")).await.is_none());
    assert!(bridge.seen().is_empty());
}
