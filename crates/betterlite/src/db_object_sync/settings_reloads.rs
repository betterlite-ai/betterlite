use std::sync::Arc;

use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::StoredCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::config_override_support::state::OverrideRuntimeState;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_ops::cache_settings_read::stored::DatabaseCacheConfigStore;
use betterlite_server_ops::cache_settings_update::manager::{CacheReinit, CacheSettingsManager};
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::db_settings_reload::SettingsReloader;
use betterlite_server_ops::db_settings_reload::ports::{NoReconnect, SemanticFilterReload};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use tokio::sync::Mutex as AsyncMutex;

use self::beta_headers::reload_beta_headers;
use self::rows::{DatabaseSettingsRows, availability_snapshot};
use self::secret_manager::SelectingSecretManager;
use self::semantic_filter::SemanticFilterSlotReload;
use self::websearch::WebsearchCallbacks;
use crate::deployment_sync::ports::DatabaseHandle;

mod beta_headers;
mod evictor;
mod rows;
mod secret_manager;
mod semantic_filter;
mod websearch;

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
    pub proxy_logging: Arc<ProxyLogging>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
}

pub struct DatabaseSettingsReloads<'cache, Memory: MemoryCacheOps> {
    handle: DatabaseHandle,
    periodic_reloads: Arc<PeriodicReloads>,
    reload_sources: ReloadSources,
    cache_settings: Arc<CacheSettingsManager>,
    cache_reinit: Arc<dyn CacheReinit>,
    cipher: Arc<DbCipher>,
    config_cache: Arc<ConfigParamCache<'cache, Memory>>,
    semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    websearch: WebsearchCallbacks,
    semantic_filter: SemanticFilterSlotReload,
    reloader: AsyncMutex<SettingsReloader<NoReconnect>>,
}

impl<'cache, Memory: MemoryCacheOps> DatabaseSettingsReloads<'cache, Memory> {
    #[must_use]
    pub fn new(parts: DatabaseSettingsReloadsParts<'cache, Memory>) -> Self {
        let reloader: SettingsReloader<NoReconnect> = SettingsReloader {
            cipher: StoredCipher {
                settings: parts.cipher.settings.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            environment: RuntimeEnvironment::default(),
            control: Box::new(SelectingSecretManager::default()),
            warnings: Arc::try_unwrap(parts.warnings).unwrap_or_default(),
            state: OverrideRuntimeState::default(),
            reconnect: None,
            last_websearch: None,
            last_semantic_filter: None,
        };
        let websearch = WebsearchCallbacks::new(parts.proxy_logging.as_ref());
        Self {
            handle: parts.handle,
            periodic_reloads: parts.periodic_reloads,
            reload_sources: parts.reload_sources,
            cache_settings: parts.cache_settings,
            cache_reinit: parts.cache_reinit,
            cipher: parts.cipher,
            config_cache: parts.config_cache,
            semantic_filter_router: parts.semantic_filter_router,
            websearch,
            semantic_filter: SemanticFilterSlotReload::default(),
            reloader: AsyncMutex::new(reloader),
        }
    }

    pub async fn reload_beta_headers(&self) {
        let _guard = self.reloader.lock().await;
        reload_beta_headers(
            &self.handle,
            &self.periodic_reloads,
            &self.reload_sources,
            self.config_cache.as_ref(),
        )
        .await;
    }

    pub async fn reload_sso_settings(&self) {
        let mut reloader = self.reloader.lock().await;
        let rows = DatabaseSsoSettings {
            store: Arc::clone(&self.handle.store),
            availability: availability_snapshot(&self.handle.availability),
        };
        reloader.reload_sso(&rows).await;
    }

    pub async fn reload_cache_settings(&self) {
        let _guard = self.reloader.lock().await;
        let store = DatabaseCacheConfigStore {
            store: Arc::clone(&self.handle.store),
            availability: availability_snapshot(&self.handle.availability),
        };
        let reconnect: Option<&mut NoReconnect> = None;
        self.cache_settings
            .init_from_db(
                &store,
                self.cipher.as_ref(),
                self.cache_reinit.as_ref(),
                reconnect,
            )
            .await;
    }

    pub async fn reload_semantic_filter(&self) {
        let mut reloader = self.reloader.lock().await;
        let rows = DatabaseSettingsRows {
            handle: self.handle.clone(),
        };
        let filter: &dyn SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> =
            &self.semantic_filter;
        reloader
            .reload_semantic_filter(&rows, Some(filter), self.semantic_filter_router.as_ref())
            .await;
    }

    pub async fn reload_websearch_interception(&self) {
        let mut reloader = self.reloader.lock().await;
        let rows = DatabaseSettingsRows {
            handle: self.handle.clone(),
        };
        reloader.reload_websearch(&rows, &self.websearch).await;
    }

    pub async fn reload_vault_config(&self) {
        let mut reloader = self.reloader.lock().await;
        let rows = DatabaseSettingsRows {
            handle: self.handle.clone(),
        };
        reloader.reload_vault(&rows).await;
    }

    pub async fn reload_cyberark_config(&self) {
        let mut reloader = self.reloader.lock().await;
        let rows = DatabaseSettingsRows {
            handle: self.handle.clone(),
        };
        reloader.reload_cyberark(&rows).await;
    }
}
