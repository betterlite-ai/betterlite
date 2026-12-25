use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::routing::routing_budgets::fixtures::install_local;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::deployment_sync::ports::DeploymentRouter as _;

use super::{build, deployment, router};

// a deployment whose litellm_params carry LiteLLM's max_budget and budget_duration
fn budgeted(id: &str, max_budget: i32) -> JsonObject {
    let mut entry = deployment("gpt-4o", id);
    let Some(Json::Object(params)) = entry.get_mut("litellm_params") else {
        panic!("the deployment has a litellm_params object");
    };
    params.insert(
        "max_budget".to_owned(),
        Json::Number(Number::from(max_budget)),
    );
    params.insert("budget_duration".to_owned(), Json::Text("1d".to_owned()));
    entry
}

// the deployment ids the router's limiter holds a window for, with each limit
fn windowed(handle: &RouterHandle) -> Vec<(String, Decimal)> {
    let installed = handle.budgets.current.load_full().unwrap();
    let windows = installed.runtime.windows.load_full();
    windows
        .deployment
        .iter()
        .flatten()
        .map(|(id, budget)| {
            assert_eq!(budget.period.seconds, Duration::from_hours(24));
            (id.clone(), budget.max_budget)
        })
        .collect()
}

#[test]
fn budget_upsert_reaches_the_router_limiter() {
    let (handle, port) = router();
    install_local(&handle.budgets).unwrap();
    port.build(build(vec![deployment("gpt-4o", "dep-1")]));
    assert!(windowed(&handle).is_empty());

    assert!(port.upsert_deployment(budgeted("dep-2", 10)));
    assert_eq!(windowed(&handle), [("dep-2".to_owned(), Decimal::TEN)]);

    assert!(port.upsert_deployment(budgeted("dep-2", 2)));
    assert_eq!(windowed(&handle), [("dep-2".to_owned(), Decimal::TWO)]);

    assert!(port.upsert_deployment(deployment("gpt-4o", "dep-2")));
    assert!(windowed(&handle).is_empty());
}

#[test]
fn budget_unchanged_upsert_does_not_sync_again() {
    let (handle, port) = router();
    install_local(&handle.budgets).unwrap();
    port.build(build(Vec::new()));
    assert!(port.upsert_deployment(budgeted("dep-1", 10)));
    let installed = handle.budgets.current.load_full().unwrap();
    installed.runtime.unregister_deployment("dep-1");

    assert!(!port.upsert_deployment(budgeted("dep-1", 10)));
    assert!(windowed(&handle).is_empty());
}

#[test]
fn budget_delete_releases_the_window() {
    let (handle, port) = router();
    install_local(&handle.budgets).unwrap();
    port.build(build(vec![deployment("gpt-4o", "dep-1")]));
    assert!(port.upsert_deployment(budgeted("dep-2", 10)));
    assert!(port.upsert_deployment(budgeted("dep-3", 10)));

    port.delete_deployment("dep-2");
    assert_eq!(windowed(&handle), [("dep-3".to_owned(), Decimal::TEN)]);

    port.delete_deployment("dep-3");
    assert!(windowed(&handle).is_empty());
}
