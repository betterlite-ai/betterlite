use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_server_management::config_override_support::persist::DatabaseConfigOverrideStore;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::cyberark_config_routes::store::CyberArkStore as _;
use betterlite_server_ops::vault_config_routes::store::VaultStore as _;
use tokio::time::timeout;

use super::DatabaseSettingsReloads;
use super::beta_headers::config_client;
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_ops::db_settings_reload::ports::SettingsRows;

use crate::deployment_sync::ports::DatabaseHandle;

const LITELLM_SETTINGS_PARAM: &str = "litellm_settings";

#[async_trait]
impl<Memory: MemoryCacheOps> SettingsRows for DatabaseSettingsReloads<'_, Memory> {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, DbError> {
        let client = config_client(&self.handle);
        let operations = self.ports.operations(&client);
        let store = TableConfigParamStore {
            operations: &operations,
        };
        let row = self
            .config_cache
            .get(&store, LITELLM_SETTINGS_PARAM)
            .await
            .map_err(|source| fault(ErrorType::Other, source.to_string()))?;
        // A request can finish indexing tools while the settings read is pending.
        self.semantic_filter.refresh_readiness().await;
        row.map(|found| serde_json::to_value(found.param_value))
            .transpose()
            .map_err(|source| fault(ErrorType::Other, source.to_string()))
    }

    async fn config_override(&self, kind: OverrideKind) -> Result<Option<JsonValue>, DbError> {
        let store = DatabaseConfigOverrideStore {
            store: Arc::clone(&self.handle.store),
            availability: availability_snapshot(&self.handle.availability),
        };
        let read = async {
            match kind {
                OverrideKind::HashicorpVault => store.read().await,
                OverrideKind::CyberArk => store.fetch().await,
            }
        };
        match timeout(self.override_timeout, read).await {
            Ok(Ok(value)) => Ok(value.filter(|stored| !stored.is_null())),
            Ok(Err(TableError::Database(source))) => Err(native_fault(&source)),
            Ok(Err(source)) => Err(fault(ErrorType::Other, source.to_string())),
            Err(_) => Err(fault(
                ErrorType::Deadline,
                "config override read timed out".to_owned(),
            )),
        }
    }
}

pub(super) const fn fault(error_type: ErrorType, message: String) -> DbError {
    DbError {
        error_type,
        message,
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

#[must_use]
pub(super) fn availability_snapshot(availability: &Availability) -> Availability {
    Availability {
        reader_unavailable: AtomicBool::new(availability.reader_unavailable.load(Ordering::SeqCst)),
        writer_unavailable: AtomicBool::new(availability.writer_unavailable.load(Ordering::SeqCst)),
    }
}

pub(super) fn sso_settings(handle: &DatabaseHandle) -> DatabaseSsoSettings {
    DatabaseSsoSettings {
        store: Arc::clone(&handle.store),
        availability: availability_snapshot(&handle.availability),
    }
}

pub(super) fn native_fault(source: &NativeDbError) -> DbError {
    let kind = if is_native_transport_error(source) {
        ErrorType::Connect
    } else {
        ErrorType::Other
    };
    fault(kind, source.to_string())
}
