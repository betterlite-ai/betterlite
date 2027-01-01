use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use rstest::rstest;
use serde_json::from_str;
use std::sync::Mutex;

use super::support::{Arm, Ports, SYSTEM, USER, case, run, stamped};
use crate::automatic_router_pipeline::FORWARDED_PARAMS_KEY;
use crate::router_predicates::JsonMap;

#[derive(Clone, Copy)]
enum Behavior {
    QualityRoutes,
    AliasResolves,
    NoStrategy,
    NoArm,
    CompressionRestored,
    AdaptiveRoutes,
    SemanticPort,
    ComplexityPort,
    TagsPickStrategy,
}

#[rstest]
#[case::quality_routes(Behavior::QualityRoutes)]
#[case::alias_resolves(Behavior::AliasResolves)]
#[case::no_strategy(Behavior::NoStrategy)]
#[case::no_arm(Behavior::NoArm)]
#[case::compression_restored(Behavior::CompressionRestored)]
#[case::adaptive_routes(Behavior::AdaptiveRoutes)]
#[case::semantic_port(Behavior::SemanticPort)]
#[case::complexity_port(Behavior::ComplexityPort)]
#[case::tags_pick_strategy(Behavior::TagsPickStrategy)]
#[tokio::test]
async fn automatic_router_pipeline_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::QualityRoutes => quality_routes("smart").await,
        Behavior::AliasResolves => quality_routes("alias").await,
        Behavior::NoStrategy => no_strategy().await,
        Behavior::NoArm => no_arm().await,
        Behavior::CompressionRestored => compression_restored().await,
        Behavior::AdaptiveRoutes => adaptive_routes().await,
        Behavior::SemanticPort => delegated("semantic", "semantic semantic", "code").await,
        Behavior::ComplexityPort => delegated("tiered", "complexity tiered tiered", "small").await,
        Behavior::TagsPickStrategy => tags_pick_strategy().await,
    }
}

fn messages(text: &str) -> Vec<Message> {
    from_str(text).unwrap()
}

// the strategy is looked up and armed by the marker's registered name, never the alias the caller sent
async fn quality_routes(model: &'static str) {
    let ports = Ports::default();
    let arm = Arm::default();
    let mut call = case(model, Some(SYSTEM));
    let response = run(&ports, Some(&arm), &mut call).await.unwrap().unwrap();
    assert_eq!(call.decisions.into_inner(), 1);
    assert_eq!(response.model, "premium");
    assert_eq!(response.messages, Some(messages(SYSTEM)));
    let calls = ports.calls.into_inner().unwrap();
    assert_eq!(
        calls,
        ["plugins smart", "authorize quality", "routing smart"]
    );
    let armed = arm.calls.into_inner().unwrap();
    assert_eq!(armed, [(Some("smart".to_owned()), Some(messages(SYSTEM)))]);
    let decision: Json = from_str(
        r#"{"router_model_name": "smart", "router_type": "quality", "routed_model": "premium", "cause": "default_fallback"}"#,
    )
    .unwrap();
    assert_eq!(stamped(&call.kwargs, "routing_decision"), Some(&decision));
    let region = Json::Text("eu-west-1".to_owned());
    assert_eq!(call.kwargs.get("aws_region_name"), Some(&region));
    let Some(Json::List(forwarded)) = call.kwargs.get(FORWARDED_PARAMS_KEY) else {
        panic!("the forwarded marker params are not listed");
    };
    assert!(forwarded.contains(&Json::Text("aws_region_name".to_owned())));
}

// a plain group arms once with no strategy and clears every stamp an earlier attempt's router left
async fn no_strategy() {
    let ports = Ports::default();
    let arm = Arm::default();
    let mut call = case("plain", Some(USER));
    call.kwargs = from_str(
        r#"{"metadata": {"routing_decision": {"cause": "old"}, "_autorouter_baseline_route": {"router_name": "smart"}, "_session_deployment_affinity_ttl": 5, "_consumed_request_tags": {"tags": ["blue"]}, "kept": 1}, "_alias_marker_forwarded_params": ["aws_region_name"]}"#,
    )
    .unwrap();
    assert!(run(&ports, Some(&arm), &mut call).await.unwrap().is_none());
    let expected: JsonMap = from_str(
        r#"{"metadata": {"kept": 1}, "_alias_marker_forwarded_params": ["aws_region_name"]}"#,
    )
    .unwrap();
    assert_eq!(call.decisions.into_inner(), 0);
    assert_eq!(call.kwargs, expected);
    assert_eq!(ports.calls.into_inner().unwrap(), ["plugins plain"]);
    let armed = arm.calls.into_inner().unwrap();
    assert_eq!(armed, [(None, Some(messages(USER)))]);
}

async fn no_arm() {
    let ports = Ports::default();
    let mut call = case("smart", Some(SYSTEM));
    let response = run(&ports, None, &mut call).await.unwrap().unwrap();
    assert_eq!(response.model, "premium");
    let calls = ports.calls.into_inner().unwrap();
    assert_eq!(
        calls,
        ["plugins smart", "authorize quality", "routing smart"]
    );
    assert!(stamped(&call.kwargs, "routing_decision").is_some());
}

// the strategy routes on the compressed messages, and the answer goes back to the caller's own
async fn compression_restored() {
    let ports = Ports {
        calls: Mutex::default(),
        denied: None,
        compressed: Some(messages(SYSTEM)),
        stalled: false,
    };
    let mut call = case("smart", Some(USER));
    let response = run(&ports, None, &mut call).await.unwrap().unwrap();
    assert_eq!(response.model, "premium");
    assert_eq!(response.messages, Some(messages(USER)));
    let cause = Json::Text("default_fallback".to_owned());
    let Some(Json::Object(decision)) = stamped(&call.kwargs, "routing_decision") else {
        panic!("no routing decision was recorded");
    };
    assert_eq!(decision.get("cause"), Some(&cause));
}

async fn adaptive_routes() {
    let ports = Ports::default();
    let mut call = case("bandit", Some(USER));
    let response = run(&ports, None, &mut call).await.unwrap().unwrap();
    let chosen = Json::Text(response.model.clone());
    assert!(["small", "middle"].contains(&response.model.as_str()));
    let decision = response.routing_decision.unwrap();
    assert_eq!(
        decision["router_model_name"],
        Json::Text("bandit".to_owned())
    );
    assert_eq!(decision["router_type"], Json::Text("adaptive".to_owned()));
    assert_eq!(decision["cause"], Json::Text("bandit".to_owned()));
    assert_eq!(decision["routed_model"], chosen);
    let stamp = stamped(&call.kwargs, "adaptive_router_chosen_model");
    assert_eq!(stamp, Some(&chosen));
    let Some(Json::Object(recorded)) = stamped(&call.kwargs, "routing_decision") else {
        panic!("no routing decision was recorded");
    };
    assert_eq!(*recorded, decision);
}

// semantic and complexity routing call providers, so the gateway's port answers for the registered name
async fn delegated(model: &'static str, line: &str, routed: &str) {
    let ports = Ports::default();
    let mut call = case(model, Some(USER));
    let response = run(&ports, None, &mut call).await.unwrap().unwrap();
    assert_eq!(response.model, routed);
    let calls = ports.calls.into_inner().unwrap();
    assert_eq!(calls.last().map(String::as_str), Some(line));
    assert_eq!(calls.len(), 4);
}

// the request's tags pick the tagged marker and are spent on it; untagged requests take the default one
async fn tags_pick_strategy() {
    let ports = Ports::default();
    let mut tagged = case("tagged", Some(SYSTEM));
    tagged.tags.push("blue".to_owned());
    let response = run(&ports, None, &mut tagged).await.unwrap().unwrap();
    assert_eq!(response.model, "blue-tier");
    let consumed: Json = from_str(r#"{"model_group": "blue-tier", "tags": ["blue"]}"#).unwrap();
    assert_eq!(
        stamped(&tagged.kwargs, "_consumed_request_tags"),
        Some(&consumed)
    );
    let mut untagged = case("tagged", Some(SYSTEM));
    let fallback = run(&ports, None, &mut untagged).await.unwrap().unwrap();
    assert_eq!(fallback.model, "default-tier");
    assert!(stamped(&untagged.kwargs, "_consumed_request_tags").is_none());
    let calls = ports.calls.into_inner().unwrap();
    assert_eq!(calls[1], "authorize blue");
    assert_eq!(calls[4], "authorize default");
}
