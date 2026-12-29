use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::WildcardError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::timeout;

use self::fetch::{Fetch, ListingError};
use crate::state::auth_model_lists::CatalogModels;

pub(crate) mod fetch;
pub(crate) mod identity;
mod tests;

// Leave blocking threads available to the rest of the server even when providers are slow.
const PROVIDER_WORKERS: usize = 16;
// Include queueing and notification in the longest provider's request deadline.
const LISTING_TIMEOUT: Duration = Duration::from_mins(100);

type Active = BTreeMap<String, watch::Receiver<Vec<String>>>;

enum Claim {
    Started(Owner),
    Pending(watch::Receiver<Vec<String>>),
}

pub(crate) struct Flights {
    active: Arc<Mutex<Active>>,
    workers: Arc<Semaphore>,
}

impl Default for Flights {
    fn default() -> Self {
        Self {
            active: Arc::default(),
            workers: Arc::new(Semaphore::new(PROVIDER_WORKERS)),
        }
    }
}

pub(crate) struct Owner {
    active: Arc<Mutex<Active>>,
    key: String,
    finished: watch::Sender<Vec<String>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl Owner {
    fn run(self, catalog: &CatalogModels, fetch: &Fetch) -> Vec<String> {
        let models = match catalog.fetch(fetch) {
            Ok(models) => models,
            Err(error) => {
                error.warn(fetch.provider);
                return Vec::new();
            }
        };
        self.finished.send_replace(models.clone());
        models
    }
}

impl Flights {
    fn claim(&self, key: &str, permit: OwnedSemaphorePermit) -> Claim {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        match active.entry(key.to_owned()) {
            Entry::Occupied(entry) => Claim::Pending(entry.get().clone()),
            Entry::Vacant(entry) => {
                let (finished, receiver) = watch::channel(Vec::new());
                entry.insert(receiver);
                Claim::Started(Owner {
                    active: Arc::clone(&self.active),
                    key: key.to_owned(),
                    finished,
                    _permit: permit,
                })
            }
        }
    }

    pub(crate) fn try_start(&self, key: &str) -> Result<Owner, ListingError> {
        let permit = Arc::clone(&self.workers).try_acquire_owned()?;
        match self.claim(key, permit) {
            Claim::Started(owner) => Ok(owner),
            Claim::Pending(_) => Err(ListingError::Busy),
        }
    }

    async fn load(&self, catalog: &Arc<CatalogModels>, key: &str, fetch: Fetch) -> Vec<String> {
        let pending = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned();
        if let Some(waiter) = pending {
            return wait(waiter).await;
        }
        let Ok(permit) = Arc::clone(&self.workers).acquire_owned().await else {
            return Vec::new();
        };
        let owner = match self.claim(key, permit) {
            Claim::Started(owner) => owner,
            Claim::Pending(waiter) => return wait(waiter).await,
        };
        let shared = Arc::clone(catalog);
        let provider = fetch.provider;
        // A running blocking call survives HTTP cancellation. Shutdown must still wait for it.
        catalog
            .tasks
            .spawn_blocking(move || owner.run(&shared, &fetch))
            .await
            .unwrap_or_else(|_error| {
                tracing::warn!(%provider, "provider listing worker failed");
                Vec::new()
            })
    }
}

async fn wait(mut waiter: watch::Receiver<Vec<String>>) -> Vec<String> {
    if waiter.changed().await.is_err() {
        return Vec::new();
    }
    waiter.borrow_and_update().clone()
}

#[derive(Clone, Copy)]
pub(crate) enum Execution {
    Inline,
    Worker,
}

impl Execution {
    async fn run(
        self,
        catalog: &Arc<CatalogModels>,
        key: &str,
        fetch: Fetch,
    ) -> Result<Vec<String>, WildcardError> {
        match self {
            Self::Inline => {
                let owner = catalog.flights.try_start(key).map_err(|error| {
                    error.warn(fetch.provider);
                    WildcardError::Lookup
                })?;
                Ok(owner.run(catalog, &fetch))
            }
            Self::Worker => {
                let provider = fetch.provider;
                let load = catalog.flights.load(catalog, key, fetch);
                Ok(timeout(LISTING_TIMEOUT, load)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%provider, %error, "provider listing timed out");
                        Vec::new()
                    }))
            }
        }
    }
}

// The authorization API is synchronous at the provider boundary. Collect only the endpoints the caller can list.
pub(crate) struct Listing<'request> {
    catalog: &'request Arc<CatalogModels>,
    batch: Mutex<Batch>,
}

type Answers = BTreeMap<String, VecDeque<Vec<String>>>;

#[derive(Default)]
struct Batch {
    pending: Vec<(String, Fetch)>,
    // Each pass can reveal more occurrences. Preserve earlier answers, including failed rows.
    replay: Answers,
    answers: Answers,
}

impl<'request> From<&'request Arc<CatalogModels>> for Listing<'request> {
    fn from(catalog: &'request Arc<CatalogModels>) -> Self {
        Self {
            catalog,
            batch: Mutex::default(),
        }
    }
}

impl ProviderModels for Listing<'_> {
    fn valid_models(
        &self,
        provider: Option<&str>,
        parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        let names = self.catalog.models(provider, parameters, self)?;
        // An incomplete inference could put a later provider's wildcard ahead of an earlier one.
        if provider.is_none() && self.has_pending() {
            return Some(Vec::new());
        }
        Some(names)
    }
}

impl Listing<'_> {
    pub(crate) fn has_pending(&self) -> bool {
        !self
            .batch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .is_empty()
    }

    fn record(&self, key: String, fetch: Fetch) -> Result<Vec<String>, ListingError> {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = batch.replay.get_mut(&key).and_then(VecDeque::pop_front);
        let answer = match previous {
            Some(models) => Some(models),
            // Once a row must wait, later cache entries may expire before their turn.
            None if batch.pending.is_empty() => {
                self.catalog.lookup(fetch.provider, &fetch.cache_params)?
            }
            None => None,
        };
        if let Some(models) = answer {
            batch
                .answers
                .entry(key)
                .or_default()
                .push_back(models.clone());
            return Ok(models);
        }
        batch.pending.push((key, fetch));
        Ok(Vec::new())
    }

    // Inference can add wildcards, and the agent's ceiling can itself require provider discovery.
    pub(crate) async fn expand<F, Fut, E>(
        &self,
        execution: Execution,
        collect: F,
    ) -> Result<Vec<String>, E>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<Vec<String>, E>> + Send,
        E: From<WildcardError>,
    {
        let mut names = collect().await?;
        while self.resolve(execution).await? {
            names = collect().await?;
        }
        Ok(names)
    }

    pub(crate) async fn resolve(&self, execution: Execution) -> Result<bool, WildcardError> {
        let pending = {
            let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
            mem::take(&mut batch.pending)
        };
        if pending.is_empty() {
            return Ok(false);
        }
        for (key, fetch) in pending {
            // Only successful responses populate the cache, so a failed row leaves its successor free to retry.
            let models = match self.catalog.lookup(fetch.provider, &fetch.cache_params) {
                Ok(Some(cached)) => cached,
                Ok(None) => execution.run(self.catalog, &key, fetch).await?,
                Err(error) => {
                    ListingError::Cache(error).warn(fetch.provider);
                    Vec::new()
                }
            };
            self.batch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .answers
                .entry(key)
                .or_default()
                .push_back(models);
        }
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        batch.replay = mem::take(&mut batch.answers);
        Ok(true)
    }
}
