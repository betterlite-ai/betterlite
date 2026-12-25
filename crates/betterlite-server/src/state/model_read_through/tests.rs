#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_server_base::route_read_through::ModelReadThrough;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

struct NeverFound;

#[async_trait::async_trait]
impl ModelReadThrough for NeverFound {
    async fn attempt_model(&self, _model: &str) -> bool {
        false
    }
}

fn state_over(read_through: Option<Arc<dyn ModelReadThrough>>) -> ServerState {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut group = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    group.model_sync.model_read_through = read_through;
    ServerState::new(&config, Arc::new(executor), Arc::new(group))
}

#[tokio::test]
async fn slot_takes_the_shared_read_through() {
    let given: Arc<dyn ModelReadThrough> = Arc::new(NeverFound);
    let state = state_over(Some(Arc::clone(&given)));
    let held = state.model_read_through.read_through.as_ref().unwrap();
    assert!(Arc::ptr_eq(held, &given));
}

#[tokio::test]
async fn slot_is_empty_without_a_shared_read_through() {
    let state = state_over(None);
    assert!(state.model_read_through.read_through.is_none());
}
