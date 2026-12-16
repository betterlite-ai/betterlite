use std::sync::Arc;
use std::time::Duration;

use betterlite_core::skills::store::SkillPage;
use betterlite_core::skills::store::repository::{
    PrismaSkillRepository, SkillRepository, SkillWrite,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use deadpool_postgres::{PoolError, TimeoutType};
use tokio::time::timeout;

pub(super) const SKILL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct OwnedSkillRepository {
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) replica_availability: Availability,
    pub(super) lookup_timeout: Duration,
}

impl OwnedSkillRepository {
    fn repository(&self) -> PrismaSkillRepository<'_> {
        let client = self.database.as_deref().map(|store| PrismaClient {
            writer: store,
            reader: store,
            availability: &self.replica_availability,
        });
        PrismaSkillRepository::new(client, redis_config_change_publisher(None))
    }
}

impl SkillRepository for OwnedSkillRepository {
    fn availability(&self) -> Result<(), TableError> {
        let repository = self.repository();
        repository.availability()
    }

    async fn create(&self, write: SkillWrite) -> Result<SkillTable, TableError> {
        let repository = self.repository();
        let row = repository.create(write).await?;
        Ok(plain_base64_row(row))
    }

    async fn find_unique(&self, skill_id: &str) -> Result<Option<SkillTable>, TableError> {
        let repository = self.repository();
        let found = timeout(self.lookup_timeout, repository.find_unique(skill_id))
            .await
            .map_err(|_elapsed| lookup_timeout())??;
        Ok(found.map(plain_base64_row))
    }

    async fn find_many(
        &self,
        page: SkillPage,
        created_by: Option<Vec<String>>,
    ) -> Result<Vec<SkillTable>, TableError> {
        let repository = self.repository();
        let rows = repository.find_many(page, created_by).await?;
        Ok(rows.into_iter().map(plain_base64_row).collect())
    }

    async fn delete(&self, skill_id: &str) -> Result<(), TableError> {
        let repository = self.repository();
        repository.delete(skill_id).await
    }
}

const fn lookup_timeout() -> TableError {
    TableError::Database(DbError::Pool {
        source: PoolFailure {
            driver: PoolError::Timeout(TimeoutType::Wait),
        },
    })
}

// PostgreSQL encode(bytea, 'base64') wraps lines at 76 columns, which the strict archive decoder rejects.
fn plain_base64_row(mut row: SkillTable) -> SkillTable {
    if let Some(content) = row.file_content.as_mut() {
        content.retain(|character| !character.is_ascii_whitespace());
    }
    row
}
