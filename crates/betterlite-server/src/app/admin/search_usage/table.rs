use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::search_tools::record::SearchToolRecord;
use betterlite_db::search_tools::table_client::postgres::PostgresSearchTools;
use betterlite_db::search_tools::table_client::{
    CreatedAtOrder, SearchToolCreate, SearchToolTableClient, SearchToolUpdate,
};
use betterlite_redis::config_sync::publish::PublishChange;

// prisma_client.db.litellm_searchtoolstable over the shared store; the table borrows it, so each call opens one
pub(super) struct SharedSearchTools {
    pub(super) db: Arc<PostgresStore>,
    pub(super) availability: Arc<Availability>,
    pub(super) publish: PublishChange<TableError>,
}

impl SharedSearchTools {
    fn table(&self) -> PostgresSearchTools<'_> {
        let client = PrismaClient {
            reader: &self.db,
            writer: &self.db,
            availability: &self.availability,
        };
        PostgresSearchTools::new(Some(client), Arc::clone(&self.publish))
    }
}

impl SearchToolTableClient for SharedSearchTools {
    async fn create(&self, data: SearchToolCreate) -> Result<SearchToolRecord, TableError> {
        self.table().create(data).await
    }

    async fn find_unique(
        &self,
        search_tool_id: &str,
    ) -> Result<Option<SearchToolRecord>, TableError> {
        self.table().find_unique(search_tool_id).await
    }

    async fn find_many(
        &self,
        order: Option<CreatedAtOrder>,
    ) -> Result<Vec<SearchToolRecord>, TableError> {
        self.table().find_many(order).await
    }

    async fn update(
        &self,
        search_tool_id: &str,
        data: SearchToolUpdate,
    ) -> Result<SearchToolRecord, TableError> {
        self.table().update(search_tool_id, data).await
    }

    async fn delete(&self, search_tool_id: &str) -> Result<SearchToolRecord, TableError> {
        self.table().delete(search_tool_id).await
    }
}
