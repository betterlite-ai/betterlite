use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_db::table_ops::ConfigParamInvalidator as _;
use betterlite_server_management::{
    allowed_ip_routes::{
        overlay::{ConfigOverlayPort, ConfigOverlayPortError, ConfigValues},
        state::AllowedIpState,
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
use betterlite_server_ops::callback_config::ports::ConfigSaver;

use super::super::ConfigCacheInvalidator;
use crate::app::cache_secrets::routes::LoadedStoreModelInDb;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::audit_sink::Parts;
use crate::state::shared::Shared;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;

pub(super) fn allowed_ips(shared: &Shared) -> AllowedIpState {
    let config = &shared.proxy_config;
    AllowedIpState {
        overlay: Arc::<ProxySettingsStore>::clone(&shared.general_settings),
        general_settings: Arc::new(Mutex::new(config.general_settings.clone())),
        audit: Arc::<Parts>::clone(&shared.audit),
        database_connected: shared.db.is_some(),
        store_model_in_db: config.store_model_in_db_enabled(),
    }
}

#[async_trait]
impl ConfigOverlayPort for ProxySettingsStore {
    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError> {
        self.overlay
            .reload_config()
            .await
            .map(|config| config.values)
            .map_err(|_error| ConfigOverlayPortError::Reload)
    }

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError> {
        ConfigSaver::save_config(self, ConfigWithBaseline::from_values(config))
            .await
            .map_err(|_error| ConfigOverlayPortError::DatabaseUnavailable)
    }
}

pub(super) fn sso(shared: &Shared, environment: &RuntimeEnvironment) -> SsoSettingsState {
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
        store_model_in_db: Arc::new(LoadedStoreModelInDb {
            config: Arc::clone(&shared.proxy_config),
        }),
    }
}

impl StoreModelInDb for LoadedStoreModelInDb {
    fn enabled(&self) -> bool {
        self.config.store_model_in_db_enabled()
    }
}

#[async_trait]
impl ConfigParamInvalidator for ConfigCacheInvalidator {
    async fn invalidate(&self, param_name: &str) -> Result<(), EnvironmentInvalidationError> {
        self.invalidate_param(param_name).await;
        Ok(())
    }
}
