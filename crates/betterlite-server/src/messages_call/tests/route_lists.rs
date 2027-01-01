#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::user_config::FakeUserConfig;
use super::{
    FakeDispatch, FakeRouting, Flag, MessagesCallError, MessagesCallParts, MessagesCallSteps,
    dispatch_port, names, object, routing_port, routing_with_groups, text,
};
use crate::route_read_through::ModelNotFoundCause as _;

fn steps_for(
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

fn body(model: Option<JsonValue>) -> JsonMap {
    let mut data = object(&[("vector_store_id", text("vs_a"))]);
    if let Some(value) = model {
        data.insert("model".to_owned(), value);
    }
    data
}

async fn routed(
    route_type: &'static str,
    routing: FakeRouting,
    model: Option<JsonValue>,
) -> (usize, Vec<bool>) {
    let dispatch = Arc::new(FakeDispatch::default());
    let port = Arc::new(routing);
    steps_for(route_type, &dispatch, &port)
        .call(body(model), false, None)
        .await
        .unwrap();
    let direct = dispatch.calls.lock().unwrap().len();
    let flags = port
        .router_calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, specific)| *specific)
        .collect();
    (direct, flags)
}

#[rstest]
#[case::content_null("avector_store_file_content", Some(JsonValue::Null))]
#[case::delete_empty("avector_store_file_delete", Some(text("")))]
#[case::list_absent("avector_store_file_list", None)]
#[case::list_null("avector_store_file_list", Some(JsonValue::Null))]
#[case::list_empty("avector_store_file_list", Some(text("")))]
#[case::retrieve_absent("avector_store_file_retrieve", None)]
#[case::retrieve_null("avector_store_file_retrieve", Some(JsonValue::Null))]
#[case::retrieve_empty("avector_store_file_retrieve", Some(text("")))]
#[tokio::test]
async fn a_read_without_a_model_goes_straight_to_the_sdk(
    #[case] route_type: &'static str,
    #[case] model: Option<JsonValue>,
) {
    let (direct, router) = routed(route_type, routing_with_groups(&["vs-group"]), model).await;
    assert_eq!(direct, 1);
    assert!(router.is_empty());
}

#[rstest]
#[case::content_unknown("avector_store_file_content", text("mystery"))]
#[case::delete_unknown("avector_store_file_delete", text("mystery"))]
#[case::update_null("avector_store_file_update", JsonValue::Null)]
#[case::update_unknown("avector_store_file_update", text("mystery"))]
#[case::list_group("avector_store_file_list", text("vs-group"))]
#[case::retrieve_group("avector_store_file_retrieve", text("vs-group"))]
#[case::list_unknown("avector_store_file_list", text("mystery"))]
#[case::retrieve_number("avector_store_file_retrieve", JsonValue::from(7_i64))]
#[tokio::test]
async fn a_file_call_continues_to_the_router_checks(
    #[case] route_type: &'static str,
    #[case] model: JsonValue,
) {
    let (direct, router) =
        routed(route_type, routing_with_groups(&["vs-group"]), Some(model)).await;
    assert_eq!(direct, 0);
    assert_eq!(router, vec![false]);
}

#[tokio::test]
async fn a_read_with_a_blocked_model_is_blocked_before_the_sdk() {
    let mut fake = routing_with_groups(&["vs-group"]);
    fake.blocked = Flag(true);
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(fake);
    let result = steps_for("avector_store_file_list", &dispatch, &routing)
        .call(body(Some(text("vs-group"))), false, None)
        .await;
    assert!(matches!(result, Err(MessagesCallError::Blocked)));
    assert!(dispatch.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::null_model(JsonValue::Null)]
#[case::empty_model(text(""))]
#[case::unknown_model(text("mystery"))]
#[case::a2a_model(text("a2a/agent"))]
#[tokio::test]
async fn a_create_runs_on_the_router_with_or_without_a_model(#[case] model: JsonValue) {
    let fake = routing_with_groups(&["vs-group"]);
    let (direct, router) = routed("avector_store_file_create", fake, Some(model)).await;
    assert_eq!(direct, 0);
    assert_eq!(router, vec![false]);
}

#[tokio::test]
async fn a_create_naming_a_deployment_keeps_the_specific_deployment() {
    let mut fake = routing_with_groups(&["vs-group"]);
    fake.deployment_names = names(&["openai/text-embedding-3-small"]);
    let model = text("openai/text-embedding-3-small");
    let (direct, router) = routed("avector_store_file_create", fake, Some(model)).await;
    assert_eq!(direct, 0);
    assert_eq!(router, vec![true]);
}

#[tokio::test]
async fn a_create_without_a_model_key_is_missing_model() {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["vs-group"]));
    let result = steps_for("avector_store_file_create", &dispatch, &routing)
        .call(body(None), false, None)
        .await;
    assert!(matches!(result, Err(MessagesCallError::MissingModel)));
}

#[tokio::test]
async fn anthropic_messages_without_a_model_key_are_still_missing_model() {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["vs-group"]));
    let result = steps_for("anthropic_messages", &dispatch, &routing)
        .call(body(None), false, None)
        .await;
    assert!(matches!(result, Err(MessagesCallError::MissingModel)));
    assert!(dispatch.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::null(JsonValue::Null)]
#[case::unknown(text("mystery"))]
#[tokio::test]
async fn anthropic_messages_with_a_null_or_unknown_model_are_still_not_found(
    #[case] model: JsonValue,
) {
    let dispatch = Arc::new(FakeDispatch::default());
    let routing = Arc::new(routing_with_groups(&["vs-group"]));
    let result = steps_for("anthropic_messages", &dispatch, &routing)
        .call(body(Some(model)), false, None)
        .await;
    let Err(error) = result else {
        panic!("a model the router does not serve is refused");
    };
    assert!(error.model_not_found().is_some());
    assert!(dispatch.calls.lock().unwrap().is_empty());
    assert!(routing.router_calls.lock().unwrap().is_empty());
}
