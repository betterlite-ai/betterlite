#![cfg(test)]

use std::sync::Arc;

use betterlite_context::anthropic_catalog_lookup::exact_capability;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};

use super::LiveCatalog;

// a store over a catalog the test parsed, with an empty cost map and so an empty raw map
pub(crate) fn store_over(catalog: Arc<ModelCatalog>) -> Arc<CatalogStore> {
    let snapshot = CatalogSnapshot {
        catalog,
        cost_map: Arc::default(),
        provenance: CatalogProvenance::default(),
    };
    Arc::new(CatalogStore::from(Arc::new(snapshot)))
}

// the model a test's swapped map carries and the bundled map lacks
pub(crate) const SWAPPED_MODEL: &str = "betterlite-swapped-model";

// a reload's swap: the catalog and its raw map from the same bytes
pub(crate) fn snapshot_from(map: &str) -> Arc<CatalogSnapshot> {
    let bytes = map.as_bytes();
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}

#[test]
fn live_catalog_follows_a_swapped_cost_map() {
    let live = LiveCatalog::default();
    let before = live.load();
    assert!(before.raw.get(SWAPPED_MODEL).is_none());
    assert!(Arc::ptr_eq(&before.raw, &live.load().raw));
    let map = format!(
        r#"{{"{SWAPPED_MODEL}": {{"litellm_provider": "anthropic", "supports_fast_mode": true}}}}"#
    );
    live.store.store(snapshot_from(&map));
    let after = live.load();
    let flag = exact_capability(&after.raw, SWAPPED_MODEL, "supports_fast_mode").unwrap();
    assert_eq!(flag, Some(true));
}

#[test]
fn live_catalog_clones_share_the_derived_raw_map() {
    let live = LiveCatalog::bundled_map(Arc::default());
    let other = live.clone();
    assert!(Arc::ptr_eq(&live.load().raw, &other.load().raw));
    assert!(live.load().raw.contains_key("claude-sonnet-4-5"));
}
