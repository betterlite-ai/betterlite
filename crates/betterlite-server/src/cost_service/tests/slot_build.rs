use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::model_metadata_resolution::hf_config::HF_CONFIG_BASE_URL;
use betterlite_models::source::CatalogStore;

use super::transport;
use crate::server::shared_state::shared;
use crate::state::cost_service::Slot;

#[test]
fn the_slot_builds_the_shared_service_from_the_bundled_catalog() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("TOGETHER_AI_4_B".to_owned(), "6".to_owned())]),
    }
    .load("litellm_settings:\n  DEFAULT_MAX_LRU_CACHE_SIZE: 7\n")
    .expect("the configured cache size loads");
    let state = shared(
        Arc::new(CatalogStore::bundled()),
        transport(),
        BTreeMap::new(),
    )
    .unwrap();
    let slot = Slot::new(&config, &state);
    let service = slot.service.unwrap();
    assert_eq!(service.tiers.chat, [6, 8, 21, 41, 80, 110]);
    let hf = service.hf.as_ref().unwrap();
    assert_eq!(hf.base_url.as_str(), HF_CONFIG_BASE_URL);
    assert!(Arc::ptr_eq(&hf.client.policy, &state.http.policy));
    assert!(Arc::ptr_eq(&hf.client.deployments, &state.http.deployments));
    let caches = service.lookup.caches(&service.lookup.model_cost.load());
    assert_eq!(caches.cache.cache_info().maxsize, 7);
}
