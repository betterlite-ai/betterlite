use std::sync::Arc;

use axum::http::Extensions;
use betterlite_models::price_lookup::PriceLookup as _;

use super::server_state;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::deps::runtime::ServicePrices;

const PRICED: &str = "gpt-4o";

#[tokio::test]
async fn mount_and_mount_public_share_one_runtime() {
    let state = server_state();
    let mounted = PassThroughState::new(&state).unwrap();
    let public = PassThroughState::new(&state).unwrap();
    let (first, _first_held) = mounted.routes.bound(&Extensions::new()).unwrap();
    let (second, _second_held) = public.routes.bound(&Extensions::new()).unwrap();
    let stored = state.shared.pass_through_logging.get().unwrap();
    assert!(Arc::ptr_eq(
        &first.handler.deps.worker,
        &second.handler.deps.worker
    ));
    assert!(Arc::ptr_eq(
        &first.handler.deps.worker,
        &stored.streaming.queue
    ));
}

#[tokio::test]
async fn every_family_reads_the_process_registries() {
    let state = server_state();
    let built = PassThroughState::new(&state).unwrap();
    let registries = &state.shared.config_sync.pass_through;
    assert!(Arc::ptr_eq(&built.registries, registries));
    assert!(Arc::ptr_eq(
        &built.ports.credentials.router,
        &registries.credentials
    ));
    assert!(Arc::ptr_eq(&built.routes.server, &state));
    assert!(Arc::ptr_eq(
        &built.ports.settings,
        &state.shared.general_settings
    ));
    assert!(Arc::ptr_eq(&built.model_cost, &state.shared.model_cost));
    assert!(Arc::ptr_eq(&built.secrets, &state.shared.secrets));
}

#[tokio::test]
async fn prices_answer_what_the_cost_service_lookup_answers() {
    let state = server_state();
    let service = state.cost_service.service.as_ref().unwrap();
    let prices = ServicePrices(Arc::clone(service));
    let lookup = &service.lookup;
    let resolved = prices.effective_model_info(PRICED, None).unwrap();
    let expected_info = lookup.effective_model_info(PRICED, None).unwrap();
    assert!(!resolved.is_empty());
    assert!(resolved.keys().eq(expected_info.keys()));
    let raw = prices.raw_cost_map_entry(PRICED).unwrap();
    let expected_raw = lookup.raw_cost_map_entry(PRICED).unwrap();
    assert!(!raw.is_empty());
    assert!(raw.keys().eq(expected_raw.keys()));
    let model = prices.effective_priced_model(PRICED, None).unwrap();
    let expected_priced = lookup.effective_priced_model(PRICED, None).unwrap();
    assert!(!model.record.is_empty());
    assert!(model.record.keys().eq(expected_priced.record.keys()));
}
