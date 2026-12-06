use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_management::audit::service::AuditSubmission;
use betterlite_server_management::config_override_support::audit::ConfigOverrideAudit;
use betterlite_server_management::sso_settings_routes::state::{
    ConfigOverlayPort, ConfigOverlayPortError, EnvironmentInvalidationError,
    EnvironmentVariablesStore, SsoSettingsWriter, StoreModelInDb,
};
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::SecretString;

pub(crate) const SALT_KEY: &str = "b1661-oracle-key";

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(SALT_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) struct FakeSso {
    row: Mutex<Option<String>>,
}

impl FakeSso {
    pub(crate) const fn new(row: Option<String>) -> Self {
        Self {
            row: Mutex::new(row),
        }
    }

    pub(crate) fn stored(&self) -> Option<String> {
        self.row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl SsoSettingsRows for FakeSso {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        Ok(self.stored())
    }
}

#[async_trait]
impl SsoSettingsWriter for FakeSso {
    async fn upsert_sso_settings(&self, sso_settings: &str) -> Result<(), TableError> {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(sso_settings.to_owned());
        Ok(())
    }
}

pub(crate) struct FakeEnvironmentVariables {
    row: Mutex<Option<JsonData>>,
}

impl FakeEnvironmentVariables {
    pub(crate) const fn new(row: Option<JsonData>) -> Self {
        Self {
            row: Mutex::new(row),
        }
    }

    pub(crate) fn stored(&self) -> Option<JsonData> {
        self.row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl EnvironmentVariablesStore for FakeEnvironmentVariables {
    async fn environment_variables(&self) -> Result<Option<JsonData>, ConfigError> {
        Ok(self.stored())
    }

    async fn update_environment_variables(
        &self,
        entries: &BTreeMap<String, JsonData>,
    ) -> Result<(), ConfigError> {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(JsonData::Object(entries.clone()));
        Ok(())
    }

    async fn invalidate_environment(&self) -> Result<(), EnvironmentInvalidationError> {
        Ok(())
    }
}

pub(crate) struct FakeOverlay(pub(crate) Result<(), ConfigOverlayPortError>);

#[async_trait]
impl ConfigOverlayPort for FakeOverlay {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
        self.0
    }
}

pub(crate) struct StoreModel(pub(crate) bool);

impl StoreModelInDb for StoreModel {
    fn enabled(&self) -> bool {
        self.0
    }
}

pub(crate) struct FakeAudit;

impl ConfigOverrideAudit for FakeAudit {
    fn new_record_id(&self) -> String {
        String::from("b1661-audit-record")
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }

    fn submit(&self, _record: AuditLogRecord) -> AuditSubmission {
        AuditSubmission::Accepted
    }
}
