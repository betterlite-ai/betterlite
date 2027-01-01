#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

#[tokio::test]
async fn runtime_reads_the_shared_beta_loader() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let group = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(group));
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    assert!(Arc::ptr_eq(
        &runtime.catalog_store,
        &state.shared.model_cost
    ));
    assert!(Arc::ptr_eq(
        &runtime.catalogs,
        &state.shared.anthropic_catalogs
    ));
    assert!(Arc::ptr_eq(
        &runtime.beta,
        &state.shared.model_sync.beta_headers
    ));
    assert!(Arc::ptr_eq(
        &runtime.secrets.environment,
        &state.shared.live_secrets.environment
    ));
}
