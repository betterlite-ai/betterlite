use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::view::FullPrices;
use super::{CATALOG, CostService, ProviderFormulas};
use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::hf_config::HF_CONFIG_BASE_URL;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_models::tiered_pricing::Scalar;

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
    assert_eq!(service.lookup.load().caches.helper.cache_info().maxsize, 7);
}

pub(super) fn snapshot(raw: &str) -> Arc<CatalogSnapshot> {
    let bytes = raw.as_bytes();
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}
#[test]
fn full_prices_preserve_all_catalog_views() {
    let service = live_service(Arc::new(CatalogStore::from(snapshot(CATALOG))));
    let view = service.lookup.load();
    let prices = FullPrices(&view, None);
    let model = "gpt-4o";
    let provider = Some("openai");
    let has_rate = |record: &PriceRecord| {
        let rate = record.get("input_cost_per_token");
        matches!(rate, Some(Scalar::Number(price)) if price.to_string() == "0.001")
    };
    assert!(has_rate(&prices.raw_cost_map_entry(model).unwrap()));
    let info = prices.effective_model_info(model, provider).unwrap();
    assert!(has_rate(&info));
    let resolved = prices.effective_priced_model(model, provider).unwrap();
    assert!(has_rate(&resolved.record));
    assert_eq!(service.lookup.load().caches.helper.cache_info().misses, 0);
}

pub(super) fn live_service(store: Arc<CatalogStore>) -> Arc<CostService<ProviderFormulas>> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    let state = shared(store, transport(), BTreeMap::new()).unwrap();
    Slot::new(&config, &state).service.unwrap()
}
