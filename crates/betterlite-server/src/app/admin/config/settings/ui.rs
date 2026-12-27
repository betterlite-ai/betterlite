use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::settings::{FieldSource, JsonValue};
use betterlite_config::ui_settings::{UiSettingsDict, ui_settings_from_store};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::{SecretValue, text_to_bool};
use betterlite_server_management::{
    jobs::ptu::attribution::PtuAttribution,
    ui_settings_routes::{
        cache::DualUiSettingsCache,
        database::DatabaseUiSettingsStore,
        ports::{FlagRef, UiSettingsAudit, UiSettingsCache, UiSettingsConfig, UiSettingsStore},
        state::UiSettingsRoutesState,
    },
    ui_settings_state::{
        derived::{PtuCostFlag, ui_setting_source},
        projection::{GeneralSettingsTarget, apply_runtime_ui_flags},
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
use betterlite_server_ops::cache_settings_update::route::StoreModelInDbSettings;
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::shared_ports::audit::ConfigAuditLog;
use crate::state::ServerState;
use crate::state::audit_sink::Parts;
use crate::state::auth_request_policy::LivePolicy;
use crate::state::shared::Shared;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;

pub(super) fn flags(state: &ServerState, audit: Arc<dyn UiSettingsAudit>) -> UiSettingsRoutesState {
    let shared = &state.shared;
    let flags = Arc::new(LiveFlags {
        policy: Arc::clone(&state.settings.policy),
        cache: DualUiSettingsCache {
            cache: Arc::clone(&shared.cache),
        },
    });
    let store = shared
        .routed_db
        .clone()
        .map(|stores| -> Arc<dyn UiSettingsStore> { Arc::new(UiStore(stores)) });
    UiSettingsRoutesState {
        store,
        config: Arc::<LiveFlags>::clone(&flags),
        cache: flags,
        audit,
        ptu: Arc::new(LiveAttribution {
            configured: AtomicBool::new(
                shared
                    .environment
                    .contains_key(PTU_COST_ATTRIBUTION_ENV_VAR),
            ),
            secrets: shared.live_secrets.clone(),
        }),
    }
}

struct LiveAttribution {
    configured: AtomicBool,
    secrets: LiveSecrets,
}

#[async_trait]
impl PtuAttribution for LiveAttribution {
    async fn enabled(&self) -> bool {
        let value = self
            .secrets
            .secret(PTU_COST_ATTRIBUTION_ENV_VAR)
            .await
            .ok()
            .flatten();
        // The synchronous source label follows the same secret read, including explicit false.
        self.configured.store(value.is_some(), Ordering::Release);
        match value {
            Some(SecretValue::Bool(flag)) => flag,
            Some(SecretValue::Text(text)) => text_to_bool(text.expose_secret()) == Some(true),
            None => false,
        }
    }
}

impl PtuCostFlag for LiveAttribution {
    fn configured(&self) -> bool {
        self.configured.load(Ordering::Acquire)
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
    state: &ServerState,
    audit: Arc<ConfigAuditLog>,
    environment: RuntimeEnvironment,
) -> UiThemeState {
    UiThemeState {
        environment: Arc::new(Mutex::new(environment)),
        storage: Arc::<LivePolicy>::clone(&state.settings.policy),
        audit,
        uploads: uploads_directory(),
    }
}

#[async_trait]
impl ThemeStorage for LivePolicy {
    fn store_model_in_db(&self) -> bool {
        StoreModelInDbSettings::store_model_in_db(self)
    }

    async fn save_config(&self, config: ReloadedConfig) -> Result<(), ThemeStorageError> {
        let snapshot = ConfigWithBaseline {
            values: config.values,
            baseline: config.baseline,
        };
        ConfigSaver::save_config(self, snapshot)
            .await
            .map_err(|_error| ThemeStorageError::Save)
    }

    async fn save_environment_variables(
        &self,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), ThemeStorageError> {
        let fields = &self.store.state;
        let writer = fields.database.as_ref().map(|db| db.store.as_ref());
        let enabled = fields.config.lock().await.store_model_in_db_enabled();
        let staged = ProxyConfigState::new(PathBuf::new(), enabled);
        save_environment_variables(&staged, &changes, writer)
            .await
            .map_err(|_error| ThemeStorageError::Save)
    }
}

struct LiveFlags {
    policy: Arc<LivePolicy>,
    cache: DualUiSettingsCache<LocalMemoryOps>,
}

impl UiSettingsConfig for LiveFlags {
    fn store_model_in_db(&self) -> bool {
        StoreModelInDbSettings::store_model_in_db(self.policy.as_ref())
    }

    fn allowlisted_settings(&self) -> UiSettingsDict {
        ui_settings_from_store(&self.policy.snapshot.general())
    }

    fn general_settings(&self) -> UiSettingsDict {
        self.policy.snapshot.general().resolved()
    }

    fn source(&self, key: &str, value: &JsonValue, ptu: &dyn PtuCostFlag) -> FieldSource {
        ui_setting_source(key, value, &self.policy.snapshot.general(), &FlagRef(ptu))
    }

    fn apply_runtime(&self, settings: &UiSettingsDict) {
        drop(apply_runtime_ui_flags(
            settings,
            GeneralSettingsTarget::Store(&mut self.policy.snapshot.general()),
        ));
    }
}

#[async_trait]
impl UiSettingsCache for LiveFlags {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        // Both handlers await this step after apply_runtime, so field readers see the same flags before the response.
        let mut live = self.policy.store.state.config.lock().await;
        drop(apply_runtime_ui_flags(
            settings,
            GeneralSettingsTarget::Store(&mut live.general_settings),
        ));
        self.policy.snapshot.publish(&live);
        drop(live);
        self.cache.store(settings, ttl).await;
    }
}
