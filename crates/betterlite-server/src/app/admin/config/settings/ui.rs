use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_config::sections::settings::{FieldSource, JsonValue, SettingsStore};
use betterlite_config::ui_settings::{UiSettingsDict, ui_settings_from_store};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::{
    jobs::ptu::attribution::EnvironmentAttribution,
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
    let flags = Arc::new(LiveFlags {
        store: Arc::clone(&shared.general_settings),
        cache: DualUiSettingsCache {
            cache: Arc::clone(&shared.cache),
        },
        reads: SyncMutex::new(FlagReads {
            snapshot: shared.proxy_config.general_settings.clone(),
            pending: None,
        }),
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
    UiThemeState {
        environment: Arc::new(Mutex::new(environment)),
        storage: Arc::<ProxySettingsStore>::clone(&shared.general_settings),
        audit,
        uploads: uploads_directory(),
    }
}

#[async_trait]
impl ThemeStorage for ProxySettingsStore {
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
        let fields = &self.state;
        let writer = fields.database.as_ref().map(|db| db.store.as_ref());
        let enabled = fields.config.lock().await.store_model_in_db_enabled();
        let staged = ProxyConfigState::new(PathBuf::new(), enabled);
        save_environment_variables(&staged, &changes, writer)
            .await
            .map_err(|_error| ThemeStorageError::Save)
    }
}

struct LiveFlags {
    store: Arc<ProxySettingsStore>,
    cache: DualUiSettingsCache<LocalMemoryOps>,
    reads: SyncMutex<FlagReads>,
}

struct FlagReads {
    snapshot: SettingsStore,
    pending: Option<UiSettingsDict>,
}

impl LiveFlags {
    fn read<T, Project>(&self, project: Project) -> T
    where
        Project: FnOnce(&SettingsStore) -> T,
    {
        if let Ok(current) = self.store.state.config.try_lock() {
            return project(&current.general_settings);
        }
        let reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        project(&reads.snapshot)
    }
}

impl UiSettingsConfig for LiveFlags {
    fn store_model_in_db(&self) -> bool {
        StoreModelInDbSettings::store_model_in_db(self.store.as_ref())
    }

    fn allowlisted_settings(&self) -> UiSettingsDict {
        self.read(ui_settings_from_store)
    }

    fn general_settings(&self) -> UiSettingsDict {
        self.read(SettingsStore::resolved)
    }

    fn source(&self, key: &str, value: &JsonValue, ptu: &dyn PtuCostFlag) -> FieldSource {
        self.read(|store| ui_setting_source(key, value, store, &FlagRef(ptu)))
    }

    fn apply_runtime(&self, settings: &UiSettingsDict) {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Ok(mut live) = self.store.state.config.try_lock() {
            drop(apply_runtime_ui_flags(
                settings,
                GeneralSettingsTarget::Store(&mut live.general_settings),
            ));
            reads.snapshot.clone_from(&live.general_settings);
            reads.pending = None;
        } else {
            reads.pending = Some(settings.clone());
        }
    }
}

#[async_trait]
impl UiSettingsCache for LiveFlags {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        // Both UI handlers await this cache write immediately after the synchronous apply_runtime.
        let waiting = self
            .reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .is_some();
        if waiting {
            let mut live = self.store.state.config.lock().await;
            let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(flags) = reads.pending.take() {
                drop(apply_runtime_ui_flags(
                    &flags,
                    GeneralSettingsTarget::Store(&mut live.general_settings),
                ));
                reads.snapshot.clone_from(&live.general_settings);
            }
        }
        self.cache.store(settings, ttl).await;
    }
}
