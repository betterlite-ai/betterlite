use std::future::Future;
use std::sync::{Arc, Mutex};

use redis::{FromRedisValue, cluster_async::ClusterConnection as Cluster};
use tokio::sync::OnceCell;
use tokio::task::yield_now;
use tokio::{runtime::Handle, sync::Mutex as AsyncMutex, task::JoinSet};

use super::cache_key::async_client_cache_key;
use super::error::{ClientReuseError, needs_reconnect};
use super::pubsub::{LivePubSubClient, cluster_node_connection};
use super::service_hooks::ServiceHooks;
use super::store::{AsyncTarget, ClientEntry, ClientInitializer, RedisClientStore};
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
use crate::redis_live_client::{DEFAULT_ROUTE, Discovery, LiveClientError::Join, LiveTarget};
use crate::redis_live_client::{LiveAsyncClient, LiveClientError::Redis, LiveClientFactory};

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
            let node = initialize_commands(&mut opened, DEFAULT_ROUTE).await?;
            let mut probe = cluster_node_connection(group)?;
            probe.host = Some(node.host().to_owned());
            probe.port = Some(i64::from(node.port()));
            self.async_record = RedisClient::Direct(probe);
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
        let client = if let Some(held) = entry.connection.get() {
            held.clone()
        } else if matches!(target.record, RedisClient::Cluster(_)) {
            let cluster = self.initialized_client(source).await;
            cluster.map_err(|_error| StartupConnection)?.0
        } else {
            self.settings.clone_from(&target.settings);
            self.async_record.clone_from(&target.record);
            self.pool.clone_from(&target.pool);
            startup_client(&self).await?
        };
        let reply = ping_commands(&client, hooks, None).await;
        if matches!(reply, Err(LiveClient(Redis(error))) if needs_reconnect(&error)) {
            self.store.discard_socket(&self.cache_key, &entry);
        } else {
            let _stored = entry.connection.set(client);
        }
        Ok(())
    }

    pub async fn start_probes<F>(&self, background: F) -> Result<bool, RedisAdminError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.startup.lock().await.spawn(background);
        let client = startup_client(self).await?;
        client.ping().await.map_err(|_source| StartupConnection)
    }

    async fn initialized_client(
        &self,
        source: &dyn ClientInitializer,
    ) -> Result<(LiveAsyncClient, Arc<AsyncTarget>), ClientReuseError> {
        let entry = self.entry()?;
        let target = self.store.resolve(&self.cache_key, &entry, source).await?;
        let open = || async {
            let pool = target.pool.as_ref();
            let mut opened = self.factory.open_async(&target.record, pool).await?;
            if let LiveAsyncClient::Cluster(conn) = &mut opened {
                initialize_commands(conn, 0).await?;
            }
            Ok::<_, ClientReuseError>(opened)
        };
        let client = entry.connection.get_or_try_init(open).await?;
        Ok((client.clone(), target))
    }

    pub async fn async_client(&self) -> Result<LiveAsyncClient, ClientReuseError> {
        if let Some(source) = self.initializer.as_deref() {
            return self.initialized_client(source).await.map(|pair| pair.0);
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
        let (client, current) = match self.initializer.as_deref() {
            Some(source) => {
                let (opened, target) = self.initialized_client(source).await?;
                (opened, target.record.clone())
            }
            None => (self.async_client().await?, self.async_record.clone()),
        };
        let record = match (&client, &current) {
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
                    record: current,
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
