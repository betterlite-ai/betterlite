use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_db::table_ops::ConfigParamInvalidator as _;
use betterlite_server_management::{
    allowed_ip_routes::{
        error::AllowedIpError,
        overlay::{ConfigOverlayPort, ConfigOverlayPortError, ConfigValues},
        service::{RuntimeEdit, edit_runtime},
        state::{AllowedIpSettings, AllowedIpState, SettingsLock},
    },
    sso_settings_routes::{
        state::{
            ConfigParamInvalidator, EnvironmentInvalidationError, SharedRuntimeEnvironment,
            SsoSettingsDatabase, SsoSettingsState, StoreModelInDb,
        },
        store::{DatabaseEnvironmentVariables, DatabaseSsoSettingsWriter},
    },
};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::cache_settings_update::route::StoreModelInDbSettings as _;

use super::super::ConfigCacheInvalidator;
use super::super::persistence::persist;
use crate::state::audit_sink::Parts;
use crate::state::{ServerState, auth_request_policy::LivePolicy};
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_ops::deployment_sync_port::SettingsObserver as _;

pub(super) fn allowed_ips(state: &ServerState) -> AllowedIpState {
    let shared = &state.shared;
    AllowedIpState {
        overlay: Arc::<LivePolicy>::clone(&state.settings.policy),
        general_settings: Arc::<LivePolicy>::clone(&state.settings.policy),
        audit: Arc::<Parts>::clone(&shared.audit),
        database_connected: shared.db.is_some(),
        store_model_in_db: state.settings.policy.store_model_in_db(),
    }
}

#[async_trait]
impl AllowedIpSettings for LivePolicy {
    fn lock(&self) -> SettingsLock<'_> {
        self.committed.lock()
    }

    async fn edit_ips(
        &self,
        ip: &str,
        edit: RuntimeEdit,
        _storage: bool,
    ) -> Result<bool, AllowedIpError> {
        let mut config = self.store.state.config.lock().await;
        edit_runtime(&mut config.general_settings, ip, edit)?;
        self.publish(&config);
        Ok(config.store_model_in_db)
    }
}

#[async_trait]
impl ConfigOverlayPort for LivePolicy {
    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError> {
        self.store
            .overlay
            .reload_config()
            .await
            .map(|config| config.values)
            .map_err(|_error| ConfigOverlayPortError::Reload)
    }

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError> {
        persist(&self.store, ConfigWithBaseline::from_values(config), false)
            .await
            .map_err(|_error| ConfigOverlayPortError::DatabaseUnavailable)?;
        self.publish_settings().await;
        Ok(())
    }
}

pub(super) fn sso(state: &ServerState, environment: &RuntimeEnvironment) -> SsoSettingsState {
    let shared = &state.shared;
    let database = shared.routed_db.as_ref().map(|stores| SsoSettingsDatabase {
        rows: Arc::new(DatabaseSsoSettings {
            stores: stores.clone(),
        }),
        writer: Arc::new(DatabaseSsoSettingsWriter {
            store: Arc::clone(&stores.writer),
        }),
        environment_variables: Arc::new(DatabaseEnvironmentVariables {
            stores: stores.clone(),
            invalidator: Arc::new(ConfigCacheInvalidator::from(shared)),
        }),
    });
    let runtime = shared.sso.get().map_or_else(
        || Arc::new(SharedRuntimeEnvironment(Mutex::new(environment.clone()))),
        |sso| Arc::clone(&sso.environment),
    );
    SsoSettingsState {
        database,
        cipher: Arc::clone(&shared.config_sync.cipher),
        environment: runtime,
        audit: Arc::<Parts>::clone(&shared.audit),
        store_model_in_db: Arc::<LivePolicy>::clone(&state.settings.policy),
    }
}

impl StoreModelInDb for LivePolicy {
    fn enabled(&self) -> bool {
        self.store_model_in_db()
    }
}

#[async_trait]
impl ConfigParamInvalidator for ConfigCacheInvalidator {
    async fn invalidate(&self, param_name: &str) -> Result<(), EnvironmentInvalidationError> {
        self.invalidate_param(param_name).await;
        Ok(())
    }
}
