#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::Slot;
use crate::server::chat_setup::chat_executor;
use crate::server::logging_start::start_logging;
use crate::server::shared_state::shared;
use crate::state::ServerState;

fn server_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let group = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(group),
    ))
}

fn built(state: &ServerState) -> LoggingWiring {
    start_logging(
        &state.config,
        Arc::clone(&state.shared.callbacks),
        Arc::clone(&state.shared.stream_assembler),
    )
    .unwrap()
}

#[tokio::test]
async fn install_hands_the_pipeline_to_the_lock_events() {
    let state = server_state();
    assert!(state.shared.model_sync.lock_events.get().is_none());
    let wiring = Slot::install(&state, built(&state));
    let events = state.shared.model_sync.lock_events.get().unwrap();
    assert!(Arc::ptr_eq(events, &wiring.pipeline));
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn install_keeps_the_pipeline_a_slot_already_holds() {
    let state = server_state();
    let first = Slot::install(&state, built(&state));
    let second = Slot::install(&state, built(&state));
    let events = state.shared.model_sync.lock_events.get().unwrap();
    assert!(Arc::ptr_eq(events, &first.pipeline));
    assert!(!Arc::ptr_eq(events, &second.pipeline));
    first.pipeline.stop().await;
    second.pipeline.stop().await;
}

#[tokio::test]
async fn wiring_without_an_install_leaves_the_lock_events_empty() {
    let state = server_state();
    let wiring = Slot::wiring(&state).unwrap();
    assert!(state.shared.model_sync.lock_events.get().is_none());
    wiring.pipeline.stop().await;
}
