use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::convert::Infallible;
use std::future::ready;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_models::available_models::cache::CacheError;
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::identity::provider_id::ProviderId;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::state::auth_model_lists::{CatalogModels, ListingError, ProviderListings};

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

pub(crate) struct Fetch {
    pub(crate) provider: ProviderId,
    pub(crate) parameters: LiteLlmParams,
    pub(crate) listings: Arc<ProviderListings>,
}

impl Fetch {
    pub(crate) fn key(&self) -> Result<String, serde_json::Error> {
        let params = &self.parameters;
        let identity = serde_json::to_vec(&(
            self.provider,
            &params.model,
            &params.api_base,
            params.api_key.as_ref().map(ExposeSecret::expose_secret),
            &params.api_version,
            params.custom_llm_provider,
        ))?;
        Ok(hex::encode(Sha256::digest(identity)))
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
                tracing::warn!(%error, "Error getting valid models");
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
        let mut tasks = JoinSet::new();
        // The worker retains the key and permit through completion even if the requesting HTTP future is dropped.
        tasks.spawn_blocking(move || owner.run(&shared, &fetch));
        match tasks.join_next().await {
            Some(Ok(models)) => models,
            Some(Err(error)) => {
                tracing::warn!(%error, "provider listing worker failed");
                Vec::new()
            }
            None => Vec::new(),
        }
    }
}

async fn wait(mut waiter: watch::Receiver<Vec<String>>) -> Vec<String> {
    if waiter.changed().await.is_err() {
        return Vec::new();
    }
    waiter.borrow_and_update().clone()
}

// The authorization API is synchronous at the provider boundary. Collect only the endpoints the caller can list.
pub(crate) struct Listing<'request> {
    catalog: &'request Arc<CatalogModels>,
    pending: Mutex<IndexMap<String, Fetch>>,
    answers: Mutex<BTreeMap<String, Vec<String>>>,
}

impl<'request> From<&'request Arc<CatalogModels>> for Listing<'request> {
    fn from(catalog: &'request Arc<CatalogModels>) -> Self {
        Self {
            catalog,
            pending: Mutex::default(),
            answers: Mutex::default(),
        }
    }
}

impl ProviderModels for Listing<'_> {
    fn valid_models(
        &self,
        provider: Option<&str>,
        parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        self.catalog.models(provider, parameters, self)
    }
}

impl Listing<'_> {
    pub(crate) fn record(&self, key: String, fetch: Fetch) -> Result<Vec<String>, CacheError> {
        // Retain hits too, since a long listing can evict its earliest rows before authorization consumes the answers.
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(models) = answers.get(&key) {
            return Ok(models.clone());
        }
        if let Some(models) = self.catalog.lookup(fetch.provider, &fetch.parameters)? {
            answers.insert(key, models.clone());
            return Ok(models);
        }
        drop(answers);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_insert(fetch);
        Ok(Vec::new())
    }

    async fn resolve_with<Loader, Response, Error>(&self, load: Loader) -> Result<bool, Error>
    where
        Loader: Fn(String, Fetch) -> Response,
        Response: Future<Output = Result<(String, Vec<String>), Error>>,
    {
        let pending = mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        if pending.is_empty() {
            return Ok(false);
        }
        let mut answers = Vec::with_capacity(pending.len());
        for (key, fetch) in pending {
            answers.push(load(key, fetch).await?);
        }
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(answers);
        Ok(true)
    }

    // Slot supplies only ready results, so one poll handles the batch without waiting for permits.
    pub(crate) fn resolve_now(&self) -> Result<bool, ListingError> {
        self.resolve_with(|key, fetch| {
            let owner = self.catalog.flights.try_start(&key);
            ready(owner.map(|worker| (key, worker.run(self.catalog, &fetch))))
        })
        .now_or_never()
        .unwrap_or(Err(ListingError::Busy))
    }

    pub(crate) async fn resolve(&self) -> bool {
        let Ok(resolved) = self
            .resolve_with(|key, fetch| async move {
                let load = self.catalog.flights.load(self.catalog, &key, fetch);
                let models = timeout(LISTING_TIMEOUT, load)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "provider listing timed out");
                        Vec::new()
                    });
                Ok::<_, Infallible>((key, models))
            })
            .await;
        resolved
    }
}
