use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use crate::db_config_overlay::tracebacks::follow_tracebacks;
use crate::lifespan::sync_wiring::overlay::OverlayBuild;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::collector::TracebackPolicy;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::{DEFAULT_QUERY_TIMEOUT, TableSettings};
use betterlite_db::tool_spend::RetryPause;
use betterlite_server::proxy_logging::state::{
    ProxyLogging, callbacks::add_proxy_callbacks, installed_semantic_filter,
};
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::config_override_support::state::OverrideRuntimeState;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_ops::cache_settings_read::stored::DatabaseCacheConfigStore;
use betterlite_server_ops::cache_settings_update::manager::{CacheReinit, CacheSettingsManager};
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::db_settings_reload::SettingsReloader;
use betterlite_server_ops::db_settings_reload::ports::SemanticFilterReload;
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::periodic_reloads::PeriodicReloadChecks;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::search_settings_routes::reload::LiveWebsearch;
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;
use tokio::time::timeout;

pub(crate) use self::beta_headers::ReloadPorts;
use self::config_rows::ConfigReloadRows;
use self::secret_manager::SelectingSecretManager;
use self::semantic_filter::SemanticFilterSlotReload;
use self::websearch::WebsearchCallbacks;
use crate::deployment_sync::ports::DatabaseHandle;

mod beta_headers;
pub mod config_rows;
mod evictor;
mod rows;
pub mod secret_manager;
pub mod semantic_filter;
pub mod websearch;

#[must_use]
pub(crate) fn websearch_source(
    logging: &ProxyLogging,
    overlay: &OverlayBuild,
) -> Arc<WebsearchCallbacks> {
    let Ok(state) = overlay.state.try_lock() else {
        return Arc::new(WebsearchCallbacks::new(logging));
    };
    let callbacks = Arc::new(WebsearchCallbacks {
        logger: Arc::default(),
    });
    let source = LiveWebsearch {
        config: state.live_config(),
        callbacks: Arc::clone(&callbacks),
        applied: Mutex::default(),
    };
    add_proxy_callbacks(logging, Arc::new(source));
    callbacks
}

mod tests;

pub struct DatabaseSettingsReloadsParts<Memory: MemoryCacheOps> {
    pub handle: DatabaseHandle,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub reload_sources: ReloadSources,
    pub cache_settings: Arc<CacheSettingsManager>,
    pub cache_reinit: Arc<dyn CacheReinit>,
    pub cipher: Arc<DbCipher>,
    pub warnings: Arc<Warnings>,
    pub config_cache: Arc<DualCache<Memory>>,
    pub config_ttl_seconds: f64,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub selection: SelectingSecretManager,
    pub clock: Arc<dyn WriteClock>,
    pub pause: Arc<dyn RetryPause>,
    pub failures: Arc<ProxyLoggingFailureSink>,
    pub websearch: Arc<WebsearchCallbacks>,
    pub semantic_filter: Arc<SemanticFilterSlotReload>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    pub tracebacks: watch::Sender<TracebackPolicy>,
}

pub struct DatabaseSettingsReloads<Memory: MemoryCacheOps> {
    handle: DatabaseHandle,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    ports: ReloadPorts,
    read_timeout: Duration,
    periodic_checks: PeriodicReloadChecks,
    cache_settings: Arc<CacheSettingsManager>,
    cache_reinit: Arc<dyn CacheReinit>,
    config_cache: Arc<DualCache<Memory>>,
    config_ttl_seconds: f64,
    semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    websearch: Arc<WebsearchCallbacks>,
    semantic_filter: Arc<SemanticFilterSlotReload>,
    reloader: AsyncMutex<SettingsReloader<Arc<ServingReconnect>>>,
    // a published SSO or secret manager value reaches os.environ, so the spend traceback policy is re-read after it
    tracebacks: watch::Sender<TracebackPolicy>,
}

impl<Memory: MemoryCacheOps> DatabaseSettingsReloads<Memory> {
    #[must_use]
    pub fn new(parts: DatabaseSettingsReloadsParts<Memory>) -> Self {
        let reloader: SettingsReloader<Arc<ServingReconnect>> = SettingsReloader {
            cipher: parts.cipher,
            environment: RuntimeEnvironment::default(),
            control: Box::new(parts.selection),
            warnings: parts.warnings,
            state: OverrideRuntimeState::default(),
            reconnect: parts.handle.reconnect.as_ref().map(Arc::clone),
            last_websearch: None,
            last_semantic_filter: None,
            semantic_readiness_timeout: DEFAULT_QUERY_TIMEOUT,
        };
        Self {
            handle: parts.handle,
            environment: parts.environment,
            ports: ReloadPorts {
                clock: parts.clock,
                pause: parts.pause,
                failures: parts.failures,
                settings: TableSettings::default(),
            },
            read_timeout: DEFAULT_QUERY_TIMEOUT,
            periodic_checks: PeriodicReloadChecks {
                reloads: parts.periodic_reloads,
                sources: parts.reload_sources,
            },
            cache_settings: parts.cache_settings,
            cache_reinit: parts.cache_reinit,
            config_cache: parts.config_cache,
            config_ttl_seconds: parts.config_ttl_seconds,
            semantic_filter_router: parts.semantic_filter_router,
            websearch: parts.websearch,
            semantic_filter: parts.semantic_filter,
            reloader: AsyncMutex::new(reloader),
            tracebacks: parts.tracebacks,
        }
    }

    // ConfigParamCache borrows the cache, so each read builds the view over the one Arc the deployment sync also reads
    #[must_use]
    pub fn config_view(&self) -> ConfigParamCache<'_, Memory> {
        ConfigParamCache {
            cache: self.config_cache.as_ref(),
            ttl_seconds: self.config_ttl_seconds,
        }
    }

    pub async fn reload_sso_settings(&self) {
        let reloader = &mut *self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        let store = DatabaseSsoSettings {
            stores: RoutedStores::from(&self.handle),
        };
        match timeout(self.read_timeout, reloader.reload_sso(&store)).await {
            Ok(()) => {
                self.publish_environment(&reloader.environment).await;
            }
            Err(error) => {
                tracing::error!(%error, "SSO settings read timed out");
            }
        }
    }

    pub async fn reload_cache_settings(&self) {
        let reloader = &mut *self.reloader.lock().await;
        let store = DatabaseCacheConfigStore {
            stores: RoutedStores::from(&self.handle),
        };
        let reload = self.cache_settings.init_from_db(
            &store,
            reloader.cipher.as_ref(),
            self.cache_reinit.as_ref(),
            reloader.reconnect.as_mut(),
        );
        if timeout(self.read_timeout, reload).await.is_err() {
            tracing::error!("cache settings read timed out");
        }
    }

    // the lifespan's slot is the one Shared lists, so the reload's remove_callbacks_by_type reaches the startup hook; tests::postgres::a_stored_row_rebuilds_the_hook_in_the_slot_the_lifespan_installed sits outside B138's mutants filter
    #[cfg_attr(test, mutants::skip)]
    pub async fn reload_semantic_filter(&self) {
        let installed = installed_semantic_filter(&self.ports.failures.logging);
        let fallback: &dyn SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> =
            self.semantic_filter.as_ref();
        let filter = installed.map_or(
            fallback,
            |slot| -> &dyn SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> { slot.as_ref() },
        );
        let reloader = &mut *self.reloader.lock().await;
        reloader
            .reload_semantic_filter(self, Some(filter), self.semantic_filter_router.as_ref())
            .await;
    }

    pub async fn reload_websearch_interception(&self) {
        self.reloader
            .lock()
            .await
            .reload_websearch(self, self.websearch.as_ref())
            .await;
    }

    pub async fn reload_vault_config(&self) {
        let reloader = &mut *self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        reloader.reload_vault(self).await;
        self.publish_environment(&reloader.environment).await;
    }

    pub async fn reload_cyberark_config(&self) {
        let reloader = &mut *self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        reloader.reload_cyberark(self).await;
        self.publish_environment(&reloader.environment).await;
    }

    pub async fn reload_beta_headers(&self) {
        let _guard = self.reloader.lock().await;
        let rows = self.reload_config_rows();
        self.periodic_checks.check_beta_headers_reload(&rows).await;
    }

    // the timer's rows over the one cache and TTL, which the reload routes read and write too
    pub(crate) fn reload_config_rows(&self) -> ConfigReloadRows<Memory> {
        ConfigReloadRows {
            handle: self.handle.clone(),
            ports: ReloadPorts {
                clock: Arc::clone(&self.ports.clock),
                pause: Arc::clone(&self.ports.pause),
                settings: self.ports.settings,
                failures: Arc::clone(&self.ports.failures),
            },
            config_cache: Arc::clone(&self.config_cache),
            config_ttl_seconds: self.config_ttl_seconds,
        }
    }

    async fn prepare_environment(&self, environment: &mut RuntimeEnvironment) {
        environment.boot.clone_from(&*self.environment.lock().await);
        environment.overlay.clear();
    }

    async fn publish_environment(&self, environment: &RuntimeEnvironment) {
        let mut live = self.environment.lock().await;
        for (key, value) in &environment.overlay {
            match value {
                Some(text) => {
                    live.insert(key.clone(), text.clone());
                }
                None => {
                    live.remove(key);
                }
            }
        }
        follow_tracebacks(&self.tracebacks, &live);
    }
}
