use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_lookup::manager::{ManagerState, SharedManager};
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_management::config_override_support::state::SecretManagerInitError;
use betterlite_server_ops::db_settings_reload::ports::SecretManagerSelection;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::{JoinError, JoinSet};

use crate::config_boot::secret_manager::select_secret_manager;

pub(super) const RETIRE_QUEUE_CAPACITY: usize = 16;
const RETIRE_THREAD_NAME: &str = "secret-manager-retire";
const RETIRE_JOIN_THREAD_NAME: &str = "secret-manager-join";
// CyberArk rollback can clear its client and immediately install Vault.
const ROLLBACK_SLOTS: usize = 2;

type RetireSender = mpsc::Sender<Arc<ManagerState>>;
type RetirePermit = mpsc::OwnedPermit<Arc<ManagerState>>;
type RetireSlots = Mutex<Vec<RetirePermit>>;

#[derive(Debug, Error)]
pub enum RetireWorkerError {
    #[error("could not start the secret manager retirement worker")]
    Start {
        #[source]
        source: io::Error,
    },
    #[error("could not join the secret manager retirement worker")]
    Join {
        #[source]
        source: JoinError,
    },
    #[error("the secret manager retirement worker panicked")]
    WorkerPanicked,
    #[error("the secret manager retirement queue is full")]
    Saturated,
    #[error("the secret manager retirement worker is closed")]
    Closed,
}

impl<T> From<TrySendError<T>> for RetireWorkerError {
    fn from(error: TrySendError<T>) -> Self {
        match error {
            TrySendError::Full(_value) => Self::Saturated,
            TrySendError::Closed(_value) => Self::Closed,
        }
    }
}

pub(super) struct RetireWorker {
    sender: Option<RetireSender>,
    worker_thread: Option<JoinHandle<()>>,
    slots: Arc<RetireSlots>,
}

impl RetireWorker {
    fn start() -> Result<Self, RetireWorkerError> {
        let (sender, mut receiver) = mpsc::channel::<Arc<ManagerState>>(RETIRE_QUEUE_CAPACITY);
        let worker_thread = thread::Builder::new()
            .name(RETIRE_THREAD_NAME.to_owned())
            .spawn(move || {
                while let Some(manager) = receiver.blocking_recv() {
                    drop(manager);
                }
            })
            .map_err(|source| RetireWorkerError::Start { source })?;
        Ok(Self {
            sender: Some(sender),
            worker_thread: Some(worker_thread),
            slots: Arc::default(),
        })
    }

    #[cfg(test)]
    pub(super) fn closed_for_test() -> Self {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        Self {
            sender: Some(sender),
            worker_thread: None,
            slots: Arc::default(),
        }
    }

    pub(super) fn preflight(&self) -> Result<(), RetireWorkerError> {
        // The reloader mutex excludes other producers until the override finishes.
        let sender = self.sender.as_ref().ok_or(RetireWorkerError::Closed)?;
        let mut reserved = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        reserved.clear();
        let mut fresh = Vec::with_capacity(ROLLBACK_SLOTS);
        for _slot in 0..ROLLBACK_SLOTS {
            fresh.push(sender.clone().try_reserve_owned()?);
        }
        *reserved = fresh;
        Ok(())
    }

    pub(super) async fn shutdown(
        mut self,
        control: Box<dyn SecretManagerSelection>,
    ) -> Result<(), RetireWorkerError> {
        let mut joins = JoinSet::new();
        joins.spawn_blocking(move || {
            // The control may own the last blocking Vault client as well as a sender.
            drop(control);
            self.slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            drop(self.sender.take());
            let worker = self.worker_thread.take().ok_or(RetireWorkerError::Closed)?;
            worker
                .join()
                .map_err(|_panic| RetireWorkerError::WorkerPanicked)
        });
        joins
            .join_next()
            .await
            .ok_or(RetireWorkerError::Closed)?
            .map_err(|source| RetireWorkerError::Join { source })?
    }

    fn reserve(&self) -> Result<RetirePermit, RetireWorkerError> {
        let sender = self.sender.as_ref().ok_or(RetireWorkerError::Closed)?;
        sender
            .clone()
            .try_reserve_owned()
            .map_err(RetireWorkerError::from)
    }
}

fn join_retire_worker(worker_thread: JoinHandle<()>) {
    if worker_thread.join().is_err() {
        tracing::error!("the secret manager retirement worker panicked");
    }
}

impl Drop for RetireWorker {
    fn drop(&mut self) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        drop(self.sender.take());
        let Some(worker_thread) = self.worker_thread.take() else {
            return;
        };
        if Handle::try_current().is_ok() && !worker_thread.is_finished() {
            // A cancelled async owner must not block its executor while the worker drains.
            let spawned = thread::Builder::new()
                .name(RETIRE_JOIN_THREAD_NAME.to_owned())
                .spawn(move || join_retire_worker(worker_thread));
            if let Err(error) = spawned {
                tracing::error!(%error, "could not start the secret manager retirement joiner");
            }
            return;
        }
        join_retire_worker(worker_thread);
    }
}

pub struct SelectingSecretManager {
    manager: SharedManager,
    settings: Settings,
    ssl_verify: Option<VerifySetting>,
    pub(super) worker: RetireWorker,
}

impl SelectingSecretManager {
    pub fn new(
        manager: SharedManager,
        settings: Settings,
        ssl_verify: Option<VerifySetting>,
    ) -> Result<Self, RetireWorkerError> {
        Ok(Self {
            manager,
            settings,
            ssl_verify,
            worker: RetireWorker::start()?,
        })
    }

    pub(super) fn into_control(mut self) -> (Box<dyn SecretManagerSelection>, RetireWorker) {
        // The trait object can enqueue retirements, but its owner must be able to await shutdown.
        let retirement = RetireWorker {
            sender: self.worker.sender.clone(),
            worker_thread: self.worker.worker_thread.take(),
            slots: Arc::clone(&self.worker.slots),
        };
        (Box::new(self), retirement)
    }
}

impl SecretManagerSelection for SelectingSecretManager {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        let current = self.manager.read().unwrap_or_else(PoisonError::into_inner);
        current.as_ref()?.system
    }

    fn drop_active_manager(&mut self) {
        // Preflight supplies the slot for an override; direct calls reserve one.
        let reserved = self
            .worker
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let permit = match reserved {
            Some(permit) => permit,
            None => match self.worker.reserve() {
                Ok(permit) => permit,
                Err(error) => {
                    tracing::error!("could not retire the active secret manager: {error}");
                    return;
                }
            },
        };
        let mut current = self.manager.write().unwrap_or_else(PoisonError::into_inner);
        let previous = current.take();
        drop(current);
        if let Some(manager) = previous {
            permit.send(manager);
        }
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        // Preflight reserves rollback slots so an override consumes them after its database read.
        let Some(permit) = self
            .worker
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
        else {
            return Err(SecretManagerInitError {
                message: "the secret manager selection was not preflighted".to_owned(),
            });
        };
        let selected = select_secret_manager(
            Some(system_name(kind)),
            &self.settings,
            None,
            &environment.values,
            self.ssl_verify.as_ref(),
        );
        match selected {
            Ok(manager) => {
                let mut current = self.manager.write().unwrap_or_else(PoisonError::into_inner);
                let previous = current.replace(Arc::new(manager));
                drop(current);
                if let Some(retired) = previous {
                    permit.send(retired);
                }
                Ok(())
            }
            Err(error) => {
                self.worker
                    .slots
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(permit);
                Err(SecretManagerInitError {
                    message: error.to_string(),
                })
            }
        }
    }
}

#[must_use]
pub(super) const fn system_name(system: KeyManagementSystem) -> &'static str {
    match system {
        KeyManagementSystem::AwsKms => "aws_kms",
        KeyManagementSystem::AwsSecretManager => "aws_secret_manager",
        KeyManagementSystem::GoogleSecretManager => "google_secret_manager",
        KeyManagementSystem::GoogleKms => "google_kms",
        KeyManagementSystem::HashicorpVault => "hashicorp_vault",
        KeyManagementSystem::Cyberark => "cyberark",
        KeyManagementSystem::AzureKeyVault => "azure_key_vault",
        KeyManagementSystem::Local => "local",
        KeyManagementSystem::Custom => "custom",
    }
}
