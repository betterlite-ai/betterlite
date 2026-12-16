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
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::{JoinError, JoinSet};

use crate::config_boot::error::ConfigBootError;
use crate::config_boot::secret_manager::select_secret_manager;

pub(super) const RETIRE_QUEUE_CAPACITY: usize = 16;
const RETIRE_THREAD_NAME: &str = "secret-manager-retire";
// CyberArk rollback can clear its client and immediately install Vault.
const ROLLBACK_SLOTS: usize = 2;

pub(super) type RetireSender = mpsc::Sender<Arc<ManagerState>>;
pub(super) type RetirePermit = mpsc::OwnedPermit<Arc<ManagerState>>;
pub(super) type RetireSlots = Mutex<Vec<RetirePermit>>;

#[derive(Debug, Error)]
pub enum RetireWorkerError {
    #[error("could not start the secret manager retirement worker")]
    Start(#[source] io::Error),
    #[error("could not join the secret manager retirement worker")]
    Join(#[source] JoinError),
    #[error("the secret manager retirement worker panicked")]
    WorkerPanicked,
    #[error("the secret manager retirement queue is full")]
    Saturated,
    #[error("the secret manager retirement worker is closed")]
    Closed,
    #[error("the secret manager retirement permits were not preflighted")]
    NotPreflighted,
}

#[derive(Debug, Error)]
pub enum DirectInitializeError {
    #[error("could not reserve a retirement slot for the secret manager")]
    Retire(#[source] RetireWorkerError),
    #[error("could not select the secret manager")]
    Select(#[source] ConfigBootError),
}

impl<T> From<TrySendError<T>> for RetireWorkerError {
    fn from(error: TrySendError<T>) -> Self {
        match error {
            TrySendError::Full(_value) => Self::Saturated,
            TrySendError::Closed(_value) => Self::Closed,
        }
    }
}

#[derive(Default)]
pub(super) struct RetireLifecycle(Mutex<Option<JoinHandle<()>>>);

impl RetireLifecycle {
    fn join(&self) -> Result<(), RetireWorkerError> {
        let worker = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(RetireWorkerError::Closed)?;
        worker
            .join()
            .map_err(|_panic| RetireWorkerError::WorkerPanicked)
    }
}

impl Drop for RetireLifecycle {
    fn drop(&mut self) {
        let worker = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(worker_thread) = worker
            && worker_thread.join().is_err()
        {
            tracing::error!("the secret manager retirement worker panicked");
        }
    }
}

pub struct RetireLifecycleOwner {
    pub(super) lifecycle: Arc<RetireLifecycle>,
}

impl RetireLifecycleOwner {
    pub async fn shutdown(self) -> Result<(), RetireWorkerError> {
        let mut joins = JoinSet::new();
        joins.spawn_blocking(move || self.lifecycle.join());
        joins
            .join_next()
            .await
            .ok_or(RetireWorkerError::Closed)?
            .map_err(RetireWorkerError::Join)?
    }
}

#[derive(Clone)]
pub(super) struct RetireWorker {
    pub(super) sender: Option<RetireSender>,
    pub(super) slots: Arc<RetireSlots>,
    pub(super) lifecycle: Arc<RetireLifecycle>,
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
            .map_err(RetireWorkerError::Start)?;
        Ok(Self {
            sender: Some(sender),
            slots: Arc::default(),
            lifecycle: Arc::new(RetireLifecycle(Mutex::new(Some(worker_thread)))),
        })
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
        drop(reserved);
        Ok(())
    }

    pub(super) async fn shutdown(
        mut self,
        control: Option<Box<dyn SecretManagerSelection>>,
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
            self.lifecycle.join()
        });
        joins
            .join_next()
            .await
            .ok_or(RetireWorkerError::Closed)?
            .map_err(RetireWorkerError::Join)?
    }

    fn reserve(&self) -> Result<RetirePermit, RetireWorkerError> {
        let sender = self.sender.as_ref().ok_or(RetireWorkerError::Closed)?;
        sender
            .clone()
            .try_reserve_owned()
            .map_err(RetireWorkerError::from)
    }

    pub(super) fn take_preflight(&self) -> Result<RetirePermit, RetireWorkerError> {
        let mut reserved = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let permit = reserved.pop();
        drop(reserved);
        permit.ok_or(RetireWorkerError::NotPreflighted)
    }

    pub(super) fn take_or_reserve(&self) -> Result<RetirePermit, RetireWorkerError> {
        let mut reserved = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = reserved.pop();
        drop(reserved);
        taken.map_or_else(|| self.reserve(), Ok)
    }
}

pub struct SelectingSecretManager {
    pub(super) manager: SharedManager,
    pub(super) settings: Settings,
    pub(super) ssl_verify: Option<VerifySetting>,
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

    pub(super) fn into_control(self) -> (Box<dyn SecretManagerSelection>, RetireWorker) {
        // One clone enqueues retirements; the other owns the worker lifecycle across cancellation.
        let retirement = self.worker.clone();
        let control: Box<dyn SecretManagerSelection> =
            Box::new(PreflightedSelection { selection: self });
        (control, retirement)
    }

    fn apply_selection(
        &self,
        slot: &mut Option<RetirePermit>,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), ConfigBootError> {
        let manager = select_secret_manager(
            Some(system_name(kind)),
            &self.settings,
            None,
            &environment.values,
            self.ssl_verify.as_ref(),
        )?;
        if let Some(permit) = slot.take() {
            self.install(manager, permit);
        }
        Ok(())
    }

    fn install(&self, manager: ManagerState, permit: RetirePermit) {
        let mut current = self.manager.write().unwrap_or_else(PoisonError::into_inner);
        let previous = current.replace(Arc::new(manager));
        drop(current);
        if let Some(retired) = previous {
            permit.send(retired);
        }
    }

    fn clear_active_manager(&self, permit: RetirePermit) {
        let mut current = self.manager.write().unwrap_or_else(PoisonError::into_inner);
        let previous = current.take();
        drop(current);
        if let Some(manager) = previous {
            permit.send(manager);
        }
    }

    fn drop_preflighted_manager(&self) {
        let permit = match self.worker.take_preflight() {
            Ok(permit) => permit,
            Err(error) => {
                tracing::error!("could not retire the active secret manager: {error}");
                return;
            }
        };
        self.clear_active_manager(permit);
    }

    fn initialize_preflighted(
        &self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        let preflighted = self
            .worker
            .take_preflight()
            .map_err(|error| SecretManagerInitError {
                message: error.to_string(),
            })?;
        let mut slot = Some(preflighted);
        let outcome = self.apply_selection(&mut slot, kind, environment);
        if let Some(permit) = slot.take() {
            self.worker
                .slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(permit);
        }
        outcome.map_err(|error| SecretManagerInitError {
            message: error.to_string(),
        })
    }

    pub fn initialize_direct(
        &self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), DirectInitializeError> {
        let permit = self
            .worker
            .reserve()
            .map_err(DirectInitializeError::Retire)?;
        self.apply_selection(&mut Some(permit), kind, environment)
            .map_err(DirectInitializeError::Select)
    }
}

impl SecretManagerSelection for SelectingSecretManager {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        let current = self.manager.read().unwrap_or_else(PoisonError::into_inner);
        current.as_ref()?.system
    }

    fn drop_active_manager(&mut self) {
        let permit = match self.worker.take_or_reserve() {
            Ok(permit) => permit,
            Err(error) => {
                tracing::error!("could not retire the active secret manager: {error}");
                return;
            }
        };
        self.clear_active_manager(permit);
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.initialize_preflighted(kind, environment)
    }
}

struct PreflightedSelection {
    selection: SelectingSecretManager,
}

impl SecretManagerSelection for PreflightedSelection {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.selection.active_manager()
    }

    fn drop_active_manager(&mut self) {
        self.selection.drop_preflighted_manager();
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.selection.initialize_preflighted(kind, environment)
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
