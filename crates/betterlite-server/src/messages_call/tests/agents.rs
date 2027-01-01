#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use rstest::rstest;

use super::user_config::FakeUserConfig;
use super::{
    FakeDispatch, FakeRouting, Flag, dispatch_port, empty_routing, input, object, routing_port,
    routing_with_groups, text,
};
use crate::messages_call::plan::{MessagesRoute, RouteFlag, plan_messages_route, route_input};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};

fn routed_steps(
    route_type: &'static str,
    dispatch: &Arc<FakeDispatch>,
    routing: &Arc<FakeRouting>,
) -> MessagesCallSteps {
    MessagesCallSteps::new(
        route_type,
        MessagesCallParts {
            dispatch: dispatch_port(Arc::clone(dispatch)),
            routing: Some(routing_port(Arc::clone(routing))),
            read_through: None,
            mock: MockTestingParams { allowed: false },
            user_model: None,
            user_config: Arc::new(FakeUserConfig::default()),
        },
    )
}

#[rstest]
#[case::create("acreate_agent", true)]
#[case::list("alist_agents", true)]
#[case::get("aget_agent", true)]
#[case::delete("adelete_agent", true)]
#[case::versions("alist_agent_versions", true)]
#[case::messages("anthropic_messages", false)]
#[tokio::test]
async fn agent_route_types_skip_model_routing(
    #[case] route_type: &'static str,
    #[case] skips: bool,
) {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["gemini-group"]));
    let steps = routed_steps(route_type, &dispatch, &routing);
    let answer = steps
        .call(object(&[("name", text("agents/helper"))]), false, None)
        .await;
    assert_eq!(answer.is_ok(), skips);
    assert_eq!(
        matches!(answer, Err(MessagesCallError::MissingModel)),
        !skips
    );
    assert_eq!(dispatch.calls.lock().unwrap().len(), usize::from(skips));
    assert!(routing.router_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_fully_blocked_model_refuses_an_agent_route_before_its_call() {
    let dispatch = Arc::new(FakeDispatch::default());
    let mut blocked = routing_with_groups(&["gemini-group"]);
    blocked.blocked = Flag(true);
    let routing = Arc::new(blocked);
    let steps = routed_steps("acreate_agent", &dispatch, &routing);
    let answer = steps
        .call(object(&[("model", text("gemini-group"))]), false, None)
        .await;
    assert!(matches!(answer, Err(MessagesCallError::Blocked)));
    assert!(dispatch.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_agent_route_with_an_api_key_runs_its_call_past_the_router() {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["gemini-group"]));
    let steps = routed_steps("aget_agent", &dispatch, &routing);
    steps
        .call(object(&[("api_key", text("studio-key"))]), false, None)
        .await
        .unwrap();
    assert_eq!(dispatch.calls.lock().unwrap().len(), 1);
    assert!(routing.router_calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::generate("agenerate_content", true)]
#[case::stream("agenerate_content_stream", true)]
#[case::vector_store_create("avector_store_file_create", false)]
fn only_the_registry_routes_mark_an_a2a_model_for_the_agent_check(
    #[case] route_type: &str,
    #[case] gated: bool,
) {
    let data = object(&[("model", text("a2a/agent")), ("api_key", text("own-key"))]);
    let routed = route_input(route_type, &data, false, None);
    assert_eq!(routed.agent_model, RouteFlag(gated));
}

#[test]
fn a_marked_a2a_model_takes_the_agent_branch_before_its_own_key_and_without_a_router() {
    let mut marked = input(Some("a2a/agent"), true);
    marked.has_api_key_or_base = RouteFlag(true);
    marked.has_override = RouteFlag(true);
    marked.agent_model = RouteFlag(true);
    let routing = empty_routing();
    assert_eq!(
        plan_messages_route(&marked, Some(&routing)),
        MessagesRoute::A2aAgent
    );
    assert_eq!(plan_messages_route(&marked, None), MessagesRoute::A2aAgent);
}

#[tokio::test]
async fn a_generate_content_agent_call_with_its_own_key_meets_the_agent_check() {
    let dispatch = Arc::new(FakeDispatch::default());
    let mut fake = routing_with_groups(&["gemini-group"]);
    fake.a2a = Flag(true);
    let routing = Arc::new(fake);
    let steps = routed_steps("agenerate_content", &dispatch, &routing);
    let data = object(&[("model", text("a2a/agent")), ("api_key", text("own-key"))]);
    steps.call(data, false, None).await.unwrap();
    assert_eq!(routing.a2a_calls.lock().unwrap().len(), 1);
    assert!(dispatch.calls.lock().unwrap().is_empty());
    assert!(routing.router_calls.lock().unwrap().is_empty());
}
