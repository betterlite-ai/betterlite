use std::sync::{Arc, Mutex};

use redis::FromRedisValue;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio::task::{JoinSet, yield_now};

use super::cache_key::async_client_cache_key;
use super::error::{ClientReuseError, needs_reconnect};
use super::pubsub::{LivePubSubClient, cluster_node_connection};
use super::service_hooks::ServiceHooks;
use super::store::{ClientEntry, ClientInitializer, RedisClientStore};
use super::sync_client::LiveSyncClient;
use crate::cache_primitives::protocol::AsyncRedisCommands as _;
use crate::redis_cache::connect::startup_client;
use crate::redis_cache_admin::RedisAdminError::{self, LiveClient, StartupConnection};
use crate::redis_cache_admin::health::ping_commands;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::dispatch::build_client;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisConnectionSettings};
use crate::redis_live_client::open::initialize_commands;
use crate::redis_live_client::{LiveAsyncClient, LiveClientError::Redis, LiveClientFactory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisCacheFamily {
    Standalone,
    Cluster,
}

#[derive(Clone)]
pub struct SyncClient {
    blocking: Arc<LiveSyncClient>,
    cluster: Option<(Handle, LiveAsyncClient)>,
}

impl SyncClient {
    // Like LiveSyncClient, this runs on a blocking thread. Use the same slot map and sockets as discovery.
    pub fn query<T>(&self, command: &redis::Cmd) -> Result<T, ClientReuseError>
    where
        T: FromRedisValue,
    {
        if let Some((runtime, opened)) = &self.cluster {
            return Ok(runtime.block_on(opened.query(command))?);
        }
        self.blocking.query(command)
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
        let sync_client = SyncClient {
            blocking: Arc::new(LiveSyncClient {
                factory: Arc::clone(&factory),
                client: sync_record,
                connection: Mutex::new(None),
            }),
            cluster: None,
        };
        Ok(Self {
            initializer: None,
            startup: Arc::default(),
            family,
            cache_key,
            sync_client,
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
        let record = &self.sync_client.blocking.client;
        if let RedisClient::Cluster(group) = record {
            let mut opened = self.factory.open_async(record, None).await?;
            let LiveAsyncClient::Cluster(conn) = &mut opened else {
                return Err(ClientReuseError::NoPubSubNode);
            };
            let node = initialize_commands(conn).await?;
            let mut probe = cluster_node_connection(group)?;
            probe.host = Some(node.host().to_owned());
            probe.port = Some(i64::from(node.port()));
            self.async_record = RedisClient::Direct(probe);
            self.sync_client.cluster = Some((Handle::current(), opened));
        } else {
            self.async_record.clone_from(record);
        }
        self.cache_key = key;
        self.initializer = Some(initializer);
        // Keep the task from holding a reference to its own JoinSet.
        Ok(Self {
            startup: Arc::default(),
            ..self.clone()
        })
    }

    pub async fn health_ping(mut self, hooks: &dyn ServiceHooks) -> Result<(), RedisAdminError> {
        let (Some(source), Ok(entry)) = (self.initializer.as_deref(), self.entry()) else {
            return Ok(());
        };
        let Ok(target) = self.store.resolve(&self.cache_key, &entry, source).await else {
            return Ok(());
        };
        self.settings.clone_from(&target.settings);
        self.async_record.clone_from(&target.record);
        self.pool.clone_from(&target.pool);
        let client = match entry.connection.get() {
            Some(held) => held.clone(),
            None if matches!(target.record, RedisClient::Cluster(_)) => {
                let opened = self.initialized_client(source, &entry).await;
                opened.map_err(|_error| StartupConnection)?.0
            }
            None => startup_client(&self).await?,
        };
        let reply = ping_commands(&client, hooks, None).await;
        if matches!(reply, Err(LiveClient(Redis(error))) if needs_reconnect(&error)) {
            self.store.discard_socket(&self.cache_key, &entry);
        } else {
            let _stored = entry.connection.set(client);
        }
        Ok(())
    }

    pub async fn sync_health(&self) -> Result<bool, RedisAdminError> {
        let client = startup_client(self).await?;
        client.ping().await.map_err(|_source| StartupConnection)
    }

    async fn initialized_client<'entry>(
        &self,
        source: &dyn ClientInitializer,
        entry: &'entry Arc<ClientEntry>,
    ) -> Result<(LiveAsyncClient, &'entry RedisClient), ClientReuseError> {
        let target = self.store.resolve(&self.cache_key, entry, source).await?;
        let record = &target.record;
        let client = entry
            .connection
            .get_or_try_init(|| async {
                let pool = target.pool.as_ref();
                let mut opened = self.factory.open_async(record, pool).await?;
                if let LiveAsyncClient::Cluster(conn) = &mut opened {
                    initialize_commands(conn).await?;
                }
                Ok::<_, ClientReuseError>(opened)
            })
            .await?;
        Ok((client.clone(), record))
    }

    pub async fn async_client(&self) -> Result<LiveAsyncClient, ClientReuseError> {
        if let Some(source) = self.initializer.as_deref() {
            let entry = self.entry()?;
            let (opened, _) = self.initialized_client(source, &entry).await?;
            return Ok(opened);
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
        let entry;
        let (client, current) = if let Some(source) = self.initializer.as_deref() {
            entry = self.entry()?;
            self.initialized_client(source, &entry).await?
        } else {
            (self.async_client().await?, &self.async_record)
        };
        let record = match (&client, current) {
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
                    record: current.clone(),
                    factory: Arc::clone(&self.factory),
                });
            }
        };
        let key = format!("{}-pubsub", self.cache_key);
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
