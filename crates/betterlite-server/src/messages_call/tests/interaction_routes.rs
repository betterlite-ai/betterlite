#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::user_config::FakeUserConfig;
use super::{
    FakeDispatch, FakeRouting, Flag, MessagesCallError, MessagesCallParts, MessagesCallSteps,
    dispatch_port, object, routing_port, routing_with_groups, text,
};
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};

fn steps_for(
    route_type: &'static str,
    dispatch: &Arc<FakeDispatch>,
    routing: Option<&Arc<FakeRouting>>,
    user_model: Option<&str>,
) -> MessagesCallSteps {
    MessagesCallSteps::new(
        route_type,
        MessagesCallParts {
            dispatch: dispatch_port(Arc::clone(dispatch)),
            routing: routing.map(|port| routing_port(Arc::clone(port))),
            read_through: None,
            mock: MockTestingParams { allowed: false },
            user_model: user_model.map(str::to_owned),
            user_config: Arc::new(FakeUserConfig::default()),
        },
    )
}

fn body(model: Option<&str>) -> JsonMap {
    let mut data = object(&[("custom_llm_provider", text("gemini"))]);
    if let Some(name) = model {
        data.insert("model".to_owned(), text(name));
    }
    data
}

#[rstest]
#[case::create("acreate_interaction")]
#[case::get("aget_interaction")]
#[case::delete("adelete_interaction")]
#[case::cancel("acancel_interaction")]
#[tokio::test]
async fn an_interaction_without_a_model_goes_to_the_router(#[case] route_type: &'static str) {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["gemini-group"]));
    steps_for(route_type, &dispatch, Some(&routing), None)
        .call(body(None), false, None)
        .await
        .unwrap();
    assert!(dispatch.calls.lock().unwrap().is_empty());
    let routed = routing.router_calls.lock().unwrap();
    assert_eq!(routed.len(), 1);
    assert!(!routed[0].1);
}

#[rstest]
#[case::group(Some("gemini-group"))]
#[case::unknown(Some("mystery"))]
#[case::empty(Some(""))]
#[tokio::test]
async fn an_interaction_reaches_the_router_before_its_model_is_read(#[case] model: Option<&str>) {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["gemini-group"]));
    steps_for("acreate_interaction", &dispatch, Some(&routing), None)
        .call(body(model), false, None)
        .await
        .unwrap();
    assert!(dispatch.calls.lock().unwrap().is_empty());
    let routed = routing.router_calls.lock().unwrap();
    assert_eq!(routed.len(), 1);
    assert!(!routed[0].1);
    assert_eq!(routed[0].0.get("model"), model.map(text).as_ref());
}

#[rstest]
#[case::create("acreate_interaction")]
#[case::get("aget_interaction")]
#[tokio::test]
async fn a_team_alias_does_not_rename_the_interaction_model(#[case] route_type: &'static str) {
    let mut fake = routing_with_groups(&["gemini-group"]);
    fake.team_model = Some("team-deployment".to_owned());
    let routing = Arc::new(fake);
    let dispatch = Arc::new(FakeDispatch::default());
    let mut data = body(Some("gemini-group"));
    data.insert(
        "metadata".to_owned(),
        JsonValue::Object(object(&[("user_api_key_team_id", text("team-a"))])),
    );
    steps_for(route_type, &dispatch, Some(&routing), None)
        .call(data, false, None)
        .await
        .unwrap();
    assert!(routing.team_queries.lock().unwrap().is_empty());
    let routed = routing.router_calls.lock().unwrap();
    assert_eq!(routed[0].0.get("model"), Some(&text("gemini-group")));
}

#[rstest]
#[case::create("acreate_interaction")]
#[case::cancel("acancel_interaction")]
#[tokio::test]
async fn a_blocked_model_answers_blocked_first(#[case] route_type: &'static str) {
    let mut fake = routing_with_groups(&["gemini-group"]);
    fake.blocked = Flag(true);
    let routing = Arc::new(fake);
    let dispatch = Arc::new(FakeDispatch::default());
    let result = steps_for(route_type, &dispatch, Some(&routing), None)
        .call(body(Some("gemini-group")), false, None)
        .await;
    assert!(matches!(result, Err(MessagesCallError::Blocked)));
    assert!(routing.router_calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::create("acreate_interaction", "/interactions")]
#[case::get("aget_interaction", "/interactions/{interaction_id}")]
#[case::delete("adelete_interaction", "/interactions/{interaction_id}")]
#[case::cancel("acancel_interaction", "/interactions/{interaction_id}/cancel")]
#[tokio::test]
async fn without_a_router_an_interaction_is_not_found(
    #[case] route_type: &'static str,
    #[case] endpoint: &str,
) {
    let dispatch = Arc::new(FakeDispatch::default());
    let Err(error) = steps_for(route_type, &dispatch, None, None)
        .call(body(None), false, None)
        .await
    else {
        panic!("no router and no user_model is refused");
    };
    assert_eq!(error.status(), 400);
    let detail = error.http_detail().unwrap().to_string();
    assert!(detail.contains(endpoint), "{detail}");
    assert!(dispatch.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_a_router_a_user_model_runs_the_call_directly() {
    let dispatch = Arc::new(FakeDispatch::default());
    steps_for(
        "acreate_interaction",
        &dispatch,
        None,
        Some("gemini-2.5-flash"),
    )
    .call(body(None), false, None)
    .await
    .unwrap();
    assert_eq!(dispatch.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_agent_create_still_runs_the_dispatch() {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["gemini-group"]));
    steps_for("acreate_agent", &dispatch, Some(&routing), None)
        .call(body(None), false, None)
        .await
        .unwrap();
    assert_eq!(dispatch.calls.lock().unwrap().len(), 1);
    assert!(routing.router_calls.lock().unwrap().is_empty());
}

#[test]
fn an_anthropic_messages_call_without_a_model_is_still_missing_it() {
    let routing = routing_with_groups(&["gemini-group"]);
    let input = route_input("anthropic_messages", &body(None), false, None);
    assert_eq!(
        plan_messages_route(&input, Some(&routing)),
        MessagesRoute::MissingModel
    );
}
