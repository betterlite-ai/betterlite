use betterlite_core::api::vector_store_registry::repository::{
    PrismaVectorStoreDatabase, VectorStoreDatabase,
};
use betterlite_db::auxiliary_repository::bindings::ManagedVectorStoresTable as StoresBinding;
use betterlite_db::auxiliary_repository::repository::{PrismaTableRepository, TableError};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use crate::api::vector_management_boundaries::rows::VectorStoreRows;

// the proxy's own Postgres behind the two reads management needs: find_many by created_at and find_unique
pub struct PostgresVectorDatabase {
    pub stores: RoutedStores,
}

impl VectorStoreDatabase for PostgresVectorDatabase {
    #[cfg_attr(test, mutants::skip)]
    async fn stores(&self) -> Result<Vec<LiteLlmManagedVectorStore>, TableError> {
        VectorStoreDatabase::stores(&PrismaVectorStoreDatabase::new(
            Some(self.stores.client()),
            redis_config_change_publisher(None),
        ))
        .await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn indexes(&self) -> Result<Vec<LiteLlmManagedVectorStoreIndex>, TableError> {
        VectorStoreDatabase::indexes(&PrismaVectorStoreDatabase::new(
            Some(self.stores.client()),
            redis_config_change_publisher(None),
        ))
        .await
    }
}

impl VectorStoreRows for PostgresVectorDatabase {
    #[cfg_attr(test, mutants::skip)]
    async fn find_unique(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<LiteLlmManagedVectorStore>, TableError> {
        let repository = PrismaTableRepository::new(
            Some(self.stores.client()),
            redis_config_change_publisher(None),
            StoresBinding,
        );
        VectorStoreRows::find_unique(&repository, vector_store_id).await
    }
}
