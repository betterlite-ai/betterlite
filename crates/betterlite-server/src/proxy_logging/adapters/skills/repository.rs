use betterlite_core::skills::store::SkillPage;
use betterlite_core::skills::store::repository::{
    PrismaSkillRepository, SkillRepository, SkillWrite,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use deadpool_postgres::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio_postgres::{Error, Row};
pub(super) const SKILL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const FIND_ONE_SQL: &str = concat!(
    "SELECT (to_jsonb(row) || jsonb_build_object('file_content', encode(row.file_content, 'base64')))::text ",
    "FROM \"LiteLLM_SkillsTable\" AS row WHERE row.skill_id = $1"
);
pub struct OwnedSkillRepository {
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) replica_availability: Availability,
    pub(super) lookup_timeout: Duration,
}
impl OwnedSkillRepository {
    #[must_use]
    pub fn new(database: Option<Arc<PostgresStore>>) -> Self {
        Self {
            database,
            replica_availability: Availability::default(),
            lookup_timeout: SKILL_LOOKUP_TIMEOUT,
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
        let row = repository.create(write).await?;
        Ok(plain_base64_row(row))
    }
    async fn find_unique(&self, skill_id: &str) -> Result<Option<SkillTable>, TableError> {
        let Some(store) = self.database.as_deref() else {
            return Err(TableError::Database(DbError::NoDbConnected));
        };
        let mut client = store.session().await?;
        let found = query_skill(&mut client, skill_id, self.lookup_timeout).await?;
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
async fn query_skill(
    client: &mut Client,
    skill_id: &str,
    lookup_timeout: Duration,
) -> Result<Option<SkillTable>, TableError> {
    let table_error = |source: Error| TableError::Database(backend(source));
    let transaction = client.transaction().await.map_err(table_error)?;
    let setting = statement_timeout_setting(lookup_timeout);
    transaction
        .query_one(
            "SELECT set_config('statement_timeout', $1, true)",
            &[&setting],
        )
        .await
        .map_err(table_error)?;
    let decoded = match transaction.query_opt(FIND_ONE_SQL, &[&skill_id]).await {
        Ok(Some(row)) => decode_skill_row(&row).map(Some),
        Ok(None) => Ok(None),
        Err(source) => Err(table_error(source)),
    };
    match decoded {
        Ok(skill) => {
            transaction.commit().await.map_err(table_error)?;
            Ok(skill)
        }
        Err(error) => {
            if let Err(rollback) = transaction.rollback().await {
                tracing::debug!(%rollback, "the skills lookup transaction could not roll back");
            }
            Err(error)
        }
    }
}
pub(super) fn statement_timeout_setting(lookup_timeout: Duration) -> String {
    let milliseconds = lookup_timeout
        .as_millis()
        .clamp(1_u128, u128::from(i32::MAX.unsigned_abs()));
    format!("{milliseconds}ms")
}
fn decode_skill_row(row: &Row) -> Result<SkillTable, TableError> {
    let text: String = row
        .try_get(0)
        .map_err(|source| TableError::Database(backend(source)))?;
    serde_json::from_str(&text).map_err(TableError::Row)
}
// PostgreSQL encode(bytea, 'base64') wraps lines at 76 columns, which the strict archive decoder rejects.
fn plain_base64_row(mut row: SkillTable) -> SkillTable {
    if let Some(content) = row.file_content.as_mut() {
        content.retain(|character| !character.is_ascii_whitespace());
    }
    row
}
