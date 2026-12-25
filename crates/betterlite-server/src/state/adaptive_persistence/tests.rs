#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_router::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences, AdaptiveRouterWeights,
};
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_persistence::load::cells_snapshot;
use betterlite_router::adaptive_persistence::service::AdaptivePersistenceParts;
use betterlite_router::bandit_math::initial_cell;
use betterlite_router::bandit_math::sampler::QualitySampler;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

// a database the load cannot reach, so the service keeps the priors it was built over
const UNREACHABLE: &str =
    "general_settings:\n  database_url: postgresql://adaptive:secret@127.0.0.1:1/adaptive\n";

fn router_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(UNREACHABLE)
    .expect("the router config")
}

fn server_state(config: &Config) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the chat executor");
    let shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .expect("the shared state"),
    );
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

fn general_tier_one() -> AdaptiveRouterPreferences {
    AdaptiveRouterPreferences {
        quality_tier: 1,
        strengths: vec![RequestType::General],
    }
}

// what a registered adaptive router hands the slot: one model whose preferences are tier 1, general strength
fn parts() -> AdaptivePersistenceParts {
    AdaptivePersistenceParts {
        router_name: "adaptive".to_owned(),
        config: AdaptiveRouterConfig {
            available_models: vec!["fast".to_owned()],
            weights: AdaptiveRouterWeights {
                quality: 0.6_f64,
                economy: 0.4_f64,
            },
        },
        preferences: IndexMap::from([("fast".to_owned(), general_tier_one())]),
        costs: IndexMap::new(),
        sampler: QualitySampler::Beta(Box::new(StdRng::seed_from_u64(2))),
    }
}

#[tokio::test]
async fn a_router_installs_a_service_over_the_parts_it_gives() {
    let config = router_config();
    let state = server_state(&config);
    let service = state
        .adaptive_persistence
        .service(&state, parts())
        .await
        .expect("the setup")
        .expect("a configured database installs a service");
    let cells = cells_snapshot(&service);
    let cell = cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General && cell.model == "fast")
        .expect("the fast cell");
    let prior = initial_cell(&general_tier_one(), RequestType::General).expect("the prior");
    assert_eq!(cell.alpha.to_bits(), prior.alpha.to_bits());
    assert_eq!(cell.beta.to_bits(), prior.beta.to_bits());
}

#[tokio::test]
async fn a_second_call_for_the_same_router_returns_the_installed_service() {
    let config = router_config();
    let state = server_state(&config);
    let slot = &state.adaptive_persistence;
    let first = slot.service(&state, parts()).await.unwrap().unwrap();
    let second = slot.service(&state, parts()).await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
}
