use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::error::ClientReuseError;
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::pool::PoolConfig;
use crate::redis_connection_settings::model::settings::RedisConnectionSettings;
use crate::redis_live_client::{LiveAsyncClient, LiveClientFactory};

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
#[derive(Default)]
pub(super) struct ClientEntry {
    pub(super) target: OnceCell<Box<AsyncTarget>>,
    pub(super) connection: OnceCell<LiveAsyncClient>,
}

#[derive(Default)]
struct Entries {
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

    pub(super) fn entry(&self, key: &str) -> Arc<ClientEntry> {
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
    }

    pub async fn get_or_open(
        &self,
        key: &str,
        factory: &LiveClientFactory,
        client: &RedisClient,
        pool: Option<&PoolConfig>,
    ) -> Result<LiveAsyncClient, ClientReuseError> {
        let known = self.entry(key);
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
        entries.clients.remove(key);
        entries.order.retain(|entry| entry != key);
    }
}
