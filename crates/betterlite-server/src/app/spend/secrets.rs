use std::io;
use std::sync::Arc;
use std::thread;

use tokio::sync::{AcquireError, Semaphore};
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

#[derive(Debug, thiserror::Error)]
pub(super) enum WorkerError {
    #[error("the spend secret worker pool is closed")]
    Closed(#[from] AcquireError),
    #[error("the spend secret worker could not start")]
    Start(#[from] io::Error),
    #[error("the spend secret worker panicked")]
    Panicked,
    #[error("the spend secret task did not finish")]
    Join(#[from] JoinError),
}

// The spend tracker owns the thread join even if the request is cancelled.
pub(super) async fn off_runtime<Work, Output>(
    tasks: &TaskTracker,
    slots: &Arc<Semaphore>,
    work: Work,
) -> Result<Output, WorkerError>
where
    Work: FnOnce() -> Output + Send + 'static,
    Output: Send + 'static,
{
    let permit = Arc::clone(slots).acquire_owned().await?;
    tasks
        .spawn_blocking(move || {
            let worker = thread::Builder::new()
                .name("spend-secret".to_owned())
                .spawn(work)?;
            let result = worker.join().map_err(|_panic| WorkerError::Panicked);
            drop(permit);
            result
        })
        .await?
}
