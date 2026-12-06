use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::{CallerIdentity, get_audit_log_changed_by};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::caller_identity::caller_identity;
use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;

use crate::audit::service::AuditSubmission;
use crate::config_override_support::audit::ConfigOverrideAudit;
use crate::config_override_support::environment::{
    EnvironmentBatch, EnvironmentSnapshot, RuntimeEnvironment,
};

pub const SSO_CONFIG_PARAM: &str = "sso_config";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the pass-through endpoints could not be served")]
    PassThrough,
}

// B8379's config reload lives in the binary crate, so the SSO route reaches it through this port.
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError>;
}

// proxy_server.store_model_in_db after general_settings has had its say.
pub trait StoreModelInDb: Send + Sync {
    fn enabled(&self) -> bool;
}

// B1646's runtime environment overlay, which the composition shares with the SSO request snapshot.
pub trait SsoEnvironment: Send + Sync {
    fn snapshot(&self) -> EnvironmentSnapshot;

    fn apply(&self, batch: &EnvironmentBatch);
}

#[derive(Debug, Default)]
pub struct SharedRuntimeEnvironment(pub Mutex<RuntimeEnvironment>);

impl SsoEnvironment for SharedRuntimeEnvironment {
    fn snapshot(&self) -> EnvironmentSnapshot {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot()
    }

    fn apply(&self, batch: &EnvironmentBatch) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply(batch);
    }
}

// The LiteLLM_SSOConfig upsert this route owns; B726's SsoSettingsRows is the read half.
#[async_trait]
pub trait SsoSettingsWriter: Send + Sync {
    async fn upsert_sso_settings(&self, sso_settings: &str) -> Result<(), TableError>;
}

#[derive(Debug, Error)]
#[error("the config parameter cache could not be invalidated: {message}")]
pub struct EnvironmentInvalidationError {
    pub message: String,
}

// invalidate_config_param: evict the cached environment_variables row and publish the change.
#[async_trait]
pub trait ConfigParamInvalidator: Send + Sync {
    async fn invalidate(&self, param_name: &str) -> Result<(), EnvironmentInvalidationError>;
}

// The LiteLLM_Config environment_variables row the SSO cleanup rewrites.
#[async_trait]
pub trait EnvironmentVariablesStore: Send + Sync {
    async fn environment_variables(&self) -> Result<Option<JsonData>, ConfigError>;

    async fn update_environment_variables(
        &self,
        entries: &BTreeMap<String, JsonData>,
    ) -> Result<(), ConfigError>;

    async fn invalidate_environment_variables(&self) -> Result<(), EnvironmentInvalidationError>;
}

#[derive(Clone)]
pub struct SsoSettingsDatabase {
    pub rows: Arc<dyn SsoSettingsRows>,
    pub writer: Arc<dyn SsoSettingsWriter>,
    pub environment_variables: Arc<dyn EnvironmentVariablesStore>,
}

#[derive(Clone)]
pub struct SsoSettingsState {
    pub database: Option<SsoSettingsDatabase>,
    pub cipher: Arc<DbCipher>,
    pub environment: Arc<dyn SsoEnvironment>,
    pub audit: Arc<dyn ConfigOverrideAudit>,
    pub store_model_in_db: Arc<dyn StoreModelInDb>,
}

// The router's state: the settings state plus B8379's reload port the router's caller hands over.
#[derive(Clone)]
pub struct SsoRouteState {
    pub settings: SsoSettingsState,
    pub overlay: Arc<dyn ConfigOverlayPort>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct KeyView {
    api_key: Option<SecretString>,
}

#[must_use]
pub fn audit_caller_identity(principal: Option<&Principal>) -> CallerIdentity {
    let Some(principal) = principal else {
        return CallerIdentity::default();
    };
    let identity = caller_identity(principal).ok();
    CallerIdentity {
        user_id: identity.and_then(|identity| identity.user_id),
        api_key: presented_api_key(principal),
        metadata: None,
        team_metadata: None,
    }
}

fn presented_api_key(principal: &Principal) -> Option<SecretString> {
    let key = principal.source_key.0.as_ref()?;
    let value = serde_json::to_value(key).ok()?;
    serde_json::from_value::<KeyView>(value).ok()?.api_key
}

pub struct SsoAuditEntry<'entry> {
    pub before: Option<&'entry JsonValue>,
    pub after: &'entry JsonValue,
    pub caller: &'entry CallerIdentity,
}

// create_config_audit_log: the SSO row's decrypted before-image against the submitted record.
#[must_use]
pub fn submit_sso_audit_log(
    audit: &dyn ConfigOverrideAudit,
    entry: SsoAuditEntry<'_>,
) -> AuditSubmission {
    let before = dump_redacted_config(entry.before, false);
    let after = dump_redacted_config(Some(entry.after), false);
    let record = AuditLogRecord {
        id: audit.new_record_id(),
        updated_at: audit.record_time(),
        changed_by: get_audit_log_changed_by(None, entry.caller, Some(LITELLM_PROXY_ADMIN_NAME)),
        changed_by_api_key: entry.caller.api_key.clone(),
        action: AuditAction::Updated,
        table_name: AuditTable::SsoConfig,
        object_id: SSO_CONFIG_PARAM.to_owned(),
        before_value: before.map(JsonValue::String),
        updated_values: after.map(JsonValue::String),
    };
    let submission = audit.submit(record);
    if matches!(submission, AuditSubmission::Rejected(_)) {
        tracing::warn!("Failed to write the SSO config audit log");
    }
    submission
}
