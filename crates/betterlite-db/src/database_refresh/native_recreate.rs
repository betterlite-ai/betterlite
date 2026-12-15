use std::error::Error as StdError;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant as StdInstant};

use deadpool_postgres::{Hook, HookError, Pool};
use tokio::sync::OwnedSemaphorePermit;
use tracing::info;

use crate::auth_reconnect::lock::ReconnectLock as _;

use super::access::RefreshTrigger;
use super::generation::PoolGeneration;
use super::handle::PoolFuture;
use super::native::{NativePool, NativePoolError, NativePoolProvider};

pub(crate) type RetirementMark = Arc<Mutex<Option<StdInstant>>>;

pub type RecreateGateFuture<'borrowed> =
    Pin<Box<dyn Future<Output = Option<OwnedSemaphorePermit>> + Send + 'borrowed>>;

pub(super) fn retirement_hook() -> (RetirementMark, Hook) {
    let mark: RetirementMark = Arc::new(Mutex::new(None));
    let shared = Arc::clone(&mark);
    let hook = Hook::sync_fn(move |_client, metrics| {
        let retired_at = *shared.lock().unwrap_or_else(PoisonError::into_inner);
        if retired_at.is_some_and(|instant| metrics.created < instant) {
            return Err(HookError::message(
                "database session was created before the pool's last recreate",
            ));
        }
        Ok(())
    });
    (mark, hook)
}

pub struct NativePoolState {
    pub generation: u64,
    pub connected: bool,
}

// The workspace denies multiple_inherent_impl, so the serving pool's recreate operations live on this trait.
pub trait NativePoolRecreate: Send + Sync {
    #[must_use]
    fn observe(&self) -> NativePoolState;

    fn acquire_recreate_gate(&self, wait: Option<Duration>) -> RecreateGateFuture<'_>;

    fn recreate_locked(
        &self,
        expected_generation: Option<u64>,
    ) -> PoolFuture<'_, bool, NativePoolError>;
}

impl NativePoolRecreate for NativePool {
    fn observe(&self) -> NativePoolState {
        let generation = self.generation.load(Ordering::SeqCst);
        let connected = self.connected.load(Ordering::SeqCst);
        NativePoolState {
            generation,
            connected,
        }
    }

    fn acquire_recreate_gate(&self, wait: Option<Duration>) -> RecreateGateFuture<'_> {
        Box::pin(async move { self.recreate_gate.acquire(wait).await.ok().flatten() })
    }

    fn recreate_locked(
        &self,
        expected_generation: Option<u64>,
    ) -> PoolFuture<'_, bool, NativePoolError> {
        Box::pin(async move {
            let generation = self.generation.load(Ordering::SeqCst);
            if let Some(expected) = expected_generation
                && expected != generation
            {
                info!(
                    "Skipping database pool recreate: generation already replaced (current {generation} != expected {expected})."
                );
                return Ok(false);
            }
            // deadpool stamps Metrics.created with std::time::Instant, not the injected ReconnectClock, so the mark uses std Instant.
            *self
                .retired_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(StdInstant::now());
            drop(self.pool.retain(|_client, _metrics| false));
            let fresh = self
                .pool
                .get()
                .await
                .map_err(|source| NativePoolError::Open { source })?;
            drop(fresh);
            self.generation
                .store(generation.saturating_add(1_u64), Ordering::SeqCst);
            Ok(true)
        })
    }
}

#[must_use]
pub fn recovery_pool<T, C>(
    generation: &PoolGeneration<NativePoolProvider, T, C>,
    expected: Option<u64>,
) -> Option<Pool>
where
    T: RefreshTrigger,
    C: StdError + Send + Sync + 'static,
{
    let _guard = generation.replacement_lock.try_lock().ok()?;
    let observed = generation.observe();
    let pool = observed.handle?;
    (Some(observed.generation) == expected).then(|| pool.pool.clone())
}
