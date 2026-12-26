use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_router::catalog_updates::entries::ModelEntry;
use jiff::tz::TimeZoneDatabase;

use super::construction::{CUSTOM_INPUT_COST, number, object, parts, plain, priced_deployment};
use crate::proxy_router::follow::CostMapFollow as _;
use crate::proxy_router::group_info::model_group_info;
use crate::proxy_router::model_info::RouterModelInfoLookup as _;
use crate::proxy_router::router::ProxyRouter;

const SWAPPED_PRICE: f64 = 0.25;

// a bare model the bundled map lacks, so no provider resolves for it until the swapped map lists it
const SWAPPED_MODEL: &str = "betterlite-swapped-model";

// the map a reload adopts: both openai models at one new price, and the bare model as an openai chat model
const SWAPPED_MAP: &str = r#"{
    "gpt-4o": {"litellm_provider": "openai", "mode": "chat", "max_tokens": 77, "input_cost_per_token": 0.25, "output_cost_per_token": 0.5},
    "gpt-4o-mini": {"litellm_provider": "openai", "mode": "chat", "max_tokens": 77, "input_cost_per_token": 0.25, "output_cost_per_token": 0.5},
    "betterlite-swapped-model": {"litellm_provider": "openai", "mode": "chat", "max_tokens": 77, "input_cost_per_token": 0.25, "output_cost_per_token": 0.5}
}"#;

// a live router over the server's one store, which starts with the bundled map
fn router_over_bundled(entries: Vec<ModelEntry>) -> (ProxyRouter, Arc<CatalogStore>) {
    let store = Arc::new(CatalogStore::bundled());
    let router = ProxyRouter::build_over(
        parts(entries, None, TimeZoneDatabase::from_env()),
        Arc::clone(&store),
    )
    .expect("the router builds");
    (router, store)
}

// a reload's swap: the store takes the catalog and raw map parsed from the same bytes, then the router follows it
fn swap(router: &ProxyRouter, store: &CatalogStore) {
    let bytes = SWAPPED_MAP.as_bytes();
    let snapshot = Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).expect("the catalog")),
        cost_map: Arc::new(ModelCostMap::parse(bytes).expect("the raw map")),
        provenance: CatalogProvenance::default(),
    });
    store.store(Arc::clone(&snapshot));
    router
        .follow(&snapshot)
        .expect("the router follows the swap");
}

#[test]
fn follow_gives_a_bundled_only_model_the_new_price() {
    let (router, store) = router_over_bundled(vec![plain("chat", "openai/gpt-4o")]);
    let before = router
        .model_info("gpt-4o-mini", Some("openai"))
        .expect("the bundled map has the model");
    assert_ne!(number(&before, "input_cost_per_token"), Some(SWAPPED_PRICE));
    swap(&router, &store);
    let after = router
        .model_info("gpt-4o-mini", Some("openai"))
        .expect("the swapped map has the model");
    assert_eq!(number(&after, "input_cost_per_token"), Some(SWAPPED_PRICE));
}

#[test]
fn follow_keeps_a_deployment_s_own_input_cost() {
    let (router, store) = router_over_bundled(vec![priced_deployment()]);
    swap(&router, &store);
    let registry = router.registry.lock().unwrap();
    let by_id = object(&registry.model_cost, "deploy-price");
    assert_eq!(
        number(by_id, "input_cost_per_token"),
        Some(CUSTOM_INPUT_COST)
    );
    let shared = object(&registry.model_cost, "gpt-4o");
    assert_eq!(number(shared, "input_cost_per_token"), Some(SWAPPED_PRICE));
    drop(registry);
    let served = router.cost_map_snapshot();
    assert!(served.entries.contains_key("deploy-price"));
}

#[test]
fn follow_rebuilds_a_cached_model_group_info() {
    let (router, store) = router_over_bundled(vec![plain("swapped-group", SWAPPED_MODEL)]);
    let before = model_group_info(&router, "swapped-group").expect("the group info read succeeds");
    assert!(before.is_none());
    swap(&router, &store);
    let after = model_group_info(&router, "swapped-group")
        .expect("the group info read succeeds")
        .expect("the group the swap resolved has its deployment");
    assert_eq!(after.model_group, "swapped-group");
}

#[test]
fn follow_adds_a_config_entry_the_new_map_resolves() {
    let (router, store) = router_over_bundled(vec![plain("swapped-group", SWAPPED_MODEL)]);
    let before = router.catalog_snapshot();
    assert!(before.models.is_empty());
    assert_eq!(before.provider_unresolved.len(), 1);
    swap(&router, &store);
    let after = router.catalog_snapshot();
    assert!(after.provider_unresolved.is_empty());
    let names: Vec<&str> = after
        .models
        .iter()
        .map(|spec| spec.model_name.as_str())
        .collect();
    assert_eq!(names, ["swapped-group"]);
}
