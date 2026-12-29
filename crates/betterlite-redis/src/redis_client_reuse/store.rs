use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::error::ClientReuseError;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::RedisConnectionSettings;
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
    fn resolve(&self) -> BoxFuture<'_, Result<Box<AsyncTarget>, ClientReuseError>>;
}

// An initialized redis-py client is cached before it connects, so a failed socket must not repeat manager reads.
#[derive(Clone, Default)]
pub struct ClientEntry {
    pub target: Arc<OnceCell<Box<AsyncTarget>>>,
    pub(super) connection: Arc<OnceCell<LiveAsyncClient>>,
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
            Arc::make_mut(current).connection = Arc::default();
            return;
        }
        entries.clients.remove(key);
        entries.order.retain(|entry| entry != key);
    }

    pub fn evict(&self, key: &str) {
        let mut entries = lock(&self.entries);
        entries.pending.remove(key);
        entries.clients.remove(key);
        entries.order.retain(|entry| entry != key);
    }
}
