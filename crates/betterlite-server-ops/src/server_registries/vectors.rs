use std::sync::{Arc, PoisonError, RwLock};

use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;

mod tests;

// litellm.vector_store_registry and litellm.vector_store_index_registry: readers branch on `is None`, so each stays None until a loader creates it
#[derive(Default)]
pub struct VectorStores {
    pub stores: RwLock<Option<VectorStoreRegistry>>,
    pub indexes: RwLock<Option<VectorStoreIndexRegistry>>,
}

impl VectorStores {
    // the registry as one request reads it, so a store a later load or sync adds reaches the next request
    #[must_use]
    pub fn store_snapshot(&self) -> Option<VectorStoreRegistry> {
        let held = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        held.as_ref().map(|live| VectorStoreRegistry {
            stores: live.stores.clone(),
            clock: Arc::clone(&live.clock),
            credentials: Arc::clone(&live.credentials),
        })
    }
}
