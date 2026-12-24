use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use futures_util::FutureExt as _;
use rstest::rstest;
use serde_json::from_str;
use std::sync::Mutex;

use super::support::{Arm, Ports, SYSTEM, USER, case, denied, run, stamped};
use crate::adaptive_selection::error::AdaptiveSelectionError;
use crate::automatic_router_pipeline::FORWARDED_PARAMS_KEY;
use crate::automatic_router_pipeline::error::HookError;
use crate::quality_router::error::QualityRouterError;
use crate::router_predicates::JsonMap;

#[derive(Clone, Copy)]
enum Boundary {
    AccessDenied,
    ArmRefused,
    NoUserMessage,
    NoEligibleModel,
    Cancelled,
    KeptRoutingMessages,
    NoAnswer,
}

#[rstest]
#[case::access_denied(Boundary::AccessDenied)]
#[case::arm_refused(Boundary::ArmRefused)]
#[case::no_user_message(Boundary::NoUserMessage)]
#[case::no_eligible_model(Boundary::NoEligibleModel)]
#[case::cancelled(Boundary::Cancelled)]
#[case::kept_routing_messages(Boundary::KeptRoutingMessages)]
#[case::no_answer(Boundary::NoAnswer)]
#[tokio::test]
async fn automatic_router_pipeline_boundaries(#[case] boundary: Boundary) {
    match boundary {
        Boundary::AccessDenied => access_denied().await,
        Boundary::ArmRefused => arm_refused().await,
        Boundary::NoUserMessage => no_user_message().await,
        Boundary::NoEligibleModel => no_eligible_model().await,
        Boundary::Cancelled => cancelled(),
        Boundary::KeptRoutingMessages => kept_routing_messages().await,
        Boundary::NoAnswer => no_answer().await,
    }
}

// the marker's access check runs after the arm and before any strategy reads the request
async fn access_denied() {
    let refusal = denied("not a member of the router's team");
    let ports = Ports {
        calls: Mutex::default(),
        denied: Some(refusal.clone()),
        compressed: None,
        stalled: false,
    };
    let arm = Arm::default();
    let mut call = case("smart", Some(SYSTEM));
    let error = run(&ports, Some(&arm), &mut call).await.unwrap_err();
    let HookError::Raised { class } = error else {
        panic!("the refusal is not the port's exception: {error:?}");
    };
    assert_eq!(class, refusal);
    let calls = ports.calls.into_inner().unwrap();
    assert_eq!(calls, ["plugins smart", "authorize quality"]);
    assert_eq!(arm.calls.into_inner().unwrap().len(), 1);
    assert!(call.kwargs.is_empty());
}

async fn arm_refused() {
    let refusal = denied("the compactor must be a regular model group");
    let ports = Ports::default();
    let arm = Arm {
        calls: Mutex::default(),
        refused: Some(refusal.clone()),
    };
    let mut unrouted = case("plain", None);
    let error = run(&ports, Some(&arm), &mut unrouted).await.unwrap_err();
    assert!(matches!(error, HookError::Raised { ref class } if *class == refusal));
    let mut routed = case("smart", Some(SYSTEM));
    let failed = run(&ports, Some(&arm), &mut routed).await.unwrap_err();
    assert!(matches!(failed, HookError::Raised { ref class } if *class == refusal));
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        ["plugins plain", "plugins smart"]
    );
    let system: Vec<Message> = from_str(SYSTEM).unwrap();
    let armed = arm.calls.into_inner().unwrap();
    assert_eq!(
        armed,
        [(None, None), (Some("smart".to_owned()), Some(system))]
    );
}

// a turn with no user text needs the quality router's default model
async fn no_user_message() {
    let ports = Ports::default();
    let mut call = case("strict", Some(SYSTEM));
    let error = run(&ports, None, &mut call).await.unwrap_err();
    assert!(matches!(
        error,
        HookError::Quality(QualityRouterError::NoUserMessage)
    ));
    assert!(stamped(&call.kwargs, "routing_decision").is_none());
}

async fn no_eligible_model() {
    let ports = Ports::default();
    let mut call = case("bandit", Some(USER));
    call.kwargs = from_str(r#"{"headers": {"X-LiteLLM-Min-Quality-Tier": "9"}}"#).unwrap();
    let error = run(&ports, None, &mut call).await.unwrap_err();
    let HookError::Adaptive(AdaptiveSelectionError::NoEligibleModels { router_name, tier }) = error
    else {
        panic!("the bandit picked a model under the tier floor: {error:?}");
    };
    assert_eq!((router_name.as_str(), tier.as_str()), ("bandit", "9"));
}

// a hook dropped before its strategy answers stamps nothing on the request
fn cancelled() {
    let ports = Ports {
        calls: Mutex::default(),
        denied: None,
        compressed: None,
        stalled: true,
    };
    let arm = Arm::default();
    let mut call = case("smart", Some(SYSTEM));
    let stamp: JsonMap =
        from_str(r#"{"metadata": {"routing_decision": {"cause": "old"}}}"#).unwrap();
    call.kwargs.clone_from(&stamp);
    assert!(run(&ports, Some(&arm), &mut call).now_or_never().is_none());
    assert_eq!(call.kwargs, stamp);
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        ["plugins smart", "authorize quality"]
    );
    assert_eq!(arm.calls.into_inner().unwrap().len(), 1);
}

// an answer that does not carry the routing messages back keeps its own
async fn kept_routing_messages() {
    let ports = Ports {
        calls: Mutex::default(),
        denied: None,
        compressed: Some(from_str::<Vec<Message>>(SYSTEM).unwrap()),
        stalled: false,
    };
    let mut call = case("tiered", Some(USER));
    let response = run(&ports, None, &mut call).await.unwrap().unwrap();
    assert_eq!(response.model, "small");
    assert!(response.messages.is_none());
}

// a strategy that routes nothing clears the earlier decision and forwards no marker params
async fn no_answer() {
    let ports = Ports::default();
    let mut call = case("smart", None);
    call.kwargs = from_str(r#"{"metadata": {"routing_decision": {"cause": "old"}}}"#).unwrap();
    assert!(run(&ports, None, &mut call).await.unwrap().is_none());
    assert_eq!(call.kwargs["metadata"], Json::Object(JsonMap::new()));
    assert!(!call.kwargs.contains_key("aws_region_name"));
    assert!(!call.kwargs.contains_key(FORWARDED_PARAMS_KEY));
}
