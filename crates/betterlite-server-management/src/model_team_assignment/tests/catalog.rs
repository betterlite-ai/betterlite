#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::io;

use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;

use super::super::catalog::LiveCostMap;
use super::support::{FakeLiveCostMap, FakeLoadedCatalog, cipher, number, object, sealed, text};
use crate::model_ptu_pricing::catalog::loaded_catalog_entry;

struct Source {
    entries: BTreeMap<String, JsonObject>,
}

impl ModelMetadataSource for Source {
    type Error = Infallible;

    fn get_model_info(
        &self,
        model: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, Infallible>> + Send {
        ready(Ok(self.entries.get(model).cloned()))
    }
}

struct FailingSource;

impl ModelMetadataSource for FailingSource {
    type Error = io::Error;

    fn get_model_info(
        &self,
        _model: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, io::Error>> + Send {
        ready(Err(io::Error::other("the catalog read failed")))
    }
}

fn catalog_entry() -> JsonObject {
    object(vec![("input_cost_per_token", number(5))])
}

#[tokio::test]
async fn a_live_source_lookup_returns_its_entry() {
    let mut entries = BTreeMap::new();
    entries.insert(String::from("gpt-4o"), catalog_entry());
    let source = Source { entries };
    let stored = object(vec![("model", text("gpt-4o"))]);
    let nothing = object(vec![]);
    assert_eq!(
        LiveCostMap::cost_entry(&source, &cipher(), &stored, &nothing).await,
        catalog_entry()
    );
    let missing = object(vec![("model", text("missing"))]);
    assert!(
        LiveCostMap::cost_entry(&source, &cipher(), &missing, &nothing)
            .await
            .is_empty()
    );
    assert!(
        LiveCostMap::cost_entry(&FailingSource, &cipher(), &stored, &nothing)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn cost_map_entry_prefers_a_base_model() {
    let mut entries = BTreeMap::new();
    entries.insert(String::from("gpt-4o-mini"), catalog_entry());
    let live = FakeLiveCostMap { entries };
    let stored_params = object(vec![("model", text("gpt-4o"))]);
    let incoming = object(vec![("base_model", text("gpt-4o-mini"))]);
    assert_eq!(
        LiveCostMap::cost_entry(&live, &cipher(), &stored_params, &incoming).await,
        catalog_entry()
    );
}

#[tokio::test]
async fn cost_map_entry_uses_the_decrypted_stored_model() {
    let mut entries = BTreeMap::new();
    entries.insert(String::from("gpt-4o"), catalog_entry());
    let live = FakeLiveCostMap { entries };
    let stored_params = object(vec![("model", text(&sealed("gpt-4o")))]);
    let incoming = object(vec![]);
    assert_eq!(
        LiveCostMap::cost_entry(&live, &cipher(), &stored_params, &incoming).await,
        catalog_entry()
    );
}

#[tokio::test]
async fn cost_map_entry_falls_back_to_the_stored_model() {
    let mut entries = BTreeMap::new();
    entries.insert(String::from("gpt-4o"), catalog_entry());
    let live = FakeLiveCostMap { entries };
    let stored_params = object(vec![("model", text(&sealed("gpt-4o")))]);
    let non_text_base = object(vec![("base_model", number(1))]);
    let non_text_model = object(vec![("model", number(1))]);
    assert_eq!(
        LiveCostMap::cost_entry(&live, &cipher(), &stored_params, &non_text_base).await,
        catalog_entry()
    );
    assert!(
        LiveCostMap::cost_entry(&live, &cipher(), &non_text_model, &object(vec![]))
            .await
            .is_empty()
    );
    assert!(
        LiveCostMap::cost_entry(&live, &cipher(), &object(vec![]), &object(vec![]))
            .await
            .is_empty()
    );
}

#[test]
fn loaded_catalog_entry_reads_the_lookup_key() {
    let mut entries = BTreeMap::new();
    entries.insert(String::from("key-1"), catalog_entry());
    let catalog = FakeLoadedCatalog { entries };
    assert_eq!(
        loaded_catalog_entry(&object(vec![("key", text("key-1"))]), &catalog),
        catalog_entry()
    );
    assert!(loaded_catalog_entry(&object(vec![("key", text("missing"))]), &catalog).is_empty());
    assert!(loaded_catalog_entry(&object(vec![("key", number(1))]), &catalog).is_empty());
    assert!(loaded_catalog_entry(&object(vec![("key", Json::Null)]), &catalog).is_empty());
    assert!(loaded_catalog_entry(&object(vec![]), &catalog).is_empty());
}
