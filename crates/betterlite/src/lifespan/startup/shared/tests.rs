#![cfg(test)]

use std::sync::Arc;

use betterlite_core::model_catalog_fetch::FetchError;

use crate::lifespan::error::LifespanError;
use crate::lifespan::tests::handoff_support::{HandoffSetup, PLAIN, start_handoff};

#[tokio::test]
async fn catalog_seed_start_shares_one_store_from_the_executor_to_model_sync() {
    let handoff = start_handoff(PLAIN).await;
    let startup = handoff.startup.as_ref().unwrap();
    let store = &startup.chat.model_cost;
    let cost_map = &startup.started.model_sync.cost_map;
    assert!(Arc::ptr_eq(store, &cost_map.current));
    assert!(!store.load().catalog.entries.is_empty());
    handoff.stop().await;
}

#[tokio::test]
async fn catalog_seed_start_periodic_reloads_start_from_the_seeded_load_time() {
    let handoff = start_handoff(PLAIN).await;
    let startup = handoff.startup.as_ref().unwrap();
    let seeded = startup.chat.model_cost.load();
    let loaded_at = seeded
        .provenance
        .loaded_at
        .expect("the seed stamps its load");
    let reloads = &startup.started.periodic_reloads;
    assert_eq!(reloads.cost_map_loaded_at(), loaded_at);
    handoff.stop().await;
}

#[tokio::test]
async fn catalog_seed_start_stops_on_a_broken_proxy_environment() {
    let setup = HandoffSetup {
        environment: &[("AIOHTTP_TRUST_ENV", "maybe")],
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let Some(LifespanError::Step(error)) = handoff.startup.as_ref().err() else {
        panic!("a proxy environment the fetch cannot read should stop the start");
    };
    assert_eq!(error.step, "catalog_fetch");
    let source = error.source.downcast_ref::<FetchError>().unwrap();
    assert!(matches!(source, FetchError::Proxy { .. }));
    handoff.close().await;
}
