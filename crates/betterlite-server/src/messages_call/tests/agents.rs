#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use rstest::rstest;

use super::{
    FakeDispatch, FakeRouting, Flag, dispatch_port, object, routing_port, routing_with_groups, text,
};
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
