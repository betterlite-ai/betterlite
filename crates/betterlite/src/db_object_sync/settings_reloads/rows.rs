use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::postgres_store::errors::backend;
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_ops::db_settings_reload::ports::SettingsRows;

use crate::deployment_sync::ports::DatabaseHandle;

const LITELLM_SETTINGS_PARAM: &str = "litellm_settings";
const LITELLM_SETTINGS_SQL: &str =
    "SELECT param_value::text FROM \"LiteLLM_Config\" WHERE param_name = $1";
const CONFIG_OVERRIDE_SQL: &str =
    "SELECT config_value::text FROM \"LiteLLM_ConfigOverrides\" WHERE config_type = $1";

pub(super) struct DatabaseSettingsRows {
    pub(super) handle: DatabaseHandle,
}

#[async_trait]
impl SettingsRows for DatabaseSettingsRows {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, DbError> {
        self.read_json(LITELLM_SETTINGS_SQL, LITELLM_SETTINGS_PARAM)
            .await
    }

    async fn config_override(&self, kind: OverrideKind) -> Result<Option<JsonValue>, DbError> {
        self.read_json(CONFIG_OVERRIDE_SQL, kind.as_str()).await
    }
}

impl DatabaseSettingsRows {
    async fn read_json(&self, sql: &str, key: &str) -> Result<Option<JsonValue>, DbError> {
        let session = self
            .handle
            .store
            .session()
            .await
            .map_err(|source| native_fault(&source))?;
        let row = session
            .query_opt(sql, &[&key])
            .await
            .map_err(|source| native_fault(&backend(source)))?;
        let Some(found) = row else {
            return Ok(None);
        };
        let raw: Option<String> = found
            .try_get(0)
            .map_err(|source| native_fault(&backend(source)))?;
        let Some(text) = raw else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|source| DbError {
                error_type: ErrorType::Other,
                message: source.to_string(),
                code: None,
                meta_code: None,
                traceback_modules: Vec::new(),
                cause: None,
            })
    }
}

#[must_use]
pub(super) fn availability_snapshot(availability: &Availability) -> Availability {
    Availability {
        reader_unavailable: AtomicBool::new(availability.reader_unavailable.load(Ordering::SeqCst)),
        writer_unavailable: AtomicBool::new(availability.writer_unavailable.load(Ordering::SeqCst)),
    }
}

pub(super) fn settings_rows(handle: &DatabaseHandle) -> DatabaseSettingsRows {
    DatabaseSettingsRows {
        handle: handle.clone(),
    }
}

pub(super) fn sso_settings(handle: &DatabaseHandle) -> DatabaseSsoSettings {
    DatabaseSsoSettings {
        store: Arc::clone(&handle.store),
        availability: availability_snapshot(&handle.availability),
    }
}

pub(super) fn native_fault(source: &NativeDbError) -> DbError {
    DbError {
        error_type: if is_native_transport_error(source) {
            ErrorType::Connect
        } else {
            ErrorType::Other
        },
        message: source.to_string(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
