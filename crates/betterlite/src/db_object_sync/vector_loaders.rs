use std::future::Future;
use std::sync::PoisonError;

use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;

use super::DbObjectSync;
use super::ports::{DbObjectStore, DbObjectStoreError};

mod tests;

// _init_vector_stores_in_db: an empty table leaves the registry as it is, a None registry is created holding the rows, and an existing one adds each store, keeping the first record of an id it has
pub(super) async fn init_vector_stores(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let Some(stores) = table_rows(db.vector_stores_from_db()).await else {
        return;
    };
    let mut registry = sync
        .vector_stores
        .stores
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = registry.as_mut() {
        for store in stores {
            existing.add_store(store);
        }
        return;
    }
    let mut created = VectorStoreRegistry::default();
    created.stores.extend(stores);
    *registry = Some(created);
}

// _init_vector_store_indexes_in_db: the same, with each index upserted by name into an existing registry
pub(super) async fn init_vector_store_indexes(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let Some(indexes) = table_rows(db.vector_indexes_from_db()).await else {
        return;
    };
    let mut registry = sync
        .vector_stores
        .indexes
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = registry.as_mut() {
        for index in indexes {
            existing.upsert(index);
        }
        return;
    }
    *registry = Some(VectorStoreIndexRegistry { indexes });
}

// LiteLLM's index loader logs the store loader's text too, so both failures read the same
async fn table_rows<Row, Read>(read: Read) -> Option<Vec<Row>>
where
    Read: Future<Output = Result<Vec<Row>, DbObjectStoreError>>,
{
    match read.await {
        Ok(rows) => Some(rows).filter(|found| !found.is_empty()),
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_vector_stores_in_db - {error}"
            );
            None
        }
    }
}
