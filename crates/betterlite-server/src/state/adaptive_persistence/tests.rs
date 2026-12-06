#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_router::adaptive_classification::config::AdaptiveRouterPreferences;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_persistence::load::cells_snapshot;
use betterlite_router::bandit_math::initial_cell;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

// one adaptive router over one model whose deployment carries tier-1, general-strength preferences
const ROUTERS: &str = "general_settings:\n  database_url: postgresql://adaptive:secret@127.0.0.1:1/adaptive\nmodel_list:\n  - model_name: adaptive\n    litellm_params:\n      model: openai/gpt-4o-mini\n      adaptive_router_config:\n        available_models: [fast]\n        weights: {quality: 0.6, cost: 0.4}\n  - model_name: fast\n    litellm_params:\n      model: openai/gpt-4o-mini\n    model_info:\n      adaptive_router_preferences:\n        quality_tier: 1\n        strengths: [general]\n";

fn router_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ROUTERS)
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

#[tokio::test]
async fn a_configured_router_installs_a_service_with_its_deployments_preferences() {
    let config = router_config();
    let state = server_state(&config);
    let service = state
        .adaptive_persistence
        .service(&state, "adaptive", IndexMap::new())
        .await
        .expect("the setup")
        .expect("the configured router installs a service");
    let cells = cells_snapshot(&service);
    let cell = cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General && cell.model == "fast")
        .expect("the fast cell");
    let prior = initial_cell(
        &AdaptiveRouterPreferences {
            quality_tier: 1,
            strengths: vec![RequestType::General],
        },
        RequestType::General,
    )
    .expect("the prior");
    assert_eq!(cell.alpha.to_bits(), prior.alpha.to_bits());
    assert_eq!(cell.beta.to_bits(), prior.beta.to_bits());
}
