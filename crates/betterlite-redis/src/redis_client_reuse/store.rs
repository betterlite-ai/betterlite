use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use futures_util::future::BoxFuture;
use redis::Value::{Array, BulkString, Int, Map};
use redis::cluster_routing::{
    MultiSlotArgPattern, MultipleNodeRoutingInfo, Route, RoutingInfo, SlotAddr,
};
use redis::{ErrorKind, Value, cluster::NodeAddress, cmd};
use tokio::sync::OnceCell;

use super::error::ClientReuseError;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::RedisConnectionSettings;
use crate::redis_live_client::{LiveAsyncClient, LiveClientError, LiveClientFactory};
use crate::request_batch::lock;

// litellm.caching.llm_caching_handler.LLMClientCache keeps at most 200 clients; the oldest one goes first.
const MAX_ENTRIES: usize = 200;

pub struct AsyncTarget {
    pub settings: RedisConnectionSettings,
    pub record: RedisClient,
    pub pool: Option<PoolConfig>,
}

pub trait ClientInitializer: Send + Sync {
    fn resolve(&self) -> BoxFuture<'_, Result<Box<AsyncTarget>, ClientReuseError>>;
}

// An initialized redis-py client is cached before it connects, so a failed socket must not repeat manager reads.
#[derive(Clone, Default)]
pub struct ClientEntry {
    pub target: Arc<OnceCell<Box<AsyncTarget>>>,
    pub connection: Arc<OnceCell<LiveAsyncClient>>,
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
            return Err(ClientReuseError::Initialization);
        }
        let cell = Arc::default();
        pending.insert(key.to_owned(), Arc::downgrade(&cell));
        drop(entries);
        Ok(cell)
    }

    pub(super) async fn resolve<'entry>(
        &self,
        key: &str,
        entry: &'entry Arc<ClientEntry>,
        source: &dyn ClientInitializer,
    ) -> Result<&'entry AsyncTarget, ClientReuseError> {
        entry
            .target
            .get_or_try_init(|| async {
                let client = source.resolve().await?;
                let mut entries = lock(&self.entries);
                let pending = entries.pending.get(key);
                if pending.is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(entry))) {
                    entries.pending.remove(key);
                    entries.insert_new(key.to_owned(), Arc::clone(entry));
                }
                drop(entries);
                Ok(client)
            })
            .await
            .map(Box::as_ref)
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

    pub(super) fn discard_socket(&self, key: &str, entry: &Arc<ClientEntry>) {
        // A concurrent eviction may already have replaced this client.
        if let Some(current) = lock(&self.entries).clients.get_mut(key)
            && Arc::ptr_eq(current, entry)
        {
            Arc::make_mut(current).connection = Arc::default();
        }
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
            if !matches!(current.connection.get(), Some(LiveAsyncClient::Cluster(_))) {
                Arc::make_mut(current).connection = Arc::default();
            }
            return;
        }
        entries.clients.remove(key);
        entries.order.retain(|entry| entry != key);
    }
}

pub(super) async fn open_target(
    factory: &LiveClientFactory,
    record: &RedisClient,
    pool: Option<&PoolConfig>,
) -> Result<(LiveAsyncClient, Option<NodeAddress>), ClientReuseError> {
    let mut opened = factory.open_async(record, pool).await?;
    let LiveAsyncClient::Cluster(conn) = &mut opened else {
        return Ok((opened, None));
    };
    let invalid = ClientReuseError::Live(LiveClientError::InvalidSetting { field: "COMMAND" });
    let first = vec![(Route::new(0, SlotAddr::Master), Vec::new())];
    let route = MultipleNodeRoutingInfo::MultiSlot((first, MultiSlotArgPattern::KeysOnly));
    let query = |nodes| RoutingInfo::MultiNode((nodes, None));
    let primary = conn.route_command(cmd("COMMAND"), query(route));
    let replies = match primary.await.and_then(Value::extract_error) {
        Err(error) if error.kind() == ErrorKind::ClusterConnectionNotFound => conn
            .route_command(cmd("COMMAND"), query(MultipleNodeRoutingInfo::AllMasters))
            .await
            .and_then(Value::extract_error),
        result => result,
    }
    .map_err(LiveClientError::Redis)?;
    let Map(owners) = replies else {
        return Err(invalid);
    };
    let Some((BulkString(address), Array(commands))) = owners.first() else {
        return Err(invalid);
    };
    for row in commands {
        if !matches!(row.as_sequence(), Some([_, Int(_), Array(_), _, _, _, ..])) {
            return Err(invalid);
        }
    }
    let endpoint = String::from_utf8_lossy(address);
    let node = endpoint
        .parse::<NodeAddress>()
        .map_err(LiveClientError::Redis)?;
    Ok((opened, Some(node)))
}
