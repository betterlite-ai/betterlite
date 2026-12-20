use std::future::Future;
use std::sync::Mutex;

use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::sync_bridge::error::SyncBridgeError;

pub struct SyncRuntime {
    tasks: Mutex<JoinSet<()>>,
    runtime: Runtime,
}

impl SyncRuntime {
    pub fn new() -> Result<Self, SyncBridgeError> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("litellm-harness-loop")
            .enable_all()
            .build()
            .map_err(SyncBridgeError::RuntimeStart)?;
        Ok(Self {
            tasks: Mutex::new(JoinSet::new()),
            runtime,
        })
    }

    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = match self.tasks.lock() {
            Ok(tasks) => tasks,
            Err(poisoned) => poisoned.into_inner(),
        };
        while let Some(joined) = tasks.try_join_next() {
            if let Err(error) = joined {
                tracing::warn!(error = %error, "harness: a sync bridge task panicked");
            }
        }
        let _task = tasks.spawn_on(future, self.runtime.handle());
    }

    pub fn run<F, T>(&self, name: &'static str, future: F) -> Result<T, SyncBridgeError>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        ensure_sync_context(name)?;
        let (sender, receiver) = oneshot::channel();
        self.spawn(async move {
            if sender.send(future.await).is_err() {
                tracing::debug!("harness: the sync caller stopped waiting before its result");
            }
        });
        match self.runtime.block_on(receiver) {
            Ok(output) => Ok(output),
            Err(_dropped) => Err(SyncBridgeError::LoopLost),
        }
    }
}

pub(crate) fn ensure_sync_context(name: &'static str) -> Result<(), SyncBridgeError> {
    if Handle::try_current().is_ok() {
        return Err(SyncBridgeError::InRunningLoop { name });
    }
    Ok(())
}
