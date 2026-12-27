use std::io;
use std::sync::Arc;
use std::thread;

use tokio::sync::oneshot::error::RecvError;
use tokio::sync::{AcquireError, Semaphore, oneshot};
use tokio_util::task::TaskTracker;

#[derive(Debug, thiserror::Error)]
pub(super) enum WorkerError {
    #[error("the spend secret worker pool is closed")]
    Closed(#[from] AcquireError),
    #[error("the spend secret worker could not start")]
    Start(#[from] io::Error),
    #[error("the spend secret worker exited without a result")]
    MissingResult(#[from] RecvError),
}

// Success dispatch can occupy the entire Tokio blocking pool while awaiting this read.
pub(super) async fn off_runtime<Work, Output>(
    tasks: &TaskTracker,
    slots: &Arc<Semaphore>,
    work: Work,
) -> Result<Output, WorkerError>
where
    Work: FnOnce() -> Output + Send + 'static,
    Output: Send + 'static,
{
    let tracked = tasks.token();
    let permit = Arc::clone(slots).acquire_owned().await?;
    let (reply, result) = oneshot::channel();
    let _worker = thread::Builder::new()
        .name("spend-secret".to_owned())
        .spawn(move || {
            let _tracked = tracked;
            let _slot = permit;
            let _delivered = reply.send(work());
        })?;
    Ok(result.await?)
}
