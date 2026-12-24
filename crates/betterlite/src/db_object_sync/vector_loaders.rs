use std::future::Future;
use std::sync::{PoisonError, RwLock};

use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;

use super::ports::DbObjectStoreError;

mod tests;

pub(super) trait RowRegistry {
    type Row;

    fn created(rows: Vec<Self::Row>) -> Self;

    fn merge(&mut self, row: Self::Row);
}

impl RowRegistry for VectorStoreRegistry {
    type Row = LiteLlmManagedVectorStore;

    fn created(rows: Vec<LiteLlmManagedVectorStore>) -> Self {
        let mut registry = Self::default();
        registry.stores.extend(rows);
        registry
    }

    // _init_vector_stores_in_db keeps the first record of an id the registry already has
    fn merge(&mut self, row: LiteLlmManagedVectorStore) {
        self.add_store(row);
    }
}

impl RowRegistry for VectorStoreIndexRegistry {
    type Row = LiteLlmManagedVectorStoreIndex;

    fn created(rows: Vec<LiteLlmManagedVectorStoreIndex>) -> Self {
        Self { indexes: rows }
    }

    // _init_vector_store_indexes_in_db upserts each index by name
    fn merge(&mut self, row: LiteLlmManagedVectorStoreIndex) {
        self.upsert(row);
    }
}

// _init_vector_stores_in_db and _init_vector_store_indexes_in_db: an empty table leaves the registry as it is, a None registry is created holding the rows, and an existing one merges each row
pub(super) async fn load_rows<Registry, Read>(read: Read, slot: &RwLock<Option<Registry>>)
where
    Registry: RowRegistry + Send + Sync,
    Read: Future<Output = Result<Vec<Registry::Row>, DbObjectStoreError>> + Send,
{
    let Some(rows) = table_rows(read).await else {
        return;
    };
    let mut registry = slot.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = registry.as_mut() {
        for row in rows {
            existing.merge(row);
        }
        return;
    }
    *registry = Some(Registry::created(rows));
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
