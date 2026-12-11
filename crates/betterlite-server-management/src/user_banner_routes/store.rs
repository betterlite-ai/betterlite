use super::error::BannerError;
use async_trait::async_trait;
use betterlite_db::{
    auxiliary_repository::{
        repository::{PrismaClient, TableError},
        user_banner::UserBannerRepository,
    },
    database_replica::availability::Availability,
    postgres_store::session::PostgresStore,
};
use betterlite_redis::config_sync::publish::PublishChange;
use std::sync::Arc;

#[async_trait]
pub trait BannerStore: Send + Sync {
    async fn read(&self) -> Result<Option<String>, BannerError>;
    async fn save(&self, payload: &str) -> Result<(), BannerError>;
}

pub struct DatabaseBannerStore {
    pub store: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    pub publish: PublishChange<TableError>,
}

impl DatabaseBannerStore {
    fn repository(&self) -> UserBannerRepository<'_> {
        UserBannerRepository::new(
            Some(PrismaClient {
                writer: &self.store,
                reader: &self.store,
                availability: &self.availability,
            }),
            Arc::clone(&self.publish),
        )
    }
}

#[async_trait]
impl BannerStore for DatabaseBannerStore {
    async fn read(&self) -> Result<Option<String>, BannerError> {
        let raw = self.repository().get_raw_settings().await?;
        raw.map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(BannerError::Json)
    }

    async fn save(&self, payload: &str) -> Result<(), BannerError> {
        self.repository().upsert_settings(payload).await?;
        Ok(())
    }
}
