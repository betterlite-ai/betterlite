use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::{BUDGETS, CLOCK_SECONDS, installed_at, shutdown};
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::routing_budgets::install;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::ServerState;

// LiteLLM's two deployment budget params, each only when given
fn budget(params: &mut JsonObject, max_budget: Option<i32>, duration: Option<&str>) {
    if let Some(limit) = max_budget {
        params.insert("max_budget".to_owned(), Json::Number(Number::from(limit)));
    }
    if let Some(text) = duration {
        params.insert("budget_duration".to_owned(), Json::Text(text.to_owned()));
    }
}

// a deployment as add_deployment hands it to the router
fn spec(id: &str, max_budget: Option<i32>, duration: Option<&str>) -> DeploymentSpec {
    let mut params = IndexMap::from([("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()))]);
    budget(&mut params, max_budget, duration);
    let info = IndexMap::from([("id".to_owned(), Json::Text(id.to_owned()))]);
    DeploymentSpec::new("gpt".to_owned(), params, info, IndexMap::new(), || {
        id.to_owned()
    })
    .unwrap()
}

// the deployment ids the installed limiter holds a window for, in order
fn windowed(state: &ServerState) -> Vec<String> {
    let installed = state.routing_budgets.current.load_full().unwrap();
    let windows = installed.runtime.windows.load_full();
    let ids = windows.deployment.iter().flat_map(IndexMap::keys);
    ids.cloned().collect()
}

// the class names litellm.callbacks lists, in order
fn listed(state: &ServerState) -> Vec<String> {
    let registry = state.shared.callbacks.read().unwrap();
    let names = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect();
    drop(registry);
    names
}

// a server that started with no budgets, whose router then holds dep-1 at 10 per `duration`, as the database sync adds a deployment
async fn unbudgeted(duration: &str) -> (Arc<ServerState>, TaskTracker) {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    install(
        &state,
        &tasks,
        TimeZoneDatabase::none(),
        Arc::new(|| CLOCK_SECONDS),
    )
    .await;
    assert!(state.routing_budgets.current.load().is_none());
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(BUDGETS)
    .unwrap();
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    for entry in &mut parts.entries {
        budget(&mut entry.litellm_params, Some(10), Some(duration));
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    (state, tasks)
}

#[tokio::test]
async fn registered_adds_and_released_removes_a_window() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let slot = &state.routing_budgets;
    assert_eq!(windowed(&state), ["dep-1"]);
    slot.registered(&spec("dep-2", Some(5), Some("1d")));
    assert_eq!(windowed(&state), ["dep-1", "dep-2"]);
    slot.released("dep-2");
    assert_eq!(windowed(&state), ["dep-1"]);
    shutdown(&tasks).await;
}

#[tokio::test]
async fn a_spec_without_budget_duration_unregisters() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let slot = &state.routing_budgets;
    slot.registered(&spec("dep-1", Some(10), None));
    assert!(windowed(&state).is_empty());
    slot.registered(&spec("dep-2", Some(5), Some("1d")));
    slot.registered(&spec("dep-2", Some(5), Some("soon")));
    assert!(windowed(&state).is_empty());
    shutdown(&tasks).await;
}

#[tokio::test]
async fn the_first_budgeted_spec_installs_over_the_catalog_and_lists_the_limiter_last() {
    let (state, tasks) = unbudgeted("1d").await;
    let before = listed(&state);
    state
        .routing_budgets
        .registered(&spec("dep-2", Some(5), Some("1d")));
    shutdown(&tasks).await;
    assert_eq!(windowed(&state), ["dep-1", "dep-2"]);
    assert!(state.routing_budgets.current.load().is_some());
    let after = listed(&state);
    let (last, earlier) = after.split_last().unwrap();
    assert_eq!(earlier, before.as_slice());
    assert_eq!(last, CALLBACK_NAME);
}

#[tokio::test]
async fn specs_registered_while_installing_land_without_a_second_logger() {
    let (state, tasks) = unbudgeted("1d").await;
    let slot = &state.routing_budgets;
    slot.registered(&spec("dep-2", Some(5), Some("1d")));
    slot.registered(&spec("dep-3", Some(5), Some("1d")));
    slot.released("dep-1");
    shutdown(&tasks).await;
    assert_eq!(windowed(&state), ["dep-2", "dep-3"]);
    slot.registered(&spec("dep-4", Some(5), Some("1d")));
    assert_eq!(windowed(&state), ["dep-2", "dep-3", "dep-4"]);
    let names = listed(&state);
    let limiters = names.iter().filter(|name| *name == CALLBACK_NAME).count();
    assert_eq!(limiters, 1);
}

#[tokio::test]
async fn released_without_a_runtime_is_a_no_op() {
    let (state, tasks) = unbudgeted("1d").await;
    let before = listed(&state);
    let slot = &state.routing_budgets;
    slot.released("dep-1");
    slot.registered(&spec("dep-2", Some(5), None));
    shutdown(&tasks).await;
    assert!(slot.current.load().is_none());
    assert_eq!(listed(&state), before);
}

// a database row whose budget_duration does not parse loses only its own window, and the install still runs, as _init_deployment_budgets parses no duration
#[tokio::test]
async fn a_catalog_row_whose_duration_does_not_parse_leaves_the_rest_budgeted() {
    let (state, tasks) = unbudgeted("soon").await;
    state
        .routing_budgets
        .registered(&spec("dep-2", Some(5), Some("1d")));
    shutdown(&tasks).await;
    assert_eq!(windowed(&state), ["dep-2"]);
    let names = listed(&state);
    let limiters = names.iter().filter(|name| *name == CALLBACK_NAME).count();
    assert_eq!(limiters, 1);
}
