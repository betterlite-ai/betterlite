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
use betterlite_server_ops::db_settings_reload::ports::SettingsRows;
use serde::Deserialize;
use std::convert::Infallible;
use std::error::Error;

use super::DatabaseSettingsReloads;
use super::beta_headers::config_client;
use crate::deployment_sync::ports::DatabaseHandle;

const LITELLM_SETTINGS_PARAM: &str = "litellm_settings";

// SettingsRows accepts the retry classification alone. Keep the concrete cause
// available to diagnostics before passing that classification to the retry policy.
#[derive(Debug, thiserror::Error)]
#[error("{database}")]
pub(super) struct RowFailure<Source: Error + 'static> {
    pub(super) database: DbError,
    #[source]
    source: Source,
}

impl<Source: Error + 'static> RowFailure<Source> {
    fn report(self) -> DbError {
        let failure: &(dyn Error + 'static) = &self;
        tracing::debug!(error = failure, "settings row read failed");
        self.database
    }
}

impl From<ConfigParamCacheError> for RowFailure<ConfigParamCacheError> {
    fn from(source: ConfigParamCacheError) -> Self {
        let database = source
            .database_source()
            .map_or_else(|| fault(ErrorType::Other, source.to_string()), native_fault);
        Self { database, source }
    }
}

impl From<TableOpsError<Infallible>> for RowFailure<TableOpsError<Infallible>> {
    fn from(source: TableOpsError<Infallible>) -> Self {
        let database = match &source {
            TableOpsError::Timeout { .. } => fault(
                ErrorType::Deadline,
                "config override read timed out".to_owned(),
            ),
            TableOpsError::Database { source: driver } => native_fault(driver),
            TableOpsError::NoDbConnected
            | TableOpsError::MissingAttribute { .. }
            | TableOpsError::Lookup { .. }
            | TableOpsError::MissingField { .. }
            | TableOpsError::WrongType { .. }
            | TableOpsError::Encode { .. } => fault(ErrorType::Other, source.to_string()),
        };
        Self { database, source }
    }
}

// The management route readers own their sessions. GenericReads applies a
// transaction-local statement deadline and discards a timed-out client.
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

impl<Memory: MemoryCacheOps> DatabaseSettingsReloads<'_, Memory> {
    pub(super) async fn read_settings(
        &self,
    ) -> Result<Option<JsonValue>, RowFailure<ConfigParamCacheError>> {
        let client = config_client(&self.handle);
        let operations = self.ports.operations(&client);
        let store = TableConfigParamStore {
            operations: &operations,
        };
        let row = self
            .config_cache
            .get(&store, LITELLM_SETTINGS_PARAM)
            .await?;
        row.map(|found| serde_json::to_value(found.param_value))
            .transpose()
            .map_err(|source| RowFailure::from(ConfigParamCacheError::Decode { source }))
    }

    pub(super) async fn read_override(
        &self,
        kind: OverrideKind,
    ) -> Result<Option<JsonValue>, RowFailure<TableOpsError<Infallible>>> {
        let client = config_client(&self.handle);
        let operations = self.ports.operations(&client);
        let row = operations.generic_row(OverrideFilter(kind)).await?;
        Ok(row.and_then(|found| found.config_value))
    }
}

#[async_trait]
impl<Memory: MemoryCacheOps> SettingsRows for DatabaseSettingsReloads<'_, Memory> {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, DbError> {
        let row = self.read_settings().await.map_err(RowFailure::report)?;
        // A request can finish indexing tools while the settings read is pending.
        self.semantic_filter.refresh_readiness().await;
        Ok(row)
    }

    async fn config_override(&self, kind: OverrideKind) -> Result<Option<JsonValue>, DbError> {
        self.read_override(kind).await.map_err(RowFailure::report)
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
