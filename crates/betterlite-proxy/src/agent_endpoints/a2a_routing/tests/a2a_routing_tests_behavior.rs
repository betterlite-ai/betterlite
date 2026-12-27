use std::future::{Future, ready};
use std::sync::Mutex;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use rstest::rstest;

use crate::agent_endpoints::a2a_routing::error::RoutingError;
use crate::agent_endpoints::a2a_routing::ports::{AgentLookup, CompletionBridge, InvocationGate};
use crate::agent_endpoints::a2a_routing::{A2aModelRequest, RoutingAuth, route_a2a_model};

const AGENT_URL: &str = "http://agent.test/a2a";
const BRIDGE_ANSWER: &str = "bridge answer";

#[derive(Debug, thiserror::Error)]
#[error("the registry is down")]
struct RegistryDown;

struct FakeLookup {
    agents: Vec<AgentResponse>,
    down: bool,
    asked: Mutex<Vec<String>>,
}

impl AgentLookup for FakeLookup {
    type Failure = RegistryDown;

    fn get(
        &self,
        id_or_name: &str,
    ) -> impl Future<Output = Result<Option<AgentResponse>, RegistryDown>> + Send {
        self.asked.lock().unwrap().push(id_or_name.to_owned());
        let found = self
            .agents
            .iter()
            .find(|agent| agent.agent_id == id_or_name || agent.agent_name == id_or_name)
            .cloned();
        ready(if self.down {
            Err(RegistryDown)
        } else {
            Ok(found)
        })
    }
}

struct FakeGate {
    allows: bool,
    asked: Mutex<Vec<(String, Option<String>)>>,
}

impl InvocationGate for FakeGate {
    type Key = String;

    fn is_allowed(
        &self,
        agent_id: &str,
        auth: Option<&RoutingAuth<String>>,
    ) -> impl Future<Output = bool> + Send {
        self.asked
            .lock()
            .unwrap()
            .push((agent_id.to_owned(), auth.map(|caller| caller.key.clone())));
        ready(self.allows)
    }
}

#[derive(Default)]
struct FakeBridge {
    calls: Mutex<Vec<(String, JsonObject)>>,
}

impl CompletionBridge for FakeBridge {
    type Output = &'static str;

    fn call(
        &self,
        route_type: &str,
        data: JsonObject,
    ) -> impl Future<Output = &'static str> + Send {
        self.calls
            .lock()
            .unwrap()
            .push((route_type.to_owned(), data));
        ready(BRIDGE_ANSWER)
    }
}

fn json(text: &str) -> AgentJson {
    serde_json::from_str(text).unwrap()
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn agent(identity_managed: bool, card: &str) -> AgentResponse {
    serde_json::from_str(&format!(
        r#"{{"agent_id":"agent-1","agent_name":"helper","identity_managed":{identity_managed},"agent_card_params":{card}}}"#
    ))
    .unwrap()
}

fn lookup(agents: Vec<AgentResponse>) -> FakeLookup {
    FakeLookup {
        agents,
        down: false,
        asked: Mutex::new(Vec::new()),
    }
}

fn gate(allows: bool) -> FakeGate {
    FakeGate {
        allows,
        asked: Mutex::new(Vec::new()),
    }
}

fn served() -> FakeLookup {
    lookup(vec![agent(false, &format!(r#"{{"url":"{AGENT_URL}"}}"#))])
}

fn key_auth(is_proxy_admin: bool) -> RoutingAuth<String> {
    RoutingAuth {
        is_proxy_admin,
        key: "key-1".to_owned(),
    }
}

fn request(model: &str, auth: Option<RoutingAuth<String>>) -> A2aModelRequest<String> {
    A2aModelRequest {
        model: json(model),
        route_type: "acompletion".to_owned(),
        data: object(&format!(r#"{{"model":{model},"messages":[]}}"#)),
        auth,
    }
}

#[rstest]
#[case::plain_model(r#""gpt-4o""#)]
#[case::prefix_without_slash(r#""a2a""#)]
#[case::other_case_prefix(r#""A2A/helper""#)]
#[case::prefix_later_in_the_name(r#""openai/a2a/helper""#)]
#[case::number("7")]
#[case::null("null")]
#[tokio::test]
async fn route_a2a_model_answers_none_for_other_models_and_calls_nothing(#[case] model: &str) {
    let registry = served();
    let refusing = gate(false);
    let bridge = FakeBridge::default();
    let routed = route_a2a_model(
        &registry,
        &refusing,
        &bridge,
        request(model, Some(key_auth(false))),
    )
    .await
    .unwrap();
    assert!(routed.is_none());
    assert!(registry.asked.lock().unwrap().is_empty());
    assert!(refusing.asked.lock().unwrap().is_empty());
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::mapped_route("acompletion", "/chat/completions")]
#[case::unmapped_route("arealtime_session", "arealtime_session")]
#[tokio::test]
async fn route_a2a_model_fails_with_model_not_found_for_an_unknown_agent(
    #[case] route_type: &str,
    #[case] route: &str,
) {
    let registry = lookup(Vec::new());
    let bridge = FakeBridge::default();
    let mut unknown = request(r#""a2a/ghost""#, Some(key_auth(true)));
    unknown.route_type = route_type.to_owned();
    let error = route_a2a_model(&registry, &gate(true), &bridge, unknown)
        .await
        .unwrap_err();
    let RoutingError::ModelNotFound(not_found) = error else {
        panic!("expected ModelNotFound, got {error:?}");
    };
    assert!(
        not_found.detail.error.starts_with(&format!(
            "{route}: Invalid model name passed in model=a2a/ghost. "
        )),
        "{}",
        not_found.detail.error
    );
    assert!(!not_found.retryable_with_model_read_through);
    assert_eq!(*registry.asked.lock().unwrap(), vec!["ghost".to_owned()]);
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn route_a2a_model_fails_with_model_not_found_for_an_agent_without_a_url() {
    let registry = lookup(vec![agent(false, r#"{"name":"helper"}"#)]);
    let bridge = FakeBridge::default();
    let error = route_a2a_model(
        &registry,
        &gate(true),
        &bridge,
        request(r#""a2a/helper""#, None),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RoutingError::ModelNotFound(_)), "{error:?}");
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn route_a2a_model_keeps_a_failed_registry_lookup() {
    let mut registry = served();
    registry.down = true;
    let error = route_a2a_model(
        &registry,
        &gate(true),
        &FakeBridge::default(),
        request(r#""a2a/helper""#, None),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RoutingError::Lookup { .. }), "{error:?}");
}

#[rstest]
#[case::caller_without_admin(Some(key_auth(false)))]
#[case::no_key(None)]
#[tokio::test]
async fn route_a2a_model_refuses_an_agent_the_gate_refuses(
    #[case] auth: Option<RoutingAuth<String>>,
) {
    let refusing = gate(false);
    let bridge = FakeBridge::default();
    let error = route_a2a_model(
        &served(),
        &refusing,
        &bridge,
        request(r#""a2a/helper""#, auth),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Agent 'helper' is not allowed for your key/team. Contact proxy admin for access."
    );
    assert!(matches!(error, RoutingError::Forbidden { agent_name } if agent_name == "helper"));
    assert_eq!(refusing.asked.lock().unwrap().len(), 1);
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::admin_skips_the_gate(false, Some(key_auth(true)), 0)]
#[case::admin_of_a_managed_agent(true, Some(key_auth(true)), 1)]
#[case::caller_without_admin(false, Some(key_auth(false)), 1)]
#[case::no_key(false, None, 1)]
#[tokio::test]
async fn route_a2a_model_asks_the_gate_unless_a_proxy_admin_calls_an_unmanaged_agent(
    #[case] identity_managed: bool,
    #[case] auth: Option<RoutingAuth<String>>,
    #[case] gate_calls: usize,
) {
    let registry = lookup(vec![agent(
        identity_managed,
        &format!(r#"{{"url":"{AGENT_URL}"}}"#),
    )]);
    let allowing = gate(true);
    let caller_key = auth.as_ref().map(|caller| caller.key.clone());
    let routed = route_a2a_model(
        &registry,
        &allowing,
        &FakeBridge::default(),
        request(r#""a2a/helper""#, auth),
    )
    .await
    .unwrap();
    assert_eq!(routed, Some(BRIDGE_ANSWER));
    let asked = allowing.asked.lock().unwrap();
    assert_eq!(asked.len(), gate_calls);
    assert!(
        asked
            .iter()
            .all(|(agent_id, key)| agent_id == "agent-1" && *key == caller_key)
    );
}

#[tokio::test]
async fn route_a2a_model_sets_the_agent_url_as_api_base_and_answers_with_the_bridge() {
    let registry = served();
    let bridge = FakeBridge::default();
    let routed = route_a2a_model(
        &registry,
        &gate(true),
        &bridge,
        request(r#""a2a/helper""#, Some(key_auth(false))),
    )
    .await
    .unwrap();
    assert_eq!(routed, Some(BRIDGE_ANSWER));
    assert_eq!(*registry.asked.lock().unwrap(), vec!["helper".to_owned()]);
    let expected = object(&format!(
        r#"{{"model":"a2a/helper","messages":[],"api_base":"{AGENT_URL}"}}"#
    ));
    assert_eq!(
        *bridge.calls.lock().unwrap(),
        vec![("acompletion".to_owned(), expected)]
    );
}

#[tokio::test]
async fn route_a2a_model_replaces_an_api_base_the_caller_sent() {
    let bridge = FakeBridge::default();
    let mut routed_request = request(r#""a2a/helper""#, Some(key_auth(true)));
    routed_request
        .data
        .insert("api_base".to_owned(), json(r#""http://caller.test""#));
    route_a2a_model(&served(), &gate(true), &bridge, routed_request)
        .await
        .unwrap();
    let calls = bridge.calls.lock().unwrap();
    let sent = calls
        .first()
        .map(|(_route, data)| data.get("api_base").cloned());
    assert_eq!(sent, Some(Some(json(&format!(r#""{AGENT_URL}""#)))));
}
