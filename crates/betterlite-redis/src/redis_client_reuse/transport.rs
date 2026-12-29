use std::str;
use std::sync::{Arc, Mutex};

use redis::Value::BulkString;
use redis::cluster::NodeAddress;
use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo};
use redis::{ErrorKind, FromRedisValue};
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tokio::task::yield_now;

use super::cache_key::async_client_cache_key;
use super::error::ClientReuseError;
use super::pubsub::{LivePubSubClient, cluster_node_connection};
use super::store::RedisClientStore;
use super::store::{ClientEntry, ClientInitializer};
use super::sync_client::LiveSyncClient;
use crate::cache_primitives::protocol::AsyncRedisCommands as _;
use crate::redis_cache::connect::startup_client;
use crate::redis_cache_admin::RedisAdminError::{self, StartupConnection};
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::dispatch::build_client;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisConnectionSettings};
use crate::redis_live_client::{LiveAsyncClient, LiveClientError, LiveClientFactory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisCacheFamily {
    Standalone,
    Cluster,
}

#[derive(Clone)]
pub struct SyncClient(Arc<LiveSyncClient>, Option<(Handle, LiveAsyncClient)>);

impl SyncClient {
    // Like LiveSyncClient, this runs on a blocking thread. Use the same slot map and sockets as discovery.
    pub fn query<T>(&self, command: &redis::Cmd) -> Result<T, ClientReuseError>
    where
        T: FromRedisValue,
    {
        if let Some((runtime, opened)) = &self.1 {
            return Ok(runtime.block_on(opened.query(command))?);
        }
        self.0.query(command)
    }
}

#[derive(Clone)]
pub struct RedisTransport {
    pub initializer: Option<Arc<dyn ClientInitializer>>,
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
    ) -> Result<Option<bool>, ClientReuseError> {
        let record = &self.sync_client.0.client;
        let health = if matches!(record, RedisClient::Cluster(_)) {
            let opened = self.factory.open_async(record, None).await?;
            let (primary, healthy) = node_record(&opened, record, true).await?;
            self.sync_client.1 = Some((Handle::current(), opened));
            self.async_record = primary;
            Some(healthy)
        } else {
            self.async_record.clone_from(record);
            None
        };
        self.cache_key = key;
        self.initializer = Some(initializer);
        Ok(health)
    }

    pub async fn sync_startup_ping(&self) -> Result<(), RedisAdminError> {
        let client = startup_client(self).await?;
        client.ping().await.map_err(|_source| StartupConnection)?;
        Ok(())
    }

    pub async fn async_client(&self) -> Result<LiveAsyncClient, ClientReuseError> {
        if let Some(source) = self.initializer.as_deref() {
            let (client, _) = self.entry()?.open(self, source).await?;
            return Ok(client);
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
        if let Some(source) = self.initializer.as_deref() {
            let entry = self.entry()?;
            let (client, target) = entry.open(self, source).await?;
            return Ok(LivePubSubClient {
                client,
                record: target.clone(),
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

// An unaggregated PING identifies a primary for a separate INFO or RESP2 subscription socket.
pub(super) async fn node_record(
    client: &LiveAsyncClient,
    record: &RedisClient,
    require_primary: bool,
) -> Result<(RedisClient, bool), ClientReuseError> {
    let (LiveAsyncClient::Cluster(cluster), RedisClient::Cluster(group)) = (client, record) else {
        return Ok((record.clone(), true));
    };
    let mut fields = cluster_node_connection(group)?;
    let route = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
    let mut connection = cluster.clone();
    // redis-rs rejects an empty command locally with Client only after routing it to a primary.
    if require_primary
        && let Err(source) = connection
            .route_command(redis::Cmd::new(), route.clone())
            .await
        && source.kind() != ErrorKind::Client
    {
        return Err(ClientReuseError::from(LiveClientError::Redis(source)));
    }
    let Ok(replies) = connection.route_command(redis::cmd("PING"), route).await else {
        return Ok((RedisClient::Direct(fields), false));
    };
    let Some((BulkString(address), _)) = replies.as_map_iter().and_then(|mut nodes| nodes.next())
    else {
        return Err(ClientReuseError::NoPubSubNode);
    };
    let endpoint = str::from_utf8(address).map_err(|_source| ClientReuseError::NoPubSubNode)?;
    let node = NodeAddress::try_from(endpoint).map_err(LiveClientError::Redis)?;
    fields.host = Some(node.host().to_owned());
    fields.port = Some(i64::from(node.port()));
    let healthy = replies.extract_error().is_ok();
    Ok((RedisClient::Direct(fields), healthy))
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
