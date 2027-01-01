use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server::routing::budget_windows::PeriodParser;
use betterlite_server::routing::routing_budgets::install;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::shared_state::shared_from_process;
use betterlite_server::state::ServerState;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio_util::task::TaskTracker;

use super::{HandleRouter, deployment, router};

pub(super) async fn installed() -> (Arc<ServerState>, HandleRouter, TaskTracker) {
    let environment = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("router_settings: {optional_pre_call_checks: [router_budget_limiting]}")
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    let (_handle, mut port) = router();
    port.handle = Arc::clone(&state.shared.router);
    let tasks = TaskTracker::new();
    let database = TimeZoneDatabase::none();
    let parser = PeriodParser {
        now: DateTime::UNIX_EPOCH,
        timezone: None,
        database: &database,
    };
    install(&state, &tasks, parser, Arc::new(|| 10.0_f64)).await;
    (state, port, tasks)
}

pub(super) fn entry(amount: &str) -> JsonObject {
    let mut row = deployment("chat", "live");
    let Some(Json::Object(params)) = row.get_mut("litellm_params") else {
        panic!("missing deployment parameters");
    };
    params.insert("max_budget".to_owned(), Json::Text(amount.to_owned()));
    params.insert("budget_duration".to_owned(), Json::Text("1h".to_owned()));
    row
}
