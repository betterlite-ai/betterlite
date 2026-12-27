#![cfg(test)]

mod corpus;
mod handlers;
mod postgres;
mod provider;
mod support;
mod units;

use std::sync::Arc;

use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;

use self::support::{deployment_spec, live, text};
use super::deployments::{DeploymentProviders as _, served_models, serving_deployments};
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

#[test]
fn provider_resolution_follows_a_swapped_cost_map() {
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec(
            "served",
            &[("model", text("bare-activity-model"))],
        )],
    );
    assert_eq!(deployments.provider_for("served").unwrap(), None);
    deployments.resolution.model_cost.store(snapshot_over(
        r#"{"bare-activity-model":{"litellm_provider":"anthropic"}}"#,
    ));
    assert_eq!(
        deployments.provider_for("served").unwrap().as_deref(),
        Some("anthropic")
    );
}

#[test]
fn activity_reads_the_current_router_and_shared_prices() {
    let config = empty_config();
    let state = state_for(&config);
    let deployments = serving_deployments(&state);
    assert!(served_models(&state).is_none());
    let mut catalog = DeploymentCatalog::default();
    catalog.push(deployment_spec(
        "added",
        &[("model", text("new-activity-model"))],
    ));
    assert_eq!(deployments.provider_for("added").unwrap(), None);
    let handle = &state.shared.router;
    assert!(handle.install(router_from_config(&config, false)));
    let router = handle.get().unwrap();
    *router.catalog.write().unwrap() = Arc::new(catalog);
    assert_eq!(deployments.provider_for("added").unwrap(), None);
    let served = served_models(&state).unwrap();
    assert!(served.model_info("absent").is_none());
    assert_eq!(
        served.model_info("added").unwrap().get("id"),
        Some(&text("added"))
    );
    state.shared.model_cost.store(snapshot_over(
        r#"{"new-activity-model":{"litellm_provider":"cohere"}}"#,
    ));
    assert_eq!(
        deployments.provider_for("added").unwrap().as_deref(),
        Some("cohere")
    );
    *router.catalog.write().unwrap() = Arc::default();
    assert_eq!(deployments.provider_for("added").unwrap(), None);
}
