#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio_util::task::TaskTracker;

use super::error::ParallelLimiterError;
use super::{install, port_inputs};
use crate::proxy_logging::adapters::limiter::legacy::slot::InstalledLimiter;
use crate::proxy_logging::adapters::limiter::legacy::{LegacyLimiterInputs, legacy_limiter};
use crate::proxy_logging::state::ProxyLoggingError;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;
use crate::state::logging_wiring;
use crate::state::shared::Shared;

fn config_over(lookup: BTreeMap<String, String>) -> Config {
    ConfigLoader { lookup }.load("").unwrap()
}

fn legacy_config() -> Config {
    let lookup = BTreeMap::from([(LEGACY_RATE_LIMITING_VARIABLE.to_owned(), "true".to_owned())]);
    let config = config_over(lookup);
    assert!(config.sections.proxy_hook_selection.legacy_rate_limiting);
    config
}

fn executor_and_shared(config: &Config) -> (ChatExecutor, Arc<Shared>) {
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    (chat, shared)
}

// a ServerState as application() builds it, without the logging pipeline or the limiter
fn bare_state(config: &Config, keep_counters: bool) -> (Arc<ServerState>, ChatCalls) {
    let (chat, shared) = executor_and_shared(config);
    let executor = Arc::new(chat);
    let mut built = ServerState::new(config, Arc::clone(&executor), shared);
    if !keep_counters {
        built.token_limits = None;
    }
    let state = Arc::new(built);
    let calls = ChatCalls::new(config, executor, &state).unwrap();
    (state, calls)
}

async fn started(
    config: &Config,
    chat: ChatExecutor,
    shared: &Arc<Shared>,
    tasks: &TaskTracker,
) -> Arc<ServerState> {
    let (_router, state) = application(config, chat, Arc::clone(shared), tasks)
        .await
        .unwrap();
    state
}

async fn stop(state: &Arc<ServerState>, tasks: &TaskTracker) {
    logging_wiring::Slot::wiring(state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn parallel_limiter_installs_v3_once_when_selected() {
    let config = config_over(BTreeMap::new());
    assert!(!config.sections.proxy_hook_selection.legacy_rate_limiting);
    let (chat, shared) = executor_and_shared(&config);
    let tasks = TaskTracker::new();
    let state = started(&config, chat, &shared, &tasks).await;
    assert!(shared.proxy_logging.limiter.get().is_some());
    let calls = ChatCalls::new(&config, Arc::clone(&state.executor), &state).unwrap();
    let again = install(&state, &calls.counter, &tasks);
    assert!(matches!(
        again,
        Err(ParallelLimiterError::Install(
            ProxyLoggingError::LimiterAlreadyInstalled
        ))
    ));
    stop(&state, &tasks).await;
}

#[tokio::test]
async fn parallel_limiter_is_skipped_under_legacy() {
    let config = legacy_config();
    let (plain_chat, plain) = executor_and_shared(&config);
    let plain_tasks = TaskTracker::new();
    let plain_state = started(&config, plain_chat, &plain, &plain_tasks).await;
    assert!(plain.proxy_logging.limiter.inner.get().is_none());
    stop(&plain_state, &plain_tasks).await;
    let (legacy_chat, legacy) = executor_and_shared(&config);
    let legacy_tasks = TaskTracker::new();
    let limiter = legacy_limiter(LegacyLimiterInputs {
        usage_cache: legacy.proxy_logging.internal_usage_cache(),
        router: Arc::clone(&legacy.router),
        tasks: Arc::new(legacy_tasks.clone()),
        set_verbose: false,
    });
    legacy
        .proxy_logging
        .install_legacy_limiter(limiter)
        .unwrap();
    let legacy_state = started(&config, legacy_chat, &legacy, &legacy_tasks).await;
    assert!(matches!(
        legacy.proxy_logging.limiter.inner.get(),
        Some(InstalledLimiter::Legacy(_))
    ));
    stop(&legacy_state, &legacy_tasks).await;
}

#[tokio::test]
async fn parallel_limiter_inputs_are_the_shared_instances() {
    let lookup = BTreeMap::from([(
        "PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(),
        "3.5".to_owned(),
    )]);
    let config = config_over(lookup);
    let (state, calls) = bare_state(&config, true);
    let inputs = port_inputs(&state, &calls.counter).unwrap();
    let shared = &state.shared;
    let routing = state.token_limits.as_ref().unwrap();
    assert!(Arc::ptr_eq(&inputs.failure_counters, &routing.counters));
    assert!(Arc::ptr_eq(&inputs.tokenizer, &calls.counter));
    assert!(Arc::ptr_eq(&inputs.router, &shared.router));
    assert!(Arc::ptr_eq(&inputs.agents, &shared.agents.registry));
    assert!(ptr::addr_eq(
        Arc::as_ptr(&inputs.tag_cache),
        Arc::as_ptr(&shared.auth_cache)
    ));
    assert!(inputs.store.is_none());
    assert_eq!(inputs.deadline_seconds.to_bits(), 3.5_f64.to_bits());
}

#[tokio::test]
async fn port_inputs_carry_the_server_catalog() {
    let config = config_over(BTreeMap::new());
    let (state, calls) = bare_state(&config, true);
    let inputs = port_inputs(&state, &calls.counter).unwrap();
    let snapshot = state.shared.model_cost.load();
    assert!(Arc::ptr_eq(&inputs.catalog, &snapshot.catalog));
}

#[tokio::test]
async fn parallel_limiter_counts_with_the_chat_tokenizer() {
    let lookup = BTreeMap::from([("LITELLM_RATE_LIMIT_WINDOW_SIZE".to_owned(), "17".to_owned())]);
    let config = config_over(lookup);
    assert_eq!(config.sections.rate_limiter_settings.window_size, 17_i64);
    let (state, calls) = bare_state(&config, true);
    let tasks = TaskTracker::new();
    install(&state, &calls.counter, &tasks).unwrap();
    let installed = state.shared.proxy_logging.limiter.get().unwrap();
    assert!(ptr::addr_eq(
        Arc::as_ptr(&installed.limiter.input_tokens),
        Arc::as_ptr(&calls.counter)
    ));
    assert_eq!(
        installed.limiter.assembly.settings,
        config.sections.rate_limiter_settings
    );
}

#[tokio::test]
async fn parallel_limiter_stops_without_routing_counters() {
    let config = config_over(BTreeMap::new());
    let (state, calls) = bare_state(&config, false);
    let tasks = TaskTracker::new();
    let outcome = install(&state, &calls.counter, &tasks);
    assert!(matches!(
        outcome,
        Err(ParallelLimiterError::RoutingCounters)
    ));
    assert!(state.shared.proxy_logging.limiter.inner.get().is_none());
}
