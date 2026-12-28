use std::slice;

use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_budgets::ProviderLookup as _;
use indexmap::IndexMap;

use super::super::providers;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

#[test]
fn routing_budgets_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let providers = providers(&state);
    let params = IndexMap::from([(
        "model".to_owned(),
        Json::Text("budget-model-only-the-new-map-lists".to_owned()),
    )]);
    let row = DeploymentSpec::new(
        "budgeted".to_owned(),
        params,
        IndexMap::new(),
        IndexMap::new(),
        || "a".to_owned(),
    )
    .unwrap();
    assert_eq!(providers.lookup(slice::from_ref(&row)), [None]);
    state.shared.model_cost.store(snapshot_over(
        r#"{"budget-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    assert_eq!(providers.lookup(&[row]), [Some("anthropic".to_owned())]);
}
