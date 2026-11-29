use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_pubsub::clock::TokioClock;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::subscriber::CacheInvalidationSubscriber;
use betterlite_redis::config_sync::clock::MonotonicClock;
use betterlite_redis::config_sync::jitter::{JitterSource, SystemJitter};
use betterlite_redis::config_sync::redis_endpoint::RedisConfigSyncClient;
use betterlite_redis::config_sync::settings::ConfigSyncSettings;
use betterlite_redis::config_sync::subscriber::{ConfigSyncSubscriber, ResyncCallback};
use betterlite_redis::redis_cache::RedisCache;
use tokio::{sync::watch, task::JoinSet, time::Instant};

use super::DeploymentSync;
use super::error::DeploymentSyncError;
use super::lock;
use super::ports::DatabaseHandle;

pub(crate) type StopFuture<'subscriber> =
    Pin<Box<dyn Future<Output = Result<(), SubscriberStopError>> + Send + 'subscriber>>;

#[derive(Debug, thiserror::Error)]
#[error("subscriber stop failed: {message}")]
pub(crate) struct SubscriberStopError {
    pub(crate) message: String,
}

pub(crate) trait StartedSubscriber: Send + Sync {
    fn stop(&self) -> StopFuture<'_>;
}

// LiteLLM's config_sync_subscriber and auth_cache_invalidation_subscriber fields: start once, then stop and clear
#[derive(Default)]
pub(crate) struct SubscriberSlot {
    running: Mutex<Option<Arc<dyn StartedSubscriber>>>,
}

impl SubscriberSlot {
    #[must_use]
    pub(crate) fn current(&self) -> Option<Arc<dyn StartedSubscriber>> {
        match &*lock(&self.running) {
            Some(subscriber) => Some(Arc::clone(subscriber)),
            None => None,
        }
    }

    // `if redis_cache is None or self.<subscriber> is not None: return`: the factory runs only on a real start
    pub(crate) fn start_with<F>(&self, make: F)
    where
        F: FnOnce() -> Option<Arc<dyn StartedSubscriber>>,
    {
        let mut running = lock(&self.running);
        if running.is_some() {
            return;
        }
        *running = make();
    }

    // the field is cleared first, so a start racing this stop builds a new subscriber
    pub(crate) async fn stop(&self) -> Result<(), SubscriberStopError> {
        let subscriber = { lock(&self.running).take() };
        let Some(started) = subscriber else {
            return Ok(());
        };
        started.stop().await
    }
}

pub(super) struct ConfigSyncTask {
    shutdown: watch::Sender<bool>,
    tasks: Mutex<JoinSet<()>>,
}

impl ConfigSyncTask {
    pub(super) fn start(
        subscriber: Arc<
            ConfigSyncSubscriber<RedisConfigSyncClient, MonotonicClock, DeploymentSyncError>,
        >,
    ) -> Self {
        let (shutdown, receiver) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { subscriber.run(receiver).await });
        Self {
            shutdown,
            tasks: Mutex::new(tasks),
        }
    }
}

impl StartedSubscriber for ConfigSyncTask {
    fn stop(&self) -> StopFuture<'_> {
        Box::pin(stop_tasks(&self.shutdown, &self.tasks))
    }
}

pub(super) async fn stop_tasks(
    shutdown: &watch::Sender<bool>,
    tasks: &Mutex<JoinSet<()>>,
) -> Result<(), SubscriberStopError> {
    let _sent = shutdown.send(true);
    let mut tasks = mem::take(&mut *lock(tasks));
    let mut failure = None;
    while let Some(outcome) = tasks.join_next().await {
        if let Err(error) = outcome {
            failure = Some(error);
        }
    }
    match failure {
        None => Ok(()),
        Some(error) => Err(SubscriberStopError {
            message: error.to_string(),
        }),
    }
}

pub(super) struct AuthInvalidationTask<T: AuthCacheTier + 'static>
where
    T::Memory: 'static,
{
    pub(super) subscriber: Arc<CacheInvalidationSubscriber<RedisAuthPubSub, TokioClock, T>>,
}

impl<T: AuthCacheTier + 'static> StartedSubscriber for AuthInvalidationTask<T>
where
    T::Memory: 'static,
{
    fn stop(&self) -> StopFuture<'_> {
        Box::pin(async move {
            self.subscriber.stop().await;
            Ok(())
        })
    }
}

// the config sync subscriber's one callback is _resync_model_deployments, which runs add_deployment again
pub(crate) fn resync_callback(
    sync: Arc<DeploymentSync>,
    database: Option<DatabaseHandle>,
) -> ResyncCallback<DeploymentSyncError> {
    Arc::new(move || {
        let held = Arc::clone(&sync);
        let handle = database.clone();
        Box::pin(async move {
            let _outcome = held
                .add_deployment(handle.as_ref().map(DatabaseHandle::client))
                .await;
            Ok::<(), DeploymentSyncError>(())
        })
    })
}

pub(super) fn build_config_subscriber(
    sync: Arc<DeploymentSync>,
    database: Option<DatabaseHandle>,
    redis: &Arc<RedisCache>,
) -> Option<Arc<ConfigSyncSubscriber<RedisConfigSyncClient, MonotonicClock, DeploymentSyncError>>> {
    let created = match SystemJitter::try_new() {
        Ok(jitter) => jitter,
        Err(error) => {
            tracing::error!("config sync subscriber jitter failed: {error}");
            return None;
        }
    };
    let jitter: Arc<dyn JitterSource> = Arc::new(created);
    Some(Arc::new(ConfigSyncSubscriber {
        client: RedisConfigSyncClient {
            cache: Arc::clone(redis),
        },
        clock: MonotonicClock {
            origin: Instant::now(),
        },
        jitter,
        callbacks: vec![resync_callback(sync, database)],
        settings: ConfigSyncSettings::default(),
    }))
}
