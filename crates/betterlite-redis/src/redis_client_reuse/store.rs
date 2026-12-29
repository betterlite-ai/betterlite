use std::collections::{HashMap, VecDeque};
use std::sync::Weak;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::error::ClientReuseError;
use super::error::InitializationError;
use super::pubsub::cluster_node_connection;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::scalars::PassthroughValue;
use crate::redis_connection_settings::model::settings::RedisConnectionSettings;
use crate::redis_live_client::open::initialize_commands;
use crate::redis_live_client::{LiveAsyncClient, LiveClientFactory};
use crate::request_batch::lock;

// litellm.caching.llm_caching_handler.LLMClientCache keeps at most 200 clients; the oldest one goes first.
const MAX_ENTRIES: usize = 200;

pub struct AsyncTarget {
    pub settings: RedisConnectionSettings,
    pub record: RedisClient,
    pub pool: Option<PoolConfig>,
}

pub trait ClientInitializer: Send + Sync {
    fn resolve(&self) -> BoxFuture<'_, Result<Arc<AsyncTarget>, ClientReuseError>>;
}

// An initialized redis-py client is cached before it connects, so a failed socket must not repeat manager reads.
#[derive(Default)]
pub struct ClientEntry {
    pub target: OnceCell<Arc<AsyncTarget>>,
    pub idle: Mutex<Option<LiveAsyncClient>>,
    pub primary: OnceCell<RedisClient>,
    pub connection: Arc<OnceCell<LiveAsyncClient>>,
}

impl ClientEntry {
    pub(super) async fn open(
        &self,
        target: &AsyncTarget,
        factory: &LiveClientFactory,
    ) -> Result<LiveAsyncClient, ClientReuseError> {
        let open = || factory.open_async(&target.record, target.pool.as_ref());
        let RedisClient::Cluster(group) = &target.record else {
            if let Some(held) = lock(&self.idle).clone() {
                return Ok(held);
            }
            let client = open().await?;
            return Ok(lock(&self.idle).get_or_insert(client).clone());
        };
        let dynamic = group.passthrough.get("dynamic_startup_nodes");
        let fixed = dynamic == Some(&PassthroughValue::Bool(false));
        let mut client = if fixed && !self.primary.initialized() {
            open().await?
        } else {
            self.connection.get_or_try_init(open).await?.clone()
        };
        if let LiveAsyncClient::Cluster(conn) = &mut client {
            let probe = cluster_node_connection(group)?;
            self.primary
                .get_or_try_init(|| initialize_commands(conn, 0, probe))
                .await?;
        }
        let held = self.connection.get_or_init(|| async { client }).await;
        Ok(held.clone())
    }
}

#[derive(Default)]
struct Entries {
    pending: HashMap<String, Weak<ClientEntry>>,
    clients: HashMap<String, Arc<ClientEntry>>,
    order: VecDeque<String>,
}

impl Entries {
    fn insert_new(&mut self, key: String, client: Arc<ClientEntry>) {
        self.clients.insert(key.clone(), client);
        self.order.push_back(key);
        while self.clients.len() > MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.clients.remove(&oldest);
            }
        }
    }
}

#[derive(Default)]
pub struct RedisClientStore {
    entries: Mutex<Entries>,
}

impl RedisClientStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(Entries::default()),
        }
    }

    pub fn entry(&self, key: &str) -> Result<Arc<ClientEntry>, ClientReuseError> {
        let mut entries = lock(&self.entries);
        if let Some(client) = entries.clients.get(key) {
            return Ok(Arc::clone(client));
        }
        // Share concurrent attempts without retaining a failed or cancelled initializer.
        let pending = &mut entries.pending;
        pending.retain(|_, entry| entry.upgrade().is_some());
        if let Some(current) = pending.get(key).and_then(Weak::upgrade) {
            return Ok(current);
        }
        if pending.len() >= MAX_ENTRIES {
            return Err(ClientReuseError::from(InitializationError));
        }
        let cell = Arc::default();
        pending.insert(key.to_owned(), Arc::downgrade(&cell));
        Ok(cell)
    }

    pub(super) async fn resolve(
        &self,
        key: &str,
        entry: &Arc<ClientEntry>,
        source: &dyn ClientInitializer,
    ) -> Result<Arc<AsyncTarget>, ClientReuseError> {
        entry
            .target
            .get_or_try_init(|| async {
                let client = source.resolve().await?;
                let mut entries = lock(&self.entries);
                if entries.pending.remove(key).is_some() {
                    entries.insert_new(key.to_owned(), Arc::clone(entry));
                }
                drop(entries);
                Ok(client)
            })
            .await
            .map(Arc::clone)
    }

    pub async fn get_or_open(
        &self,
        key: &str,
        factory: &LiveClientFactory,
        client: &RedisClient,
        pool: Option<&PoolConfig>,
    ) -> Result<LiveAsyncClient, ClientReuseError> {
        let known = {
            let mut entries = match self.entries.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let known = entries.clients.get(key).map(Arc::clone);
            let cell = known.unwrap_or_else(|| {
                let cell = Arc::new(ClientEntry::default());
                entries.insert_new(key.to_owned(), Arc::clone(&cell));
                cell
            });
            drop(entries);
            cell
        };
        let opened = known
            .connection
            .get_or_try_init(|| async { factory.open_async(client, pool).await })
            .await?;
        Ok(opened.clone())
    }

    pub fn remove(&self, key: &str) {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // RedisCache.disconnect releases the sockets of an initialized client without evicting its target.
        if let Some(current) = entries.clients.get_mut(key)
            && current.target.initialized()
        {
            drop(lock(&current.idle).take());
            return;
        }
        entries.clients.remove(key);
        entries.order.retain(|entry| entry != key);
    }
}
