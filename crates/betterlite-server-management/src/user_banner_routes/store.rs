use super::error::BannerError;
use async_trait::async_trait;
use betterlite_db::{
    auxiliary_repository::{repository::TableError, user_banner::UserBannerRepository},
    database_replica::stores::RoutedStores,
};
use betterlite_redis::config_sync::publish::PublishChange;
use std::sync::Arc;

#[async_trait]
pub trait BannerStore: Send + Sync {
    async fn read(&self) -> Result<Option<String>, BannerError>;
    async fn save(&self, payload: &str) -> Result<(), BannerError>;
}

pub struct DatabaseBannerStore {
    pub stores: RoutedStores,
    pub publish: PublishChange<TableError>,
}

#[async_trait]
impl BannerStore for DatabaseBannerStore {
    async fn read(&self) -> Result<Option<String>, BannerError> {
        let raw = UserBannerRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
            .get_raw_settings()
            .await?;
        raw.map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(BannerError::Json)
    }

    async fn save(&self, payload: &str) -> Result<(), BannerError> {
        UserBannerRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
            .upsert_settings(payload)
            .await?;
        Ok(())
    }
}
