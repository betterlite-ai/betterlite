use std::sync::PoisonError;

use betterlite_prompts::message_content::Message;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::from_str;

use super::support::ROUTES;
use crate::automatic_router_pipeline::complexity::{ComplexityCall, ComplexityPorts, decide};
use crate::complexity_pipeline::Observations;
use crate::complexity_pipeline::fixtures::scenario::{Scenario, claims};
use crate::complexity_sessions::ports::SessionRequest;
use crate::context_placement::request::OutOfBand;
use crate::pre_routing_registry::support::load;
use crate::router_predicates::JsonMap;

// the registered tiered strategy (SIMPLE small, MEDIUM middle) routes a short ask through B366's pipeline
#[rstest]
#[case::simple_tier(None, "small", &["small"])]
#[case::unhealthy_tier_takes_the_default(Some("small"), "middle", &["small", "middle"])]
#[tokio::test]
async fn automatic_router_pipeline_behaviors(
    #[case] unhealthy: Option<&str>,
    #[case] model: &str,
    #[case] probed: &[&str],
) {
    let snapshot = load(ROUTES).unwrap();
    let strategy = &snapshot.strategies.complexity.entries["tiered"][0].strategy;
    let defaults = Scenario::default();
    let scene = Scenario {
        unhealthy: unhealthy.map(str::to_owned),
        ..defaults
    };
    let claims = claims().unwrap();
    let ports = ComplexityPorts {
        deployments: &snapshot.catalog,
        model_info: &scene,
        counter: &scene,
        vision: &scene,
        eligibility: &scene,
        claims: &claims,
        pins: &scene,
        semantic: None,
        cache_cost: None,
        savings_baseline: None,
    };
    let body: Vec<Message> = from_str(r#"[{"role": "user", "content": "hello"}]"#).unwrap();
    let mut kwargs = JsonMap::new();
    let observations = Observations::default();
    let mut random = StdRng::seed_from_u64(42);
    let request = SessionRequest {
        model: "tiered",
        request_kwargs: &mut kwargs,
        messages: Some(body.as_slice()),
        resolved: None,
        input: None,
        specific_deployment: false,
        out_of_band: OutOfBand::default(),
        compaction_pending: false,
    };
    let call = ComplexityCall {
        request,
        observations: &observations,
        random: &mut random,
    };
    let decision = decide(strategy, &ports, call).await.unwrap().unwrap();
    assert_eq!(decision.original_model, "tiered");
    assert_eq!(decision.response.model, model);
    assert_eq!(decision.response.messages, Some(body));
    let probes = scene.probes.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(*probes, probed);
}
