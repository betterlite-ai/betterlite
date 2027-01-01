use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_budgets::BudgetExceeded;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tracing::Level;

use super::observer::list_callback;
use super::{candidate, install_local, installed_at, shutdown};
use crate::health_readiness::tests::support::capture_logs;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::ServerState;

const ENABLED: &str = "router_settings: {optional_pre_call_checks: [router_budget_limiting]}";
const CATALOG: &str = "model_list:
  - model_name: chat
    model_info: {id: existing}
    litellm_params: {model: openai/gpt-4o}
  - model_name: chat
    model_info: {id: removed}
    litellm_params: {model: openai/gpt-4o-mini}
  - model_name: chat
    model_info: {id: plain}
    litellm_params: {model: openai/gpt-4o}";

fn budgeted(id: &str) -> DeploymentSpec {
    let params = IndexMap::from([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        ("max_budget".to_owned(), Json::Text("-1.25".to_owned())),
        ("budget_duration".to_owned(), Json::Text("2h".to_owned())),
    ]);
    let info = IndexMap::from([("id".to_owned(), Json::Text(id.to_owned()))]);
    DeploymentSpec::new(
        "chat".to_owned(),
        params,
        info,
        IndexMap::new(),
        String::new,
    )
    .unwrap()
}

#[tokio::test]
async fn registered_and_released_change_the_next_filter() {
    let (state, tasks) = installed_at(ENABLED).await;
    let slot = &state.shared.router.budgets;
    assert!(Arc::ptr_eq(slot, &state.routing_budgets));
    let installed = slot.current().unwrap();
    let before = installed.filter(None);
    slot.registered(&budgeted("a"));
    let limited = installed.filter(None);
    assert_eq!(before.filter(candidate(), &[]).await.unwrap(), candidate());
    slot.released("a");
    assert_eq!(limited.filter(candidate(), &[]).await, Err(BudgetExceeded));
    assert!(installed.runtime.windows.load().deployment.is_none());
    assert_eq!(
        installed
            .filter(None)
            .filter(candidate(), &[])
            .await
            .unwrap(),
        candidate()
    );
    shutdown(&tasks).await;
}

#[rstest]
#[case::duration("budget_duration")]
#[case::amount("max_budget")]
#[tokio::test]
async fn incomplete_limits_unregister_and_never_start_a_limiter(#[case] field: &str) {
    let mut partial = budgeted("a");
    partial.litellm_params.shift_remove(field);
    let (empty, idle) = installed_at("").await;
    empty.routing_budgets.released("unknown");
    empty.routing_budgets.registered(&partial);
    shutdown(&idle).await;
    assert!(empty.routing_budgets.current().is_none());
    let (state, tasks) = installed_at(ENABLED).await;
    let slot = &state.routing_budgets;
    slot.registered(&budgeted("a"));
    slot.registered(&partial);
    assert!(
        slot.current()
            .unwrap()
            .runtime
            .windows
            .load()
            .deployment
            .is_none()
    );
    shutdown(&tasks).await;
}

fn install_catalog(state: &ServerState) {
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    for entry in parts.entries.iter_mut().take(2) {
        entry.litellm_params.extend(budgeted("a").litellm_params);
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

#[tokio::test]
async fn first_budget_collects_the_catalog_and_pending_edits_once() {
    let (state, tasks) = installed_at(CATALOG).await;
    install_catalog(&state);
    list_callback(&state, "First", CallbackList::Callbacks);
    let slot = &state.routing_budgets;
    let mut first = budgeted("first");
    first
        .litellm_params
        .insert("max_budget".to_owned(), Json::Number(Number::from(0_i64)));
    slot.registered(&first);
    assert_eq!(tasks.len(), 1);
    slot.registered(&budgeted("second"));
    slot.registered(&budgeted("cancelled"));
    slot.released("cancelled");
    slot.released("removed");
    assert!(slot.current().is_none());
    assert_eq!(tasks.len(), 1);
    shutdown(&tasks).await;
    assert_catalog(&state);
    assert_loggers(&state);
}

fn assert_catalog(state: &ServerState) {
    let runtime = &state.routing_budgets.current().unwrap().runtime;
    let windows = runtime.windows.load();
    assert!(windows.provider.is_none());
    assert!(windows.tag.is_none());
    let limits = windows.deployment.as_ref().unwrap();
    assert_eq!(limits.len(), 3);
    assert_eq!(limits.get("first").unwrap().max_budget, Decimal::ZERO);
    assert_eq!(
        limits.get("second").unwrap().max_budget,
        Decimal::new(-125, 2)
    );
    assert_eq!(
        limits.get("existing").unwrap().period.seconds,
        Duration::from_hours(2)
    );
    assert!(runtime.flushes.is_closed());
}

fn assert_loggers(state: &ServerState) {
    let registry = state.shared.callbacks.read().unwrap();
    let names: Vec<_> = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    assert_eq!(names, ["First", CALLBACK_NAME]);
}

#[tokio::test]
async fn missing_id_or_invalid_period_cannot_start_the_limiter() {
    let (state, tasks) = installed_at("").await;
    let mut anonymous = budgeted("missing");
    anonymous.model_info.clear();
    state.routing_budgets.registered(&anonymous);
    let mut invalid = budgeted("invalid");
    invalid
        .litellm_params
        .insert("budget_duration".to_owned(), Json::Text("bad".to_owned()));
    state.routing_budgets.registered(&invalid);
    shutdown(&tasks).await;
    assert!(state.routing_budgets.current().is_none());
}

#[tokio::test]
async fn registration_uses_the_current_servers_tracker() {
    let (state, first) = installed_at("").await;
    let current = install_local(&state).await;
    state.shared.router.budgets.registered(&budgeted("live"));
    assert!(first.is_empty());
    assert_eq!(current.len(), 1);
    shutdown(&first).await;
    shutdown(&current).await;
    assert!(state.routing_budgets.current().is_some());
}

#[tokio::test]
async fn late_registration_cannot_keep_the_server_alive() {
    let (state, tasks) = installed_at("").await;
    let router = Arc::clone(&state.shared.router);
    let server = Arc::downgrade(&state);
    drop(state);
    assert!(server.upgrade().is_none());
    router.budgets.registered(&budgeted("late"));
    assert!(tasks.is_empty());
    shutdown(&tasks).await;
    assert!(router.budgets.current().is_none());
}

#[tokio::test]
async fn detached_router_cannot_edit_the_stopped_runtime() {
    let (state, tasks) = installed_at(ENABLED).await;
    let router = Arc::clone(&state.shared.router);
    shutdown(&tasks).await;
    drop(state);
    router.budgets.registered(&budgeted("late"));
    let installed = router.budgets.current().unwrap();
    assert!(installed.runtime.windows.load().deployment.is_none());
    assert!(tasks.is_empty());
}

#[tokio::test]
async fn invalid_duration_warns_and_removes_only_the_updated_budget() {
    let (state, tasks) = installed_at(ENABLED).await;
    let slot = &state.routing_budgets;
    let windows = &slot.current().unwrap().runtime.windows;
    let mut updated = budgeted("updated");
    slot.registered(&updated);
    slot.registered(&budgeted("other"));
    assert_eq!(windows.load().deployment.as_ref().unwrap().len(), 2);
    updated
        .litellm_params
        .insert("budget_duration".to_owned(), Json::Text("bad".to_owned()));
    let warning = {
        let (logs, _guard) = capture_logs(Level::WARN);
        slot.registered(&updated);
        logs.contents()
    };
    assert!(warning.contains("invalid deployment budget duration"));
    assert!(warning.contains("updated"));
    let snapshot = windows.load_full();
    let remaining = snapshot.deployment.as_ref().unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains_key("other"));
    shutdown(&tasks).await;
}

#[tokio::test]
async fn install_excludes_other_installers_until_failure_or_publication() {
    let (state, tasks) = installed_at("").await;
    let slot = &state.routing_budgets;
    assert!(!slot.initialized());
    assert!(slot.begin());
    assert!(slot.initialized());
    assert!(!slot.begin());
    slot.finish(None);
    assert!(!slot.initialized());
    slot.registered(&budgeted("after-failure"));
    shutdown(&tasks).await;
    assert!(slot.initialized());
    assert!(!slot.begin());
    assert!(slot.current().is_some());
}

#[tokio::test]
async fn pending_edits_replace_or_remove_an_earlier_limit() {
    let (state, tasks) = installed_at("").await;
    let slot = &state.routing_budgets;
    slot.registered(&budgeted("gone"));
    let mut partial = budgeted("gone");
    partial
        .litellm_params
        .insert("budget_duration".to_owned(), Json::Null);
    slot.registered(&partial);
    slot.registered(&budgeted("kept"));
    let mut changed = budgeted("kept");
    changed
        .litellm_params
        .insert("max_budget".to_owned(), Json::Number(Number::from(2_i64)));
    slot.registered(&changed);
    shutdown(&tasks).await;
    let windows = slot.current().unwrap().runtime.windows.load();
    let limits = windows.deployment.as_ref().unwrap();
    assert_eq!(limits.len(), 1);
    assert_eq!(limits.get("kept").unwrap().max_budget, Decimal::TWO);
}

#[tokio::test]
async fn debug_reports_installation_without_budget_or_credential_details() {
    let (state, tasks) = installed_at("").await;
    let slot = &state.routing_budgets;
    assert_eq!(format!("{slot:?}"), "Slot { installed: false, .. }");
    slot.registered(&budgeted("private-deployment"));
    shutdown(&tasks).await;
    assert_eq!(format!("{slot:?}"), "Slot { installed: true, .. }");
}
