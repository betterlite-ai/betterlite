use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::{
    jobs::ptu::attribution::EnvironmentAttribution,
    ui_settings_routes::{
        cache::DualUiSettingsCache,
        config::SharedSettingsStore,
        database::DatabaseUiSettingsStore,
        ports::{UiSettingsAudit, UiSettingsStore},
        state::UiSettingsRoutesState,
    },
    ui_theme_routes::{
        UiThemeState,
        ports::{ReloadedConfig, ThemeStorage, ThemeStorageError},
        uploads_directory,
    },
    user_banner_routes::{
        BannerState,
        store::{BannerStore, DatabaseBannerStore},
    },
};
use betterlite_server_mcp::proxy_config_state::{
    save::save_environment_variables, snapshot::ConfigWithBaseline, state::ProxyConfigState,
};
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::shared_ports::audit::ConfigAuditLog;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::ServerState;
use crate::state::audit_sink::Parts;
use crate::state::shared::Shared;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;

pub(super) fn flags(state: &ServerState, audit: Arc<dyn UiSettingsAudit>) -> UiSettingsRoutesState {
    let shared = &state.shared;
    let config = &shared.proxy_config;
    let store = shared
        .routed_db
        .clone()
        .map(|stores| -> Arc<dyn UiSettingsStore> { Arc::new(UiStore(stores)) });
    UiSettingsRoutesState {
        store,
        config: Arc::new(SharedSettingsStore::new(
            config.general_settings.clone(),
            config.store_model_in_db_enabled(),
        )),
        cache: Arc::new(DualUiSettingsCache {
            cache: Arc::clone(&shared.cache),
        }),
        audit,
        ptu: Arc::new(EnvironmentAttribution {
            configured: state.config.environment_variables.clone(),
            secrets: Arc::clone(&shared.secrets),
        }),
    }
}

struct UiStore(RoutedStores);

#[async_trait]
impl UiSettingsStore for UiStore {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        DatabaseUiSettingsStore {
            client: self.0.client(),
        }
        .stored_ui_settings()
        .await
    }

    async fn upsert_ui_settings(&self, settings: &str) -> Result<(), TableError> {
        DatabaseUiSettingsStore {
            client: self.0.client(),
        }
        .upsert_ui_settings(settings)
        .await
    }
}

pub(super) fn banner(shared: &Shared) -> BannerState {
    let store = shared
        .routed_db
        .clone()
        .map(|stores| -> Arc<dyn BannerStore> {
            Arc::new(DatabaseBannerStore {
                stores,
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            })
        });
    BannerState {
        store,
        audit: Arc::<Parts>::clone(&shared.audit),
        revision: Arc::new(Uuid::new_v4),
    }
}

pub(super) fn theme(
    shared: &Shared,
    audit: Arc<ConfigAuditLog>,
    environment: RuntimeEnvironment,
) -> UiThemeState {
    let storage = ThemeConfig {
        store: Arc::clone(&shared.general_settings),
        config: Arc::clone(&shared.proxy_config),
    };
    UiThemeState {
        environment: Arc::new(Mutex::new(environment)),
        storage: Arc::new(storage),
        audit,
        uploads: uploads_directory(),
    }
}

struct ThemeConfig {
    store: Arc<ProxySettingsStore>,
    config: Arc<ProxyConfigState>,
}

#[async_trait]
impl ThemeStorage for ThemeConfig {
    fn store_model_in_db(&self) -> bool {
        self.config.store_model_in_db_enabled()
    }

    async fn save_config(&self, config: ReloadedConfig) -> Result<(), ThemeStorageError> {
        let snapshot = ConfigWithBaseline {
            values: config.values,
            baseline: config.baseline,
        };
        self.store
            .save_config(snapshot)
            .await
            .map_err(|_error| ThemeStorageError::Save)
    }

    async fn save_environment_variables(
        &self,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), ThemeStorageError> {
        let fields = &self.store.state;
        let writer = fields.database.as_ref().map(|db| db.store.as_ref());
        let current = fields.config.lock().await;
        save_environment_variables(&current, &changes, writer)
            .await
            .map_err(|_error| ThemeStorageError::Save)
    }
}
