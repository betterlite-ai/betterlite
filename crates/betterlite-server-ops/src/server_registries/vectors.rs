use std::sync::RwLock;

use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;

mod tests;

// litellm.vector_store_registry and litellm.vector_store_index_registry: readers branch on `is None`, so each stays None until a loader creates it
#[derive(Default)]
pub struct VectorStores {
    pub stores: RwLock<Option<VectorStoreRegistry>>,
    pub indexes: RwLock<Option<VectorStoreIndexRegistry>>,
}
