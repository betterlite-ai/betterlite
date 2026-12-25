use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::settings::DbRow;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::credential::{CredentialError, CredentialsRepository};
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::db_row_decrypt::rows::read_model_rows as read_rows_from_db;
use betterlite_server_management::ui_settings_state::decode::decode_stored_ui_settings;
use betterlite_server_management::ui_settings_state::projection::GeneralSettingsTarget;
use betterlite_server_management::ui_settings_state::repository::{
    DatabaseUiSettingsRepository, UiSettingsRepository,
};

use super::ports::{CredentialRows, ModelRows, NonLlmSync, UiSettingsSync};
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::ports::DbObjectStore;
use crate::startup_checks::ui_settings::sync_ui_settings as apply_ui_settings;

// sync_ui_settings_to_general_settings: the stored row reaches general_settings before the reconcile lock is taken
pub struct DatabaseUiSettings;

#[async_trait]
impl UiSettingsSync for DatabaseUiSettings {
    async fn sync_ui_settings(&self, db: Option<PrismaClient<'_>>, state: &mut OverlayState) {
        let Some(client) = db else {
            return;
        };
        let repository = RecordingUiSettingsRepository {
            inner: DatabaseUiSettingsRepository {
                store: client.writer,
                availability: client.availability,
            },
            applied: AtomicBool::new(false),
        };
        let mut flags = UiSettingsDict::new();
        apply_ui_settings(Some(&repository), GeneralSettingsTarget::Map(&mut flags)).await;
        if !repository.applied.load(Ordering::SeqCst) {
            return;
        }
        let live = state.live_config();
        let mut config = live.lock().await;
        config
            .general_settings
            .apply_db_row(DbRow::UiSettings, flags);
        drop(config);
    }
}

struct RecordingUiSettingsRepository<'db> {
    inner: DatabaseUiSettingsRepository<'db>,
    applied: AtomicBool,
}

#[async_trait]
impl UiSettingsRepository for RecordingUiSettingsRepository<'_> {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        let stored = self.inner.stored_ui_settings().await;
        // sync_ui_settings applies the flags only when the row decodes, so a failed read or decode leaves the store untouched.
        let applied = match &stored {
            Ok(None) => true,
            Ok(Some(text)) => decode_stored_ui_settings(text.as_bytes()).is_ok(),
            Err(_) => false,
        };
        self.applied.store(applied, Ordering::SeqCst);
        stored
    }
}

// _get_models_from_db: B8382's reader already writes the failure log and answers None
pub struct DatabaseModelRows;

#[async_trait]
impl ModelRows for DatabaseModelRows {
    async fn read_model_rows(&self, db: Option<PrismaClient<'_>>) -> Option<Vec<ProxyModelTable>> {
        read_rows_from_db(db).await
    }
}

// CredentialsRepository(WriterPinnedClient(prisma_client.db)).find_all()
pub struct DatabaseCredentialRows;

#[async_trait]
impl CredentialRows for DatabaseCredentialRows {
    async fn read_credentials(
        &self,
        db: Option<PrismaClient<'_>>,
    ) -> Result<Vec<JsonData>, CredentialError> {
        let Some(client) = db else {
            return Err(CredentialError::Database(DbError::NoDbConnected));
        };
        let repository = CredentialsRepository::new(
            Some(pinned_to_writer(client)),
            redis_config_change_publisher::<TableError>(None),
        );
        repository.find_all().await
    }
}

// B8382's WriterPinnedClient: a healthy writer also serves the read, a degraded one leaves the reader routing in place
fn pinned_to_writer(client: PrismaClient<'_>) -> PrismaClient<'_> {
    if client
        .availability
        .writer_unavailable
        .load(Ordering::SeqCst)
    {
        return client;
    }
    PrismaClient {
        writer: client.writer,
        reader: client.writer,
        availability: client.availability,
    }
}

// _init_non_llm_objects_in_db: B8384's sync, skipped when startup found no database
pub struct DatabaseNonLlmObjects {
    pub sync: Arc<DbObjectSync>,
    pub database: Option<Arc<dyn DbObjectStore>>,
}

#[async_trait]
impl NonLlmSync for DatabaseNonLlmObjects {
    async fn sync_non_llm_objects(&self) {
        let Some(database) = &self.database else {
            return;
        };
        self.sync.sync_non_llm_objects(database.as_ref()).await;
    }
}
