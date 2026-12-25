#![cfg(test)]

use std::sync::Arc;

use betterlite_core::api::managed_store_access::lookup::ManagedStoreRegistry as _;
use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_openai::api::vector_store_records::records::pydantic::{
    IndexCreateLiteLlmParams, LiteLlmManagedVectorStoreIndex,
};
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;

use super::VectorStores;

fn index(name: &str) -> LiteLlmManagedVectorStoreIndex {
    LiteLlmManagedVectorStoreIndex {
        id: format!("id-{name}"),
        index_name: name.to_owned(),
        litellm_params: IndexCreateLiteLlmParams {
            vector_store_index: format!("{name}-index"),
            vector_store_name: String::from("store"),
        },
        index_info: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

fn store(vector_store_id: &str) -> LiteLlmManagedVectorStore {
    serde_json::from_str(&format!(r#"{{"vector_store_id":"{vector_store_id}"}}"#)).unwrap()
}

#[test]
fn vectors_registries_start_none() {
    let vector_stores = VectorStores::default();
    assert!(vector_stores.stores.read().unwrap().is_none());
    assert!(vector_stores.indexes.read().unwrap().is_none());
}

#[test]
fn vectors_clones_share_the_created_registries() {
    let vector_stores = Arc::new(VectorStores::default());
    let reader = Arc::clone(&vector_stores);
    let mut created = VectorStoreRegistry::default();
    created.add_store(store("vs-1"));
    *vector_stores.stores.write().unwrap() = Some(created);
    *vector_stores.indexes.write().unwrap() = Some(VectorStoreIndexRegistry {
        indexes: vec![index("docs")],
    });
    let stores = reader.stores.read().unwrap();
    let held = stores.as_ref().unwrap();
    assert!(held.store_by_id("vs-1").is_some());
    drop(stores);
    let indexes = reader.indexes.read().unwrap();
    assert!(indexes.as_ref().unwrap().contains_name("docs"));
}

#[test]
fn vectors_an_empty_created_registry_is_not_none() {
    let vector_stores = Arc::new(VectorStores::default());
    let reader = Arc::clone(&vector_stores);
    *vector_stores.indexes.write().unwrap() = Some(VectorStoreIndexRegistry::default());
    let indexes = reader.indexes.read().unwrap();
    assert!(indexes.as_ref().unwrap().indexes.is_empty());
    assert!(reader.stores.read().unwrap().is_none());
}

#[test]
fn vectors_a_snapshot_reads_the_registry_at_the_call() {
    let vector_stores = VectorStores::default();
    assert!(vector_stores.store_snapshot().is_none());
    let mut created = VectorStoreRegistry::default();
    created.add_store(store("vs-1"));
    *vector_stores.stores.write().unwrap() = Some(created);
    let first = vector_stores.store_snapshot().unwrap();
    vector_stores
        .stores
        .write()
        .unwrap()
        .as_mut()
        .unwrap()
        .add_store(store("vs-2"));
    assert!(first.store_by_id("vs-2").is_none());
    let second = vector_stores.store_snapshot().unwrap();
    assert!(second.store_by_id("vs-1").is_some());
    assert!(second.store_by_id("vs-2").is_some());
}

#[test]
fn vectors_lookup_answers_none_until_the_store_registry_exists() {
    let vector_stores = VectorStores::default();
    assert_eq!(vector_stores.lookup("vs-1").unwrap(), None);
    let mut created = VectorStoreRegistry::default();
    created.add_store(store("vs-1"));
    *vector_stores.stores.write().unwrap() = Some(created);

    let found = vector_stores.lookup("vs-1").unwrap().unwrap();

    assert_eq!(found.vector_store_id.as_deref(), Some("vs-1"));
    assert_eq!(vector_stores.lookup("vs-2").unwrap(), None);
}
