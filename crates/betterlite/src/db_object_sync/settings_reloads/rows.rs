use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::bindings::ConfigOverrides;
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::generic::{FilterValue, GenericFilter, GenericReads as _};
use betterlite_db::table_ops::rows::{RowDecoder, RowError};
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::db_settings_reload::ports::{
    ConfigReadError, OverrideReadError, SettingsRowError, SettingsRows,
};
use serde::Deserialize;
use std::convert::Infallible;

use super::DatabaseSettingsReloads;
use super::beta_headers::{SILENT_FAILURES, config_client};
use crate::deployment_sync::ports::DatabaseHandle;

const LITELLM_SETTINGS_PARAM: &str = "litellm_settings";

fn cache_failure(source: ConfigParamCacheError) -> ConfigReadError {
    let database = if source
        .database_source()
        .is_some_and(is_native_transport_error)
    {
        fault(
            ErrorType::Connect,
            "settings database unavailable".to_owned(),
        )
    } else {
        fault(ErrorType::Other, "settings cache read failed".to_owned())
    };
    Box::new(SettingsRowError { database, source })
}

fn override_failure(source: TableOpsError<Infallible>) -> OverrideReadError {
    let database = match &source {
        TableOpsError::Timeout { .. } => fault(
            ErrorType::Deadline,
            "config override read timed out".to_owned(),
        ),
        TableOpsError::Database { source: driver } if is_native_transport_error(driver) => fault(
            ErrorType::Connect,
            "override database unavailable".to_owned(),
        ),
        TableOpsError::Database { .. }
        | TableOpsError::NoDbConnected
        | TableOpsError::MissingAttribute { .. }
        | TableOpsError::Lookup { .. }
        | TableOpsError::MissingField { .. }
        | TableOpsError::WrongType { .. }
        | TableOpsError::Encode { .. } => {
            fault(ErrorType::Other, "config override read failed".to_owned())
        }
    };
    Box::new(SettingsRowError { database, source })
}

// Unlike the route readers, GenericReads bounds the statement and discards a timed-out client.
struct OverrideFilter(OverrideKind);

impl GenericFilter for OverrideFilter {
    type Row = OverrideRow;
    const ATTRIBUTE: &'static str = ConfigOverrides::NAME;
    const TABLE: &'static str = ConfigOverrides::TABLE;

    fn parts(&self) -> (&'static str, FilterValue<'_>) {
        ("config_type", FilterValue::Text(self.0.as_str()))
    }
}

#[derive(Deserialize)]
struct OverrideRow {
    config_value: Option<JsonValue>,
}

impl RowDecoder for OverrideRow {
    fn decode_row(text: &str) -> Result<Self, RowError> {
        serde_json::from_str(text).map_err(RowError::Model)
    }
}

#[async_trait]
impl<Memory: MemoryCacheOps> SettingsRows for DatabaseSettingsReloads<'_, Memory> {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, ConfigReadError> {
        let client = config_client(&self.handle);
        let operations = self.ports.operations(&client, self.ports.failures.as_ref());
        let store = TableConfigParamStore {
            operations: &operations,
        };
        let row = self
            .config_cache
            .get(&store, LITELLM_SETTINGS_PARAM)
            .await
            .map_err(cache_failure)?;
        let value = row
            .map(|found| serde_json::to_value(found.param_value))
            .transpose()
            .map_err(|source| cache_failure(ConfigParamCacheError::Decode { source }))?;
        Ok(value)
    }

    async fn config_override(
        &self,
        kind: OverrideKind,
    ) -> Result<Option<JsonValue>, OverrideReadError> {
        let client = config_client(&self.handle);
        // LiteLLM reads override rows through ConfigOverridesRepository, never through generic-data failure alerts.
        let operations = self.ports.operations(&client, &SILENT_FAILURES);
        let row = operations
            .generic_row(OverrideFilter(kind))
            .await
            .map_err(override_failure)?;
        Ok(row.and_then(|found| found.config_value))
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

pub(super) fn native_fault<E>(source: &NativeDbError<E>) -> DbError {
    let kind = if is_native_transport_error(source) {
        ErrorType::Connect
    } else {
        ErrorType::Other
    };
    fault(kind, source.to_string())
}
