use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use redis::{FromRedisValue, RedisError};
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
use crate::redis_cache_admin::RedisAdminError::{self, LiveClient};
use crate::redis_cache_admin::health::ping_commands;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::dispatch::build_client;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisConnectionSettings};
use crate::redis_live_client::{LiveAsyncClient, LiveClientError::Redis, LiveClientFactory};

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
        let async_record = build_client(&settings, ClientKind::Async)?;
        let sync_record = build_client(&settings, ClientKind::Sync)?;
        let records = (sync_record, async_record);
        let mut transport = Self::from_records(settings, family, factory, store, records);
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
        (sync_record, async_record): (RedisClient, RedisClient),
    ) -> Self {
        let local = Arc::new(ClientEntry::default());
        let sync_client = SyncClient {
            blocking: LiveSyncClient {
                factory: Arc::clone(&factory),
                client: sync_record,
                connection: Mutex::new(None),
            },
            cluster: None,
        };
        Self {
            initializer: None,
            family,
            cache_key: async_client_cache_key(&settings),
            sync_client,
            async_record,
            factory,
            store,
            pool: None,
            cluster_client: Arc::clone(&local.connection),
            local,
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
        let source = &**self.initializer.insert(initializer);
        let target = self.store.resolve(&self.cache_key, &entry, source).await?;
        self.async_record.clone_from(&target.record);
        self.settings.clone_from(&target.settings);
        self.pool.clone_from(&target.pool);
        Ok(entry)
    }

    pub async fn health_ping(
        &self,
        entry: &Arc<ClientEntry>,
        hooks: &dyn ServiceHooks,
    ) -> Result<(), RedisAdminError> {
        let client = match entry.connection.get() {
            Some(held) => Cow::Borrowed(held),
            None => Cow::Owned(startup_client(self).await?),
        };
        let reply = ping_commands(client.as_ref(), hooks, None).await;
        let broken = matches!(reply, Err(LiveClient(Redis(error))) if needs_reconnect(&error));
        match client {
            Cow::Borrowed(_) if broken => self.store.discard_socket(&self.cache_key, entry),
            Cow::Owned(opened) if !broken => {
                let _stored = entry.connection.set(opened);
            }
            Cow::Borrowed(_) | Cow::Owned(_) => {}
        }
        Ok(())
    }

    pub async fn sync_health(&self, same_target: bool) -> Result<bool, RedisAdminError> {
        let failure = |_source| RedisAdminError::StartupConnection;
        let client = if same_target && self.sync_client.cluster.is_none() {
            startup_client(self).await?
        } else {
            let record = &self.sync_client.blocking.client;
            let opening = self.factory.open_async(record, None);
            opening.await.map_err(failure)?
        };
        client.ping().await.map_err(failure)
    }

    async fn initialized_client<'entry>(
        &self,
        source: &dyn ClientInitializer,
        entry: &'entry Arc<ClientEntry>,
    ) -> Result<(LiveAsyncClient, &'entry RedisClient), ClientReuseError> {
        let target = self.store.resolve(&self.cache_key, entry, source).await?;
        let record = &target.record;
        let open = || self.factory.open_async(record, target.pool.as_ref());
        let client = entry.connection.get_or_try_init(open).await?;
        Ok((client.clone(), record))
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

fn needs_reconnect(error: &RedisError) -> bool {
    match error.code().unwrap_or_default() {
        "NOAUTH" | "WRONGPASS" | "LOADING" => true,
        "ERR" => matches!(
            error.detail().unwrap_or_default(),
            "max number of clients reached"
                | "invalid password"
                | "Client sent AUTH, but no password is set"
                | "AUTH <password> called without any password configured for the default user. Are you sure your configuration is correct?"
                | "problem with LDAP service"
        ),
        "NOPERM" | "OOM" | "EXECABORT" | "NOSCRIPT" | "READONLY" | "ASK" | "TRYAGAIN" | "MOVED"
        | "CLUSTERDOWN" | "CROSSSLOT" | "MASTERDOWN" => false,
        _ => error.is_io_error(),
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
