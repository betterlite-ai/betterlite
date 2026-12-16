use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::{DEFAULT_QUERY_TIMEOUT, TableSettings};
use betterlite_db::tool_spend::RetryPause;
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
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use tokio::time::timeout;

use self::beta_headers::ReloadPorts;
use self::reconnect::PoolReconnect;
use self::rows::{availability_snapshot, sso_settings};
use self::secret_manager::{
    RetireLifecycleOwner, RetireWorker, RetireWorkerError, SelectingSecretManager,
};
use self::semantic_filter::SemanticFilterSlotReload;
use self::websearch::WebsearchCallbacks;
use crate::deployment_sync::ports::DatabaseHandle;

mod beta_headers;
mod evictor;
mod reconnect;
mod rows;
pub mod secret_manager;
pub mod semantic_filter;
pub mod websearch;

mod tests;

pub struct DatabaseSettingsReloadsParts<'cache, Memory: MemoryCacheOps> {
    pub handle: DatabaseHandle,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub reload_sources: ReloadSources,
    pub cache_settings: Arc<CacheSettingsManager>,
    pub cache_reinit: Arc<dyn CacheReinit>,
    pub cipher: Arc<DbCipher>,
    pub warnings: Arc<Warnings>,
    pub config_cache: Arc<ConfigParamCache<'cache, Memory>>,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub selection: SelectingSecretManager,
    pub clock: Arc<dyn WriteClock>,
    pub pause: Arc<dyn RetryPause>,
    pub failures: Arc<ProxyLoggingFailureSink>,
    pub websearch: Arc<WebsearchCallbacks>,
    pub semantic_filter: Arc<SemanticFilterSlotReload>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
}

pub struct DatabaseSettingsReloads<'cache, Memory: MemoryCacheOps> {
    handle: DatabaseHandle,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    ports: ReloadPorts,
    read_timeout: Duration,
    periodic_checks: PeriodicReloadChecks,
    cache_settings: Arc<CacheSettingsManager>,
    cache_reinit: Arc<dyn CacheReinit>,
    config_cache: Arc<ConfigParamCache<'cache, Memory>>,
    semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    websearch: Arc<WebsearchCallbacks>,
    semantic_filter: Arc<SemanticFilterSlotReload>,
    reloader: AsyncMutex<SettingsReloader<PoolReconnect>>,
    retirement: RetireWorker,
}

impl<'cache, Memory: MemoryCacheOps> DatabaseSettingsReloads<'cache, Memory> {
    #[must_use]
    pub fn new(parts: DatabaseSettingsReloadsParts<'cache, Memory>) -> Self {
        let (control, retirement) = parts.selection.into_control();
        let reloader: SettingsReloader<PoolReconnect> = SettingsReloader {
            cipher: parts.cipher,
            environment: RuntimeEnvironment::default(),
            control,
            warnings: parts.warnings,
            state: OverrideRuntimeState::default(),
            reconnect: Some(PoolReconnect {
                store: Arc::clone(&parts.handle.store),
            }),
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
            semantic_filter_router: parts.semantic_filter_router,
            websearch: parts.websearch,
            semantic_filter: parts.semantic_filter,
            reloader: AsyncMutex::new(reloader),
            retirement,
        }
    }

    #[must_use]
    pub fn lifecycle_owner(&self) -> RetireLifecycleOwner {
        RetireLifecycleOwner {
            lifecycle: Arc::clone(&self.retirement.lifecycle),
        }
    }

    pub async fn shutdown(self) -> Result<(), RetireWorkerError> {
        self.retirement
            .shutdown(Some(self.reloader.into_inner().control))
            .await
    }

    pub async fn reload_sso_settings(&self) {
        let reloader = &mut *self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        let store = sso_settings(&self.handle);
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
            store: Arc::clone(&self.handle.store),
            availability: availability_snapshot(&self.handle.availability),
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

    pub async fn reload_semantic_filter(&self) {
        let filter: &dyn SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> =
            self.semantic_filter.as_ref();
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

    async fn begin_override(&self) -> Option<MutexGuard<'_, SettingsReloader<PoolReconnect>>> {
        let mut reloader = self.reloader.lock().await;
        if let Err(error) = self.retirement.preflight() {
            tracing::error!("deferring secret manager reload: {error}");
            return None;
        }
        self.prepare_environment(&mut reloader.environment).await;
        Some(reloader)
    }

    pub async fn reload_vault_config(&self) {
        if let Some(mut reloader) = self.begin_override().await {
            reloader.reload_vault(self).await;
            self.publish_environment(&reloader.environment).await;
        }
    }

    pub async fn reload_cyberark_config(&self) {
        if let Some(mut reloader) = self.begin_override().await {
            reloader.reload_cyberark(self).await;
            self.publish_environment(&reloader.environment).await;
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
    }
}
