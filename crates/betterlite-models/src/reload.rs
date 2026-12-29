use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{Mutex as AsyncMutex, TryLockError};

use crate::catalog::{BundledCatalog, CatalogError, ModelCatalog};
use crate::fetch_policy::client::{CatalogClient, CatalogRequest};
use crate::fetch_policy::outcome::{Retryable, Unavailable};
use crate::fetch_policy::retry::{CatalogSleeper, JitterSource};
use crate::source::{
    CatalogClock, CatalogProvenance, CatalogSnapshot, CatalogSource, CatalogStore, SourceKind,
};

pub const DEFAULT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

// SDK probes supply a fixed catalog, while the proxy shares its reloadable store.
pub trait CatalogInput: Send + Sync {
    fn into_store(self: Arc<Self>) -> Arc<CatalogStore>;
    fn current_catalog(self: Arc<Self>) -> Arc<ModelCatalog>;
}

impl CatalogInput for CatalogStore {
    fn into_store(self: Arc<Self>) -> Arc<CatalogStore> {
        self
    }

    fn current_catalog(self: Arc<Self>) -> Arc<ModelCatalog> {
        Arc::clone(&self.load().catalog)
    }
}

impl CatalogInput for ModelCatalog {
    fn into_store(self: Arc<Self>) -> Arc<CatalogStore> {
        let snapshot = CatalogSnapshot::from(self);
        Arc::new(CatalogStore::from(Arc::new(snapshot)))
    }

    fn current_catalog(self: Arc<Self>) -> Arc<ModelCatalog> {
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AdoptionFailure {
    #[error("deployment reconciliation is in progress")]
    Reconciling(#[from] TryLockError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error("could not reapply router registrations")]
    Replay {
        #[source]
        source: Arc<dyn Error + Send + Sync>,
    },
}

pub trait RuntimeRegistrations: Send + Sync {
    fn reconcile_lock(&self) -> Option<&AsyncMutex<()>>;
    fn reapply(&self, snapshot: &CatalogSnapshot) -> Result<(), AdoptionFailure>;
}

// A process without runtime registrations still adopts catalogs on the same path as one with them
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoRuntimeRegistrations;

impl RuntimeRegistrations for NoRuntimeRegistrations {
    fn reconcile_lock(&self) -> Option<&AsyncMutex<()>> {
        None
    }

    fn reapply(&self, _snapshot: &CatalogSnapshot) -> Result<(), AdoptionFailure> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FetchLimits {
    pub timeout: Duration,
    pub max_attempts: u32,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_ATTEMPT_TIMEOUT,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

// where a bundled snapshot comes from: the local switch, or a remote source that could not be fetched
pub enum BundledSource<'source> {
    Local,
    Fallback { url: &'source str, reason: String },
}

pub struct CatalogService<F = fn() -> Result<Vec<u8>, CatalogError>> {
    pub source: CatalogSource,
    pub bundled: Mutex<BundledCatalog<F>>,
    pub clock: CatalogClock,
    pub registrations: Arc<dyn RuntimeRegistrations>,
    // the one store the server holds; requests read it per call and every reload swaps it
    pub current: Arc<CatalogStore>,
}

impl<F: Fn() -> Result<Vec<u8>, CatalogError> + Send + Sync> CatalogService<F> {
    fn bundled_catalog(&self) -> Arc<ModelCatalog> {
        match self.bundled.lock() {
            Ok(mut bundled) => bundled.get(),
            Err(poisoned) => poisoned.into_inner().get(),
        }
    }

    fn bundled_snapshot(
        &self,
        source: BundledSource<'_>,
        loaded_at: DateTime<Utc>,
    ) -> Arc<CatalogSnapshot> {
        let mut bundled = match self.bundled.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let revision = bundled.get().revision.clone();
        let provenance = match source {
            BundledSource::Local => CatalogProvenance {
                kind: SourceKind::Local,
                url: None,
                is_env_forced: true,
                fallback_reason: None,
                loaded_at: Some(loaded_at),
                source_revision: revision,
                etag: None,
            },
            BundledSource::Fallback { url, reason } => CatalogProvenance {
                kind: SourceKind::Local,
                url: Some(url.to_owned()),
                is_env_forced: false,
                fallback_reason: Some(reason),
                loaded_at: Some(loaded_at),
                source_revision: revision,
                etag: None,
            },
        };
        Arc::new(CatalogSnapshot::bundled(&mut *bundled, provenance))
    }

    // stores the bundled snapshot without a fetch; a lifespan that must not reach the network seeds the store this way
    #[must_use]
    pub fn adopt_bundled(
        &self,
        source: BundledSource<'_>,
        loaded_at: DateTime<Utc>,
    ) -> Arc<CatalogSnapshot> {
        let snapshot = self.bundled_snapshot(source, loaded_at);
        self.try_publish(snapshot).unwrap_or_else(|error| {
            tracing::error!(%error, "keeping the previous catalog");
            self.current.load()
        })
    }

    // Synchronous startup seeds cannot wait on a running reconciliation.
    fn try_publish(
        &self,
        snapshot: Arc<CatalogSnapshot>,
    ) -> Result<Arc<CatalogSnapshot>, AdoptionFailure> {
        let _sync = self
            .registrations
            .reconcile_lock()
            .map(AsyncMutex::try_lock)
            .transpose()?;
        self.publish(snapshot)
    }

    async fn reload_snapshot(&self, snapshot: Arc<CatalogSnapshot>) -> ReloadOutcome {
        // Sync releases the registry before publishing its catalog, but holds this lock across both.
        let _sync = match self.registrations.reconcile_lock() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        match self.publish(snapshot) {
            Ok(adopted) => ReloadOutcome::Reloaded(adopted),
            Err(error) => ReloadOutcome::Unavailable(Unavailable {
                reason: error.to_string(),
            }),
        }
    }

    fn publish(
        &self,
        snapshot: Arc<CatalogSnapshot>,
    ) -> Result<Arc<CatalogSnapshot>, AdoptionFailure> {
        // Serialize publication and synchronous replay on the service lock. Fetches run outside it.
        let guard = self.bundled.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = self.current.load();
        self.current.store(Arc::clone(&snapshot));
        if let Err(error) = self.registrations.reapply(&snapshot) {
            self.current.store(previous);
            return Err(error);
        }
        drop(guard);
        Ok(snapshot)
    }

    pub async fn reload<C, S, J>(
        &self,
        limits: FetchLimits,
        client: &C,
        sleeper: &S,
        jitter: &mut J,
    ) -> ReloadOutcome
    where
        C: CatalogClient,
        S: CatalogSleeper,
        J: JitterSource,
    {
        let CatalogSource::Remote { url } = &self.source else {
            let snapshot = self.bundled_snapshot(BundledSource::Local, (self.clock)());
            return self.reload_snapshot(snapshot).await;
        };
        let fetch = refresh::ReloadFetch {
            limits,
            client,
            sleeper,
            jitter,
        };
        refresh::reload_remote(self, url, fetch).await
    }

    pub async fn startup<C, S, J>(
        &self,
        limits: FetchLimits,
        client: Arc<C>,
        sleeper: Arc<S>,
        jitter: J,
    ) -> Startup<BackgroundRetry<C, S, J>>
    where
        C: CatalogClient + Send + Sync + 'static,
        S: CatalogSleeper + 'static,
        J: JitterSource + Send + 'static,
    {
        match &self.source {
            CatalogSource::Local => Startup {
                snapshot: self.adopt_bundled(BundledSource::Local, (self.clock)()),
                retry: None,
            },
            CatalogSource::Remote { url } => {
                let deps = startup::RetryDeps {
                    client,
                    sleeper,
                    jitter,
                };
                let initial = startup::remote(self, url, limits, deps).await;
                Startup {
                    snapshot: initial.snapshot,
                    retry: initial.retry.map(BackgroundRetry),
                }
            }
        }
    }
}

pub struct Startup<T> {
    pub snapshot: Arc<CatalogSnapshot>,
    pub retry: Option<T>,
}

pub(crate) type StartupOutcome<C, S, J> = Startup<RetryTask<C, S, J>>;

pub struct BackgroundRetry<C, S, J>(RetryTask<C, S, J>);

pub(crate) struct RetryTask<C, S, J> {
    request: CatalogRequest,
    first_outcome: Retryable,
    limits: FetchLimits,
    client: Arc<C>,
    sleeper: Arc<S>,
    jitter: J,
}

#[derive(Clone, Debug)]
pub enum ReloadOutcome {
    Reloaded(Arc<CatalogSnapshot>),
    Unavailable(Unavailable),
}

#[derive(Clone, Debug)]
pub enum RetryOutcome {
    Adopted(Arc<CatalogSnapshot>),
    Kept,
}

mod refresh;
mod retry;
mod startup;
mod tests;
