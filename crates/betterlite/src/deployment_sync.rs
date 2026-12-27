pub mod callback_lists;
pub mod callbacks;
pub mod config_params;
mod credentials;
pub mod database;
pub mod error;
mod json;
pub mod ports;
pub mod router_port;
mod router_settings;
mod router_sync;
mod steps;
mod subscribers;
mod tests;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use async_trait::async_trait;
use betterlite_server_ops::deployment_sync_port::SettingsObserver;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_pubsub::clock::TokioClock;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::subscriber::{CacheInvalidationSubscriber, Session};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_server_inference::router_preview_validation::catalog::{
    AutoRouterCatalog, AutoRouterCatalogEntry,
};
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_reload::cache::ReconcileOutcome as ServerReconcileOutcome;
use betterlite_server_management::model_team_assignment::types::ModelEviction;

use self::callbacks::CallbackState;
use self::error::DeploymentSyncError;
use self::ports::{DatabaseHandle, DeploymentSyncPorts, NonLlmSync, ReconcileData};
use self::subscribers::{
    AuthInvalidationTask, ConfigSyncTask, StartedSubscriber, SubscriberSlot,
    build_config_subscriber,
};

const LOAD_MODELS: &str = "models";
const GENERAL_SETTINGS: &str = "general_settings";

const PREFETCHED: [&str; 5] = [
    GENERAL_SETTINGS,
    "router_settings",
    "litellm_settings",
    "environment_variables",
    "anthropic_beta_headers_reload_config",
];

// `pub use betterlite_server_management::model_reload::cache::ReconcileOutcome` cannot pass clippy::pub_use, so this alias names the same type.
pub type ReconcileOutcome = ServerReconcileOutcome;

// Reconciliation calls this port directly after applying general settings, before slow object loaders.
pub(crate) struct PublishSettings {
    pub(crate) observer: Mutex<Option<Weak<dyn SettingsObserver>>>,
    objects: Arc<dyn NonLlmSync>,
}

#[async_trait]
impl NonLlmSync for PublishSettings {
    async fn sync_non_llm_objects(&self) {
        let observer = lock(&self.observer).as_ref().and_then(Weak::upgrade);
        if let Some(policy) = observer {
            policy.publish_settings().await;
        }
        self.objects.sync_non_llm_objects().await;
    }
}

pub struct DeploymentSync {
    pub(crate) settings: Arc<PublishSettings>,
    ports: DeploymentSyncPorts,
    data: ReconcileData,
    master_key_set: bool,
    reconcile_lock: ModelReconcileLock,
    pub(crate) catalog: Mutex<Option<Vec<AutoRouterCatalogEntry>>>,
    callbacks: Mutex<CallbackState>,
    pub(crate) router_settings: Mutex<RouterRuntimeSettings>,
    config_sync: SubscriberSlot,
    auth_invalidation: SubscriberSlot,
}

// The type's one inherent impl: multiple_inherent_impl keeps the steps, the router sync, the credentials and the subscriber tasks free in their modules.
impl DeploymentSync {
    #[must_use]
    pub fn new(
        mut ports: DeploymentSyncPorts,
        data: ReconcileData,
        master_key_set: bool,
        reconcile_lock: ModelReconcileLock,
    ) -> Self {
        let callbacks = CallbackState::new(Arc::clone(&ports.callbacks));
        let settings = Arc::new(PublishSettings {
            observer: Mutex::default(),
            objects: ports.objects,
        });
        ports.objects = Arc::<PublishSettings>::clone(&settings);
        Self {
            settings,
            ports,
            data,
            master_key_set,
            reconcile_lock,
            catalog: Mutex::new(None),
            callbacks: Mutex::new(callbacks),
            router_settings: Mutex::new(RouterRuntimeSettings::default()),
            config_sync: SubscriberSlot::default(),
            auth_invalidation: SubscriberSlot::default(),
        }
    }

    // add_deployment: the UI settings land first, so a flag saved on one pod reaches the others without waiting for a model reconcile
    #[must_use]
    pub async fn add_deployment(&self, db: Option<PrismaClient<'_>>) -> ReconcileOutcome {
        steps::sync_ui_settings(self, db).await;
        let _guard = self.reconcile_lock.lock().await;
        self.add_deployment_locked(db).await
    }

    // clear_cache calls this half while it already holds the one lock, and every error here is logged, never returned
    #[must_use]
    pub async fn add_deployment_locked(&self, db: Option<PrismaClient<'_>>) -> ReconcileOutcome {
        let mut still_desired = None;
        if let Err(error) = steps::reconcile(self, db, &mut still_desired).await {
            tracing::error!("litellm.proxy.proxy_server.py::ProxyConfig:add_deployment - {error}");
        }
        let live_after = still_desired.as_ref().map(|_desired| self.live_model_ids());
        ReconcileOutcome {
            still_desired,
            live_after,
        }
    }

    // get_credentials: every failure is logged and swallowed, and the credential list that would have been updated stays as it was
    pub async fn sync_credentials(&self, db: Option<PrismaClient<'_>>) {
        if let Err(error) = credentials::reconcile_credentials(self, db).await {
            tracing::error!(
                "litellm.proxy_server.py::get_credentials() - Error getting credentials from DB - {error}"
            );
        }
    }

    // ast-grep-ignore: no-padded-one-line-functions - B9948 calls this fixed name and the add step takes the environment snapshot
    pub async fn add_rows(&self, rows: Vec<ProxyModelTable>) -> Result<(), DeploymentSyncError> {
        let environment = self.data.environment.lock().await.clone();
        router_sync::add_deployments(self, &rows, &environment)
    }

    // start_config_sync_subscriber: only with Redis and only while none is running
    pub fn start_config_sync(
        self: &Arc<Self>,
        database: Option<DatabaseHandle>,
        redis: Option<&Arc<RedisCache>>,
    ) {
        let Some(cache) = redis else {
            return;
        };
        self.config_sync.start_with(|| {
            let subscriber = build_config_subscriber(Arc::clone(self), database, cache)?;
            let task: Arc<dyn StartedSubscriber> = Arc::new(ConfigSyncTask::start(subscriber));
            Some(task)
        });
    }

    // start_auth_cache_invalidation_subscriber: only with Redis and only while none is running
    pub fn start_auth_invalidation<T>(
        &self,
        redis: Option<&Arc<RedisCache>>,
        user_cache: Arc<AuthCache<T>>,
        additional: Vec<Arc<T::Memory>>,
        evictions: Vec<Arc<dyn LocalEviction>>,
    ) where
        T: AuthCacheTier + 'static,
        T::Memory: 'static,
    {
        let Some(cache) = redis else {
            return;
        };
        self.auth_invalidation.start_with(|| {
            let subscriber = Arc::new(CacheInvalidationSubscriber {
                endpoint: Arc::new(RedisAuthPubSub {
                    cache: Arc::clone(cache),
                }),
                clock: TokioClock,
                user_cache,
                additional,
                evictions,
                session: Mutex::new(Session::default()),
            });
            subscriber.start();
            let task: Arc<dyn StartedSubscriber> = Arc::new(AuthInvalidationTask { subscriber });
            Some(task)
        });
    }

    // stop_config_sync_subscriber: a failing stop is logged and never breaks shutdown
    pub async fn stop_config_sync(&self) {
        if let Err(error) = self.config_sync.stop().await {
            tracing::error!("Error stopping config sync subscriber: {error}");
        }
    }

    // stop_auth_cache_invalidation_subscriber: a failing stop is logged and never breaks shutdown
    pub async fn stop_auth_invalidation(&self) {
        if let Err(error) = self.auth_invalidation.stop().await {
            tracing::error!("Error stopping auth cache invalidation subscriber: {error}");
        }
    }

    // live_model_ids_snapshot: a proxy without a router serves no model ids
    fn live_model_ids(&self) -> BTreeSet<String> {
        if self.ports.router.exists() {
            return self.ports.router.model_ids();
        }
        BTreeSet::new()
    }
}

// auto_router_db_catalog: the readers B10021's route preview uses get the catalog the last successful row read built
impl AutoRouterCatalog for DeploymentSync {
    fn catalog(&self) -> Option<Arc<Vec<AutoRouterCatalogEntry>>> {
        lock(&self.catalog).clone().map(Arc::new)
    }
}

// remove_auto_router_catalog_entries: a route that deleted model rows drops their catalog entries without another row read
impl ModelEviction for DeploymentSync {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>) {
        let mut catalog = lock(&self.catalog);
        let Some(entries) = catalog.as_ref() else {
            return;
        };
        let kept: Vec<AutoRouterCatalogEntry> = entries
            .iter()
            .filter(|entry| !model_ids.contains(&entry.model_id))
            .cloned()
            .collect();
        *catalog = Some(kept);
    }

    fn delete_deployment(&self, model_id: &str) {
        self.ports.router.delete_deployment(model_id);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
