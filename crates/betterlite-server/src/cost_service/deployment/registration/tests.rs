#![cfg(test)]

use std::error::Error as _;
use std::sync::Arc;

use betterlite_models::catalog::{CatalogError, ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_models::tiered_pricing::TieredPricingError;

use super::{RegistrationError, project, registered_store};

#[test]
fn registration_preserves_the_public_alias_winners() {
    let bytes = br#"{
        "first":{"aliases":["shared"]},
        "second":{"aliases":["first","shared","other"]}
    }"#;
    let snapshot = CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    };
    let rates = serde_json::from_str(r#"{"input_cost_per_token":7}"#).unwrap();
    let store = registered_store(&snapshot, "second".to_owned(), &rates).unwrap();
    let registered = store.load();
    assert_eq!(registered.catalog.lookup, snapshot.catalog.lookup);
    assert_eq!(
        registered.catalog.metadata("shared").unwrap().model,
        "first"
    );
    assert_eq!(
        registered.catalog.metadata("other").unwrap().model,
        "second"
    );
}

#[test]
fn malformed_registration_keeps_the_json_source() {
    let map = ModelCostMap::parse(br#"{"private":[]}"#).unwrap();
    let snapshot = CatalogSnapshot {
        catalog: Arc::default(),
        cost_map: Arc::new(map),
        provenance: CatalogProvenance::default(),
    };
    let error = registered_store(&snapshot, "private".to_owned(), &JsonObject::new()).unwrap_err();
    assert!(matches!(error, RegistrationError::Json(_)));
    assert!(error.source().unwrap().is::<serde_json::Error>());
}

#[test]
fn invalid_tier_bounds_keep_the_catalog_source() {
    let entry = serde_json::from_str(r#"{"tiered_pricing":[{"range":[false,10]}]}"#).unwrap();
    let error = project("private", entry).unwrap_err();
    assert!(matches!(error, RegistrationError::Catalog(_)));
    assert!(error.source().unwrap().is::<CatalogError>());
}

#[test]
fn overflowing_tier_rate_keeps_the_pricing_source() {
    let entry =
        serde_json::from_str(r#"{"tiered_pricing":[{"input_cost_per_token":"1e100"}]}"#).unwrap();
    let error = project("private", entry).unwrap_err();
    assert!(matches!(error, RegistrationError::Tier(_)));
    assert!(error.source().unwrap().is::<TieredPricingError>());
}

#[test]
fn registered_schedule_and_tier_rates_are_stored_as_numbers() {
    let snapshot = CatalogSnapshot {
        catalog: Arc::default(),
        cost_map: Arc::new(ModelCostMap::parse(b"{}").unwrap()),
        provenance: CatalogProvenance::default(),
    };
    let rates = serde_json::from_str(
        r#"{"off_peak_pricing":{"input_cost_per_token":"0.5"},"tiered_pricing":[{"output_cost_per_token":"0.25"}]}"#,
    )
    .unwrap();
    let store = registered_store(&snapshot, "private".to_owned(), &rates).unwrap();
    let registered = store.load();
    let stored = registered.cost_map.entries.get("private").unwrap().get();
    assert!(stored.contains(r#""input_cost_per_token":0.5"#), "{stored}");
    assert!(
        stored.contains(r#""output_cost_per_token":0.25"#),
        "{stored}"
    );
}
