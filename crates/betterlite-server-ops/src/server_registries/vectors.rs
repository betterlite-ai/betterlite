use std::convert::Infallible;
use std::sync::{PoisonError, RwLock};

use betterlite_core::api::managed_store_access::lookup::ManagedStoreRegistry;
use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;

mod tests;

// litellm.vector_store_registry and litellm.vector_store_index_registry: readers branch on `is None`, so each stays None until a loader creates it
#[derive(Default)]
pub struct VectorStores {
    pub stores: RwLock<Option<VectorStoreRegistry>>,
    pub indexes: RwLock<Option<VectorStoreIndexRegistry>>,
}

// get_litellm_managed_vector_store asks the store registry only while one exists, then the shared cache
impl ManagedStoreRegistry for VectorStores {
    type Error = Infallible;

    fn lookup(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<LiteLlmManagedVectorStore>, Infallible> {
        self.stores
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or(Ok(None), |registry| registry.lookup(vector_store_id))
    }
}
