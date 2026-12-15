use std::io;
use std::sync::{Arc, PoisonError};
use std::thread::{self, JoinHandle};

use betterlite_secret_managers::secret_lookup::SecretLookup;
use tokio::sync::oneshot;

use crate::db_config_overlay::environ::Workers;

#[derive(Debug, thiserror::Error)]
pub(crate) enum OffRuntimeError {
    #[error("the shared background worker pool is unavailable")]
    Unavailable,
    #[error("the background worker thread could not be started")]
    Start {
        #[source]
        source: io::Error,
    },
}

pub(crate) async fn run_off_runtime<Work, Output>(
    workers: &Workers,
    work: Work,
) -> Result<Output, OffRuntimeError>
where
    Work: FnOnce() -> Output + Send + 'static,
    Output: Send + 'static,
{
    let permit = Arc::clone(&workers.slots)
        .acquire_owned()
        .await
        .map_err(|_closed| OffRuntimeError::Unavailable)?;
    let (reply, received) = oneshot::channel();
    let handle = thread::Builder::new()
        .name("background-job-worker".to_owned())
        .spawn(move || {
            let value = work();
            drop(permit);
            let _delivered = reply.send(value);
        })
        .map_err(|source| OffRuntimeError::Start { source })?;
    track_worker(workers, handle);
    received
        .await
        .map_err(|_error| OffRuntimeError::Unavailable)
}

fn track_worker(workers: &Workers, handle: JoinHandle<()>) {
    let mut running = workers.live.lock().unwrap_or_else(PoisonError::into_inner);
    running.retain(|worker| !worker.is_finished());
    running.push(handle);
}

pub(crate) fn merge_oidc_cache(target: &SecretLookup, fetched: SecretLookup) {
    let tokens = fetched
        .oidc_cache
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let mut cache = target
        .oidc_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.extend(tokens);
}
