use std::sync::Arc;

use betterlite_core::skills::store::SkillPage;
use betterlite_core::skills::store::repository::{
    PrismaSkillRepository, SkillRepository, SkillWrite,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

pub(super) struct OwnedSkillRepository {
    database: Option<Arc<PostgresStore>>,
    replica_availability: Availability,
}

impl OwnedSkillRepository {
    #[must_use]
    pub(super) fn new(database: Option<Arc<PostgresStore>>) -> Self {
        Self {
            database,
            replica_availability: Availability::default(),
        }
    }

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
        repository.create(write).await
    }

    async fn find_unique(&self, skill_id: &str) -> Result<Option<SkillTable>, TableError> {
        let repository = self.repository();
        repository.find_unique(skill_id).await
    }

    async fn find_many(
        &self,
        page: SkillPage,
        created_by: Option<Vec<String>>,
    ) -> Result<Vec<SkillTable>, TableError> {
        let repository = self.repository();
        repository.find_many(page, created_by).await
    }

    async fn delete(&self, skill_id: &str) -> Result<(), TableError> {
        let repository = self.repository();
        repository.delete(skill_id).await
    }
}
