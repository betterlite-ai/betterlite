use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::DEFAULT_QUERY_TIMEOUT;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::StoredCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_guardrails::failure_hook::alerts::ProxyAlerts;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::config_override_support::state::OverrideRuntimeState;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_ops::cache_settings_read::stored::DatabaseCacheConfigStore;
use betterlite_server_ops::cache_settings_update::manager::{CacheReinit, CacheSettingsManager};
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::db_settings_reload::SettingsReloader;
use betterlite_server_ops::db_settings_reload::ports::SemanticFilterReload;
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use tokio::sync::Mutex as AsyncMutex;

use self::beta_headers::{ReloadPorts, reload_beta_headers};
use self::reconnect::PoolReconnect;
use self::rows::{availability_snapshot, sso_settings};
use self::secret_manager::SelectingSecretManager;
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
    pub alerts: Arc<ProxyAlerts>,
    pub websearch: Arc<WebsearchCallbacks>,
    pub semantic_filter: Arc<SemanticFilterSlotReload>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
}

pub struct DatabaseSettingsReloads<'cache, Memory: MemoryCacheOps> {
    handle: DatabaseHandle,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    ports: ReloadPorts,
    override_timeout: Duration,
    periodic_reloads: Arc<PeriodicReloads>,
    reload_sources: ReloadSources,
    cache_settings: Arc<CacheSettingsManager>,
    cache_reinit: Arc<dyn CacheReinit>,
    cipher: Arc<DbCipher>,
    config_cache: Arc<ConfigParamCache<'cache, Memory>>,
    semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    websearch: Arc<WebsearchCallbacks>,
    semantic_filter: Arc<SemanticFilterSlotReload>,
    reloader: AsyncMutex<SettingsReloader<PoolReconnect>>,
}

impl<'cache, Memory: MemoryCacheOps> DatabaseSettingsReloads<'cache, Memory> {
    #[must_use]
    pub fn new(parts: DatabaseSettingsReloadsParts<'cache, Memory>) -> Self {
        let reloader: SettingsReloader<PoolReconnect> = SettingsReloader {
            cipher: StoredCipher {
                settings: parts.cipher.settings.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            environment: RuntimeEnvironment::default(),
            control: Box::new(parts.selection),
            warnings: Arc::try_unwrap(parts.warnings).unwrap_or_default(),
            state: OverrideRuntimeState::default(),
            reconnect: Some(PoolReconnect {
                store: Arc::clone(&parts.handle.store),
            }),
            last_websearch: None,
            last_semantic_filter: None,
        };
        Self {
            handle: parts.handle,
            environment: parts.environment,
            ports: ReloadPorts {
                alerts: parts.alerts,
            },
            override_timeout: DEFAULT_QUERY_TIMEOUT,
            periodic_reloads: parts.periodic_reloads,
            reload_sources: parts.reload_sources,
            cache_settings: parts.cache_settings,
            cache_reinit: parts.cache_reinit,
            cipher: parts.cipher,
            config_cache: parts.config_cache,
            semantic_filter_router: parts.semantic_filter_router,
            websearch: parts.websearch,
            semantic_filter: parts.semantic_filter,
            reloader: AsyncMutex::new(reloader),
        }
    }

    pub async fn reload_beta_headers(&self) {
        let _guard = self.reloader.lock().await;
        reload_beta_headers(
            &self.handle,
            &self.ports,
            &self.periodic_reloads,
            &self.reload_sources,
            self.config_cache.as_ref(),
        )
        .await;
    }

    pub async fn reload_sso_settings(&self) {
        let mut reloader = self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        reloader.reload_sso(&sso_settings(&self.handle)).await;
        self.publish_environment(&reloader.environment).await;
    }

    pub async fn reload_cache_settings(&self) {
        let mut reloader = self.reloader.lock().await;
        let store = DatabaseCacheConfigStore {
            store: Arc::clone(&self.handle.store),
            availability: availability_snapshot(&self.handle.availability),
        };
        self.cache_settings
            .init_from_db(
                &store,
                self.cipher.as_ref(),
                self.cache_reinit.as_ref(),
                reloader.reconnect.as_mut(),
            )
            .await;
    }

    pub async fn reload_semantic_filter(&self) {
        let filter: &dyn SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> =
            self.semantic_filter.as_ref();
        let mut reloader = self.reloader.lock().await;
        self.semantic_filter.refresh_readiness().await;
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
        let mut reloader = self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        reloader.reload_vault(self).await;
        self.publish_environment(&reloader.environment).await;
    }

    pub async fn reload_cyberark_config(&self) {
        let mut reloader = self.reloader.lock().await;
        self.prepare_environment(&mut reloader.environment).await;
        reloader.reload_cyberark(self).await;
        self.publish_environment(&reloader.environment).await;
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
