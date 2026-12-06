use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_db::finops::vantage_settings::VANTAGE_SETTINGS_PARAM_NAME;
use betterlite_db::finops::vantage_settings::VantageSettings as StoredSettings;
use betterlite_db::finops::vantage_settings::VantageSettingsWrite as StoredSettingsWrite;
use betterlite_db::finops::vantage_settings::get_vantage_settings;
use betterlite_db::finops::vantage_settings::set_vantage_settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;

#[derive(Debug, thiserror::Error)]
pub enum VantageStoreError {
    #[error(transparent)]
    Settings(#[from] SettingsRowError),
    #[error("the Vantage settings row cannot be deleted")]
    Delete(#[source] TableError),
}

// The Vantage settings rows the routes read, write and delete, as one seam the route tests can replace.
#[async_trait]
pub trait VantageSettingsStore: Send + Sync {
    async fn load(&self) -> Result<Option<StoredSettings>, VantageStoreError>;
    async fn save(&self, settings: &StoredSettingsWrite) -> Result<(), VantageStoreError>;
    async fn delete(&self) -> Result<bool, VantageStoreError>;
}

// B3075's encrypted settings row, through the cipher and the shared database the composition root passes in.
pub struct DatabaseVantageSettings {
    store: Arc<PostgresStore>,
    availability: Availability,
    cipher: Arc<DbCipher>,
}

impl DatabaseVantageSettings {
    #[must_use]
    pub fn new(
        store: Arc<PostgresStore>,
        availability: Availability,
        cipher: CipherSettings,
    ) -> Self {
        Self {
            store,
            availability,
            cipher: Arc::new(DbCipher {
                settings: cipher,
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
        }
    }

    fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        }
    }
}

#[async_trait]
impl VantageSettingsStore for DatabaseVantageSettings {
    async fn load(&self) -> Result<Option<StoredSettings>, VantageStoreError> {
        get_vantage_settings(Some(self.client()), self.cipher.as_ref())
            .await
            .map_err(VantageStoreError::from)
    }

    async fn save(&self, settings: &StoredSettingsWrite) -> Result<(), VantageStoreError> {
        set_vantage_settings(Some(self.client()), self.cipher.as_ref(), settings)
            .await
            .map_err(VantageStoreError::from)
    }

    async fn delete(&self) -> Result<bool, VantageStoreError> {
        let repository = ConfigRepository::new(Some(self.client()), false);
        let table = repository
            .table()
            .map_err(TableError::from)
            .map_err(VantageStoreError::Delete)?;
        let deleted = table
            .delete(VANTAGE_SETTINGS_PARAM_NAME.to_owned())
            .await
            .map_err(VantageStoreError::Delete)?;
        Ok(deleted.is_some())
    }
}
