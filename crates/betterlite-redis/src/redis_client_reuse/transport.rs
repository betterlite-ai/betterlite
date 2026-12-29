use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use redis::{FromRedisValue, cluster_async::ClusterConnection as Cluster};
use tokio::sync::OnceCell;
use tokio::task::yield_now;
use tokio::{runtime::Handle, sync::Mutex as AsyncMutex, task::JoinSet};

use super::cache_key::async_client_cache_key;
use super::error::ClientReuseError;
use super::error::needs_reconnect;
use super::pubsub::{LivePubSubClient, cluster_node_connection};
use super::service_hooks::ServiceHooks;
use super::store::RedisClientStore;
use super::store::{ClientEntry, ClientInitializer};
use super::sync_client::LiveSyncClient;
use crate::cache_primitives::protocol::AsyncRedisCommands as _;
use crate::redis_cache::connect::startup_client;
use crate::redis_cache_admin::RedisAdminError::{self, LiveClient, StartupConnection};
use crate::redis_cache_admin::health::ping_commands;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::dispatch::build_client;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisConnectionSettings};
use crate::redis_live_client::LiveClientError::{Join, Redis};
use crate::redis_live_client::open::initialize_commands;
use crate::redis_live_client::{DEFAULT_ROUTE, Discovery, LiveTarget};
use crate::redis_live_client::{LiveAsyncClient, LiveClientFactory};
use crate::request_batch::lock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisCacheFamily {
    Standalone,
    Cluster,
}

#[derive(Clone)]
pub struct SyncClient(Arc<LiveSyncClient>, Option<(Handle, Cluster<Discovery>)>);

impl SyncClient {
    // Like LiveSyncClient, this runs on a blocking thread. Use the same slot map and sockets as discovery.
    pub fn query<T>(&self, command: &redis::Cmd) -> Result<T, ClientReuseError>
    where
        T: FromRedisValue,
    {
        if let Some((runtime, opened)) = &self.1 {
            let reply = runtime.block_on(command.query_async(&mut opened.clone()));
            return Ok(reply.map_err(Redis)?);
        }
        self.0.query(command)
    }
}

#[derive(Clone)]
pub struct RedisTransport {
    pub initializer: Option<Arc<dyn ClientInitializer>>,
    pub startup: Arc<AsyncMutex<JoinSet<()>>>,
    pub family: RedisCacheFamily,
    pub cache_key: String,
    pub sync_client: SyncClient,
    pub async_record: RedisClient,
    pub factory: Arc<LiveClientFactory>,
    pub store: Arc<RedisClientStore>,
    pub pool: Option<PoolConfig>,
    pub cluster_client: Arc<OnceCell<LiveAsyncClient>>,
    pub local: Arc<ClientEntry>,
    pub settings: RedisConnectionSettings,
}

impl RedisTransport {
    pub fn new(
        settings: RedisConnectionSettings,
        family: RedisCacheFamily,
        factory: Arc<LiveClientFactory>,
        store: Arc<RedisClientStore>,
        pool: Option<PoolConfig>,
    ) -> Result<Self, ClientReuseError> {
        let cache_key = async_client_cache_key(&settings);
        let async_record = build_client(&settings, ClientKind::Async)?;
        let sync_record = build_client(&settings, ClientKind::Sync)?;
        let local = Arc::new(ClientEntry::default());
        let blocking = Arc::new(LiveSyncClient {
            factory: Arc::clone(&factory),
            client: sync_record,
            connection: Mutex::new(None),
        });
        Ok(Self {
            initializer: None,
            startup: Arc::default(),
            family,
            cache_key,
            sync_client: SyncClient(blocking, None),
            async_record,
            factory,
            store,
            pool,
            cluster_client: Arc::clone(&local.connection),
            local,
            settings,
        })
    }

    pub fn entry(&self) -> Result<Arc<ClientEntry>, ClientReuseError> {
        match self.family {
            RedisCacheFamily::Standalone => self.store.entry(&self.cache_key),
            RedisCacheFamily::Cluster => Ok(Arc::clone(&self.local)),
        }
    }

    pub async fn prepare(
        &mut self,
        key: String,
        initializer: Arc<dyn ClientInitializer>,
    ) -> Result<Self, ClientReuseError> {
        let record = &self.sync_client.0.client;
        if let RedisClient::Cluster(group) = record {
            let blocking = Arc::clone(&self.sync_client.0);
            let runtime = Handle::current();
            let open = runtime
                .spawn_blocking(move || blocking.factory.blocking_endpoint(&blocking.client));
            let LiveTarget::Cluster(client) = open.await.map_err(Join)??.target else {
                return Err(ClientReuseError::NoPubSubNode);
            };
            let mut opened = client.get_async_generic_connection().await.map_err(Redis)?;
            let probe = cluster_node_connection(group)?;
            self.async_record = initialize_commands(&mut opened, DEFAULT_ROUTE, probe).await?;
            self.sync_client.1 = Some((runtime, opened));
        } else {
            self.async_record.clone_from(record);
        }
        self.cache_key = key;
        self.initializer = Some(initializer);
        // Give the probe a separate task set so it cannot keep its own JoinSet alive.
        let probe = self.clone();
        self.startup = Arc::default();
        Ok(probe)
    }

    pub async fn health_ping(mut self, hooks: &dyn ServiceHooks) -> Result<(), RedisAdminError> {
        let (Some(source), Ok(entry)) = (self.initializer.as_deref(), self.entry()) else {
            return Ok(());
        };
        let Ok(target) = self.store.resolve(&self.cache_key, &entry, source).await else {
            return Ok(());
        };
        let idle = lock(&entry.idle).take();
        let client = if let Some(held) = idle {
            held
        } else {
            if matches!(target.record, RedisClient::Cluster(_)) {
                let cluster = entry.open(target, &self.factory);
                cluster.await.map_err(|_error| StartupConnection)?;
            }
            self.settings.clone_from(&target.settings);
            self.async_record
                .clone_from(entry.primary.get().unwrap_or(&target.record));
            self.pool.clone_from(&target.pool);
            startup_client(&self).await?
        };
        let reply = ping_commands(&client, hooks, None).await;
        if !matches!(reply, Err(LiveClient(Redis(error))) if needs_reconnect(&error)) {
            lock(&entry.idle).get_or_insert(client);
        }
        Ok(())
    }

    pub async fn start_probes(&self, job: BoxFuture<'static, ()>) -> Result<bool, RedisAdminError> {
        self.startup.lock().await.spawn(job);
        let client = startup_client(self).await?;
        client.ping().await.map_err(|_source| StartupConnection)
    }

    pub async fn async_client(&self) -> Result<LiveAsyncClient, ClientReuseError> {
        if let Some(source) = self.initializer.as_deref() {
            let entry = self.entry()?;
            let target = self.store.resolve(&self.cache_key, &entry, source).await?;
            return entry.open(target, &self.factory).await;
        }
        match self.family {
            RedisCacheFamily::Standalone => {
                self.stored_client(&self.cache_key, &self.async_record)
                    .await
            }
            RedisCacheFamily::Cluster => {
                if let Some(client) = self.cluster_client.get() {
                    return Ok(client.clone());
                }
                let opened = self
                    .factory
                    .open_async(&self.async_record, self.pool.as_ref())
                    .await?;
                if !matches!(&opened, LiveAsyncClient::Cluster(_)) {
                    return Ok(opened);
                }
                let held = self.cluster_client.get_or_init(|| async { opened }).await;
                Ok(held.clone())
            }
        }
    }

    pub fn mget(&self, keys: &[String]) -> Result<Vec<redis::Value>, ClientReuseError> {
        let Some(command) = mget_command(keys) else {
            return Ok(Vec::new());
        };
        self.sync_client.query(&command)
    }

    pub async fn async_mget(&self, keys: &[String]) -> Result<Vec<redis::Value>, ClientReuseError> {
        let Some(command) = mget_command(keys) else {
            return Ok(Vec::new());
        };
        let client = self.async_client().await?;
        Ok(client.query(&command).await?)
    }

    pub async fn pubsub_client(&self) -> Result<LivePubSubClient, ClientReuseError> {
        let key = format!("{}-pubsub", self.cache_key);
        if let Some(source) = self.initializer.as_deref() {
            let entry = self.entry()?;
            let target = self.store.resolve(&self.cache_key, &entry, source).await?;
            let (client, record) = if let RedisClient::Cluster(group) = &target.record {
                let node = RedisClient::Direct(cluster_node_connection(group)?);
                (self.stored_client(&key, &node).await?, node)
            } else {
                let opened = entry.open(target, &self.factory).await?;
                (opened, target.record.clone())
            };
            return Ok(LivePubSubClient {
                client,
                record,
                factory: Arc::clone(&self.factory),
            });
        }
        let client = self.async_client().await?;
        let record = match (&client, &self.async_record) {
            (LiveAsyncClient::Cluster(_), RedisClient::Cluster(cluster_record)) => {
                RedisClient::Direct(cluster_node_connection(cluster_record)?)
            }
            (LiveAsyncClient::Standalone(_) | LiveAsyncClient::Sentinel(_), _)
            | (
                // open_async builds a Cluster client only from a Cluster record, so this arm is unreachable
                LiveAsyncClient::Cluster(_),
                RedisClient::Direct(_) | RedisClient::Url(_) | RedisClient::Sentinel(_),
            ) => {
                return Ok(LivePubSubClient {
                    client,
                    record: self.async_record.clone(),
                    factory: Arc::clone(&self.factory),
                });
            }
        };
        let opened = self.stored_client(&key, &record).await?;
        Ok(LivePubSubClient {
            client: opened,
            record,
            factory: Arc::clone(&self.factory),
        })
    }

    async fn stored_client(
        &self,
        key: &str,
        record: &RedisClient,
    ) -> Result<LiveAsyncClient, ClientReuseError> {
        self.store
            .get_or_open(key, &self.factory, record, self.pool.as_ref())
            .await
    }

    pub async fn close_pubsub_client(&self) {
        self.store.remove(&format!("{}-pubsub", self.cache_key));
        // the dropped client's driver task needs one poll to observe the close
        yield_now().await;
    }
}

// litellm uses mget_nonatomic on a cluster and a plain mget elsewhere; both send nothing for an empty list.
fn mget_command(keys: &[String]) -> Option<redis::Cmd> {
    if keys.is_empty() {
        return None;
    }
    let mut command = redis::cmd("MGET");
    command.arg(keys);
    Some(command)
}
