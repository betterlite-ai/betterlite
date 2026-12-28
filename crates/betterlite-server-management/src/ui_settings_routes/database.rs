use async_trait::async_trait;
use betterlite_db::auxiliary_repository::bindings::UISettings;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableError,
};
use betterlite_db::auxiliary_repository::user_banner::{BannerActions, UiSettingsRow};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::config_sync::table_actions::TableActions as _;

use crate::ui_settings_state::repository::{
    DatabaseUiSettingsRepository, UI_SETTINGS_ROW_ID, UiSettingsRepository as _,
};

use super::ports::UiSettingsStore;

// The ui_settings row through B1659's read and B726's upsert, over prisma_client.db.
pub struct DatabaseUiSettingsStore<'db> {
    pub client: PrismaClient<'db>,
}

#[async_trait]
impl UiSettingsStore for DatabaseUiSettingsStore<'_> {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        let repository = DatabaseUiSettingsRepository {
            client: self.client,
        };
        repository.stored_ui_settings().await
    }

    async fn upsert_ui_settings(&self, settings: &str) -> Result<(), TableError> {
        let repository = PrismaTableRepository::new(
            Some(self.client),
            redis_config_change_publisher(None),
            UISettings,
        );
        let table = repository.table(|access| BannerActions { access })?;
        let row = UiSettingsRow {
            id: UI_SETTINGS_ROW_ID.to_owned(),
            ui_settings: settings.to_owned(),
        };
        drop(table.upsert(UI_SETTINGS_ROW_ID.to_owned(), row).await?);
        Ok(())
    }
}
