use std::sync::{Arc, Mutex};

use redis::FromRedisValue;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tokio::task::yield_now;

use super::cache_key::async_client_cache_key;
use super::error::ClientReuseError;
use super::pubsub::{LivePubSubClient, cluster_node_connection};
use super::service_hooks::ServiceHooks;
use super::store::{ClientEntry, ClientInitializer, RedisClientStore};
use super::sync_client::LiveSyncClient;
use crate::cache_primitives::protocol::AsyncRedisCommands as _;
use crate::redis_cache::connect::startup_client;
use crate::redis_cache_admin::RedisAdminError;
use crate::redis_cache_admin::health::ping_commands;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::dispatch::build_client;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisConnectionSettings};
use crate::redis_live_client::{LiveAsyncClient, LiveClientFactory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisCacheFamily {
    Standalone,
    Cluster,
}

pub struct SyncClient {
    blocking: LiveSyncClient,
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

pub struct RedisTransport {
    pub initializer: Option<Box<dyn ClientInitializer>>,
    pub local: Arc<ClientEntry>,
    pub family: RedisCacheFamily,
    pub cache_key: String,
    pub sync_client: SyncClient,
    pub async_record: RedisClient,
    pub factory: Arc<LiveClientFactory>,
    pub store: Arc<RedisClientStore>,
    pub pool: Option<PoolConfig>,
    pub cluster_client: Arc<OnceCell<LiveAsyncClient>>,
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
        let async_record = build_client(&settings, ClientKind::Async)?;
        let sync_record = build_client(&settings, ClientKind::Sync)?;
        let mut transport = Self::from_records(
            settings,
            family,
            factory,
            store,
            (sync_record, async_record),
        );
        transport.pool = pool;
        Ok(transport)
    }

    // Coordination discovers the synchronous record before the asynchronous settings are available.
    #[must_use]
    pub fn from_records(
        settings: RedisConnectionSettings,
        family: RedisCacheFamily,
        factory: Arc<LiveClientFactory>,
        store: Arc<RedisClientStore>,
        records: (RedisClient, RedisClient),
    ) -> Self {
        let cache_key = async_client_cache_key(&settings);
        let (sync_record, async_record) = records;
        let local = Arc::new(ClientEntry::default());
        let cluster_client = Arc::clone(&local.connection);
        Self {
            initializer: None,
            local,
            family,
            cache_key,
            sync_client: SyncClient {
                cluster: None,
                blocking: LiveSyncClient {
                    factory: Arc::clone(&factory),
                    client: sync_record,
                    connection: Mutex::new(None),
                },
            },
            async_record,
            factory,
            store,
            pool: None,
            cluster_client,
            settings,
        }
    }

    fn entry(&self) -> Arc<ClientEntry> {
        match self.family {
            RedisCacheFamily::Standalone => self.store.entry(&self.cache_key),
            RedisCacheFamily::Cluster => Arc::clone(&self.local),
        }
    }

    pub async fn prepare(
        &mut self,
        key: String,
        initializer: Box<dyn ClientInitializer>,
        discovery: Option<LiveAsyncClient>,
    ) -> Result<Arc<ClientEntry>, ClientReuseError> {
        self.sync_client.cluster = discovery.map(|client| (Handle::current(), client));
        self.cache_key = key;
        let entry = self.entry();
        let resolved = self
            .store
            .resolve(&self.cache_key, &entry, initializer.as_ref())
            .await;
        self.initializer = Some(initializer);
        let target = resolved?;
        self.async_record.clone_from(&target.record);
        self.settings.clone_from(&target.settings);
        self.pool.clone_from(&target.pool);
        Ok(entry)
    }

    pub async fn health_ping(
        &self,
        entry: &ClientEntry,
        hooks: &dyn ServiceHooks,
    ) -> Result<(), RedisAdminError> {
        let cell = &entry.connection;
        let opened = match cell.get() {
            Some(client) => client.clone(),
            None => startup_client(self).await?,
        };
        // A timed-out startup probe may still have a reply pending. Publish only a confirmed socket.
        if matches!(ping_commands(&opened, hooks, None).await, Ok(true)) {
            let _stored = cell.set(opened);
        }
        Ok(())
    }

    pub async fn sync_health(&self, same_target: bool) -> Result<bool, RedisAdminError> {
        let client = if let Some((_, discovered)) = &self.sync_client.cluster {
            discovered.clone()
        } else if same_target {
            startup_client(self).await?
        } else {
            self.factory
                .open_async(&self.sync_client.blocking.client, None)
                .await
                .map_err(|_source| RedisAdminError::StartupConnection)?
        };
        client
            .ping()
            .await
            .map_err(|_source| RedisAdminError::StartupConnection)
    }

    async fn initialized_client<'entry>(
        &self,
        source: &dyn ClientInitializer,
        entry: &'entry Arc<ClientEntry>,
    ) -> Result<(LiveAsyncClient, &'entry RedisClient), ClientReuseError> {
        let target = self.store.resolve(&self.cache_key, entry, source).await?;
        let cell = &entry.connection;
        let client = cell
            .get_or_try_init(|| {
                self.factory
                    .open_async(&target.record, target.pool.as_ref())
            })
            .await?;
        Ok((client.clone(), &target.record))
    }

    pub async fn async_client(&self) -> Result<LiveAsyncClient, ClientReuseError> {
        if let Some(source) = self.initializer.as_deref() {
            let entry = self.entry();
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
            entry = self.entry();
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
