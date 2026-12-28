use std::collections::BTreeSet;

use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::cooldown_state::health::{HealthSnapshot, HealthState};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_core::services::RouteServices as _;
use rstest::rstest;

use super::{
    COOLDOWN_CONFIG, cool_rate_limited, cooldown_runtime, router_services, selected_from,
    spec_with_id,
};
use crate::routing::io_token_limits::Runtime;
use crate::routing::routing_value_store::wall_clock;

// each tail extends COOLDOWN_CONFIG, whose last section is router_settings
const ROUTING_ON: &str = "general_settings:\n  enable_health_check_routing: true\n";
const POLICY_ON: &str = "  allowed_fails_policy: {BadRequestErrorAllowedFails: 3}\ngeneral_settings:\n  enable_health_check_routing: true\n";
const SCOPED_POLICY_ON: &str = "  allowed_fails_policy: {BadRequestErrorAllowedFails: 3}\ngeneral_settings:\n  enable_health_check_routing: true\n  background_health_check_model_groups: [g]\n";

// a verdict taken now stays fresh under the default staleness threshold
async fn mark_unhealthy(runtime: &Runtime, model_id: &str) {
    let state = HealthState {
        is_healthy: false,
        timestamp: wall_clock()(),
        reason: String::from("probe failed"),
    };
    let states = HealthSnapshot::from([(model_id.to_owned(), state)]);
    runtime.health.set_states(&states).await.unwrap();
}

fn names(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

// dep-2 is unhealthy and dep-1 cools; the health filter runs first, and an emptied pool falls back to the health-filtered one only under an allowed_fails_policy
#[rstest]
#[case::routing_on(ROUTING_ON, None)]
#[case::routing_off("", Some("dep-2"))]
#[case::policy_without_scoped_groups(POLICY_ON, Some("dep-2"))]
#[case::policy_with_scoped_groups(SCOPED_POLICY_ON, Some("dep-1"))]
#[tokio::test]
async fn health_filter_drops_what_the_runtime_cache_marks_unhealthy(
    #[case] tail: &str,
    #[case] expected: Option<&str>,
) {
    let source = format!("{COOLDOWN_CONFIG}{tail}");
    let (runtime, handle, services) = cooldown_runtime(&source, true);
    mark_unhealthy(&runtime, "dep-2").await;
    assert!(cool_rate_limited(&runtime, &handle).await);
    let pool = [
        spec_with_id("gpt-4o", "dep-1"),
        spec_with_id("gpt-4o-mini", "dep-2"),
    ];
    let chosen = selected_from(&services, &pool).await.ok();
    assert_eq!(chosen.as_ref().and_then(DeploymentSpec::id), expected);
}

// LiteLLM returns before the snapshot read when the filter could drop nothing
#[rstest]
#[case::routing_on(ROUTING_ON, &["dep-2"], None)]
#[case::routing_off("", &[], None)]
#[case::policy_without_scoped_groups(POLICY_ON, &[], None)]
#[case::policy_with_scoped_groups(SCOPED_POLICY_ON, &["dep-2"], Some(names(&["g"])))]
#[tokio::test]
async fn health_inputs_read_the_snapshot_only_when_the_filter_can_drop(
    #[case] tail: &str,
    #[case] unhealthy: &[&str],
    #[case] scoped: Option<BTreeSet<String>>,
) {
    let source = format!("{COOLDOWN_CONFIG}{tail}");
    let (runtime, _handle, services) = cooldown_runtime(&source, false);
    mark_unhealthy(&runtime, "dep-2").await;
    let inputs = services.health_inputs().await;
    assert_eq!(inputs.unhealthy, names(unhealthy));
    assert_eq!(inputs.scoped_groups, scoped);
}

#[tokio::test]
async fn health_inputs_without_a_runtime_cache_answer_none() {
    assert_eq!(
        router_services(&[]).health_inputs().await,
        HealthInputs::NONE
    );
}
