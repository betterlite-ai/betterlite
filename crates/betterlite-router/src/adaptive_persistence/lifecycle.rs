use std::mem;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError, Weak};

use betterlite_cache::write_completion::tracker::CACHE_WRITE_FLUSH_TIMEOUT;
use tokio::runtime::Handle;
use tokio::time::{sleep, timeout};

use super::FLUSH_INTERVAL;
use super::flush::{FlushKind, flush};
use super::load::load_state_from_db;
use super::service::AdaptivePersistence;
use super::store::AdaptiveStore;

// the composition root starts this loop instead of the constructor, and it dies with the last holder
pub fn start<S>(service: &Arc<AdaptivePersistence<S>>)
where
    S: AdaptiveStore + 'static,
{
    if Handle::try_current().is_err() {
        tracing::warn!("the adaptive router flush needs a running runtime; it was not started");
        return;
    }
    let owner = Arc::downgrade(service);
    let mut sync = service.sync.lock().unwrap_or_else(PoisonError::into_inner);
    sync.abort_all();
    while sync.try_join_next().is_some() {}
    drop(sync.spawn(run_periodic(owner)));
}

pub fn cancel_sync_task<S>(service: &AdaptivePersistence<S>)
where
    S: AdaptiveStore,
{
    service
        .sync
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .abort_all();
}

// no LiteLLM counterpart: stop the periodic task, drain both aggregators, warn past the 5-second deadline
pub async fn shutdown<S>(service: &AdaptivePersistence<S>)
where
    S: AdaptiveStore,
{
    cancel_sync_task(service);
    let mut sync = mem::take(&mut *service.sync.lock().unwrap_or_else(PoisonError::into_inner));
    while sync.join_next().await.is_some() {}
    let drain = async {
        flush(service, FlushKind::State).await;
        flush(service, FlushKind::Sessions).await;
    };
    if timeout(CACHE_WRITE_FLUSH_TIMEOUT, drain).await.is_err() {
        tracing::warn!(
            router = %service.router_name,
            "the adaptive router shutdown drain ran out of time; the remaining rows are discarded"
        );
    }
}

// the flusher's lazy state load, for an adaptive router registered after the proxy boot
async fn ensure_state_loaded<S>(service: &AdaptivePersistence<S>)
where
    S: AdaptiveStore,
{
    if service.loaded.load(Ordering::SeqCst) {
        return;
    }
    let _report = load_state_from_db(service).await;
}

// one loop iteration: the lazy load, then the state flush, then the session flush
async fn flush_tick<S>(service: &AdaptivePersistence<S>)
where
    S: AdaptiveStore,
{
    ensure_state_loaded(service).await;
    flush(service, FlushKind::State).await;
    flush(service, FlushKind::Sessions).await;
}

// _adaptive_router_flusher_loop: the fixed wait comes first, so the proxy serves before the first write
async fn run_periodic<S>(owner: Weak<AdaptivePersistence<S>>)
where
    S: AdaptiveStore + 'static,
{
    while let Some(service) = owner.upgrade() {
        sleep(FLUSH_INTERVAL).await;
        flush_tick(&service).await;
        drop(service);
    }
}
