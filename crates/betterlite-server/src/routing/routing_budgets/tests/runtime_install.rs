use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::router_completion::types::Selection;
use serde_json::Number;
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::{install_local, shutdown};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::applied_checks::apply_checks;
use crate::app::inference::router_completion::tests::chat_request;
use crate::app::inference::router_completion::tests::check_loggers::listed;
use crate::routes::tests::state_for;
use crate::routing::routing_budgets::Installed;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::ServerState;

// one deployment and no budget, so startup has no limiter to install
const BOOT: &str = "model_list:\n  - model_name: chat\n    model_info: {id: dep-spent}\n    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: key}\nrouter_settings:\n  routing_strategy: simple-shuffle\n";
const CROSSED: &str = "No deployments available - crossed budget";

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

// the server boots over `source`, and its router then holds the row as the database hands it, with a budget the config never had
async fn booted(source: &str) -> (Arc<ServerState>, TaskTracker) {
    let state = state_for(&config(source));
    let tasks = install_local(&state).await;
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    for entry in &mut parts.entries {
        // a negative limit is truthy in LiteLLM, so a deployment with no spend is already over it
        let limit = Json::Number(Number::from(-1_i64));
        entry.litellm_params.insert("max_budget".to_owned(), limit);
        let period = Json::Text("1d".to_owned());
        entry
            .litellm_params
            .insert("budget_duration".to_owned(), period);
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    (state, tasks)
}

// the install runs on the server's tracker, so the test yields until the slot holds it
async fn installed_limiter(state: &ServerState) -> Arc<Installed> {
    let filled = async {
        loop {
            if let Some(installed) = state.routing_budgets.current() {
                return Arc::clone(installed);
            }
            yield_now().await;
        }
    };
    timeout(Duration::from_secs(2), filled).await.unwrap()
}

async fn close(state: &ServerState, tasks: &TaskTracker) {
    shutdown(tasks).await;
    let server = state.audit_sink.parts.tasks.lock().unwrap().clone();
    shutdown(&server).await;
}

// set_optional_pre_call_checks builds RouterBudgetLimiting over the router's rows once, and the next pick drops the spent deployment
#[tokio::test]
async fn runtime_install_adds_the_limiter_once_for_a_list_naming_it() {
    let (state, tasks) = booted(BOOT).await;
    assert!(state.routing_budgets.current().is_none());
    let completion = router_completion(&state).unwrap().completion;
    let routing = &completion.parts.routing;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing
        .select(&selection)
        .await
        .expect("no limiter runs before a list names it");
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(String::from("dep-spent")))
    );
    apply_checks(&state, &["router_budget_limiting"]);
    // the pick that reads the new list starts the install, so its own pool may still pass
    let _starting = routing.select(&selection).await;
    let first = installed_limiter(&state).await;
    let refused = routing
        .select(&selection)
        .await
        .expect_err("the budget filter drops the spent deployment");
    assert_eq!(listed(&state, CALLBACK_NAME), 1);
    assert!(refused.to_string().starts_with(CROSSED));
    // the same list again reconciles nothing, so the limiter stays the one the first list built
    apply_checks(&state, &["router_budget_limiting"]);
    routing
        .select(&selection)
        .await
        .expect_err("the kept limiter still drops the spent deployment");
    yield_now().await;
    assert!(Arc::ptr_eq(
        &first,
        state.routing_budgets.current().unwrap()
    ));
    assert_eq!(listed(&state, CALLBACK_NAME), 1);
    close(&state, &tasks).await;
    assert!(first.runtime.flushes.is_closed());
}

// router_budget_limiting is not runtime-toggleable, so a later list without it keeps filtering
#[tokio::test]
async fn runtime_install_keeps_the_limiter_through_a_list_without_it() {
    let (state, tasks) = booted(BOOT).await;
    let completion = router_completion(&state).unwrap().completion;
    let routing = &completion.parts.routing;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    apply_checks(&state, &["router_budget_limiting"]);
    let _starting = routing.select(&selection).await;
    let first = installed_limiter(&state).await;
    apply_checks(&state, &["prompt_caching"]);
    let refused = routing
        .select(&selection)
        .await
        .expect_err("the limiter stays after its name leaves the list");
    assert!(refused.to_string().starts_with(CROSSED));
    assert!(Arc::ptr_eq(
        &first,
        state.routing_budgets.current().unwrap()
    ));
    close(&state, &tasks).await;
}

// _get_router_deployment_budget_limiter finds the limiter startup built, so the list adds no second one
#[tokio::test]
async fn runtime_install_never_builds_a_second_limiter() {
    let yaml = format!("{BOOT}  optional_pre_call_checks: [router_budget_limiting]\n");
    let (state, tasks) = booted(&yaml).await;
    let startup = Arc::clone(state.routing_budgets.current().unwrap());
    let completion = router_completion(&state).unwrap().completion;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    apply_checks(&state, &["router_budget_limiting"]);
    // the startup limiter read the boot deployments, and register_deployment_budget is not part of this add
    completion
        .parts
        .routing
        .select(&selection)
        .await
        .expect("the startup limiter holds no budget for the row the database added");
    yield_now().await;
    assert!(Arc::ptr_eq(
        &startup,
        state.routing_budgets.current().unwrap()
    ));
    // startup registers its limiter in fill_registry, which this state never ran, so the list registered nothing
    assert_eq!(listed(&state, CALLBACK_NAME), 0);
    close(&state, &tasks).await;
}

#[tokio::test]
async fn an_existing_selection_service_sees_the_first_live_limiter() {
    let (state, tasks) = booted(BOOT).await;
    let completion = router_completion(&state).unwrap().completion;
    let routing = &completion.parts.routing;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    routing.select(&selection).await.unwrap();
    let router = state.shared.router.get().unwrap();
    let catalog = router.catalog_snapshot();
    let spec = catalog.models.first().unwrap();
    state.shared.router.budgets.registered(spec);
    assert!(state.routing_budgets.current().is_none());
    let _installed = installed_limiter(&state).await;
    let refused = routing.select(&selection).await.unwrap_err();
    assert!(refused.to_string().starts_with(CROSSED));
    state.shared.router.budgets.released("dep-spent");
    routing.select(&selection).await.unwrap();
    assert_eq!(listed(&state, CALLBACK_NAME), 1);
    close(&state, &tasks).await;
}
