use std::io;
use std::sync::{Arc, PoisonError};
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
// CyberArk rollback can clear its client and immediately install Vault.
const ROLLBACK_SLOTS: usize = 2;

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

pub(super) struct RetireWorker {
    sender: Option<mpsc::Sender<Arc<ManagerState>>>,
    worker_thread: Option<JoinHandle<()>>,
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
        })
    }

    pub(super) fn ready(&self) -> bool {
        // The reloader mutex excludes other producers until the override finishes.
        if self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.try_reserve_many(ROLLBACK_SLOTS).is_ok())
        {
            return true;
        }
        tracing::error!("deferring secret manager reload until retirement capacity is available");
        false
    }

    pub(super) async fn shutdown(mut self) -> Result<(), RetireWorkerError> {
        drop(self.sender.take());
        let worker = self.worker_thread.take().ok_or(RetireWorkerError::Closed)?;
        let mut joins = JoinSet::new();
        joins.spawn_blocking(move || {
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

    fn reserve(&self) -> Result<mpsc::Permit<'_, Arc<ManagerState>>, RetireWorkerError> {
        let sender = self.sender.as_ref().ok_or(RetireWorkerError::Closed)?;
        sender.try_reserve().map_err(|error| match error {
            TrySendError::Full(()) => RetireWorkerError::Saturated,
            TrySendError::Closed(()) => RetireWorkerError::Closed,
        })
    }
}

impl Drop for RetireWorker {
    fn drop(&mut self) {
        drop(self.sender.take());
        // On a runtime the closed queue lets the worker drain and exit; shutdown joins off the runtime.
        if Handle::try_current().is_ok() {
            return;
        }
        if let Some(worker_thread) = self.worker_thread.take()
            && let Err(_panic) = worker_thread.join()
        {
            tracing::error!("the secret manager retirement worker panicked");
        }
    }
}

pub struct SelectingSecretManager {
    manager: SharedManager,
    settings: Settings,
    ssl_verify: Option<VerifySetting>,
    worker: RetireWorker,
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
        let permit = match self.worker.reserve() {
            Ok(permit) => permit,
            Err(error) => {
                tracing::error!("could not retire the active secret manager: {error}");
                return;
            }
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
        let permit = self
            .worker
            .reserve()
            .map_err(|error| SecretManagerInitError {
                message: error.to_string(),
            })?;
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
            Err(error) => Err(SecretManagerInitError {
                message: error.to_string(),
            }),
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
