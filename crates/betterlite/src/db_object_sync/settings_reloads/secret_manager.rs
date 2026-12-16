use betterlite_config::sections::key_management_settings::Settings;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_lookup::manager::{ManagerState, SharedManager};
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_management::config_override_support::state::SecretManagerInitError;
use betterlite_server_ops::db_settings_reload::ports::SecretManagerSelection;
use std::sync::{Arc, PoisonError};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc;

use crate::config_boot::secret_manager::select_secret_manager;

const RETIRE_QUEUE_CAPACITY: usize = 16;
const RETIRE_THREAD_NAME: &str = "secret-manager-retire";

struct RetireWorker {
    sender: Option<mpsc::Sender<Arc<ManagerState>>>,
    worker_thread: Option<JoinHandle<()>>,
}

impl RetireWorker {
    fn start() -> Self {
        let (sender, mut receiver) = mpsc::channel::<Arc<ManagerState>>(RETIRE_QUEUE_CAPACITY);
        let worker_thread = thread::Builder::new()
            .name(RETIRE_THREAD_NAME.to_owned())
            .spawn(move || {
                while let Some(manager) = receiver.blocking_recv() {
                    drop(manager);
                }
            })
            .ok();
        Self {
            sender: Some(sender),
            worker_thread,
        }
    }

    fn retire(&self, previous: Option<Arc<ManagerState>>) {
        let Some(manager) = previous else {
            return;
        };
        let fallback = match self.sender.as_ref() {
            Some(sender) => match sender.try_send(manager) {
                Ok(()) => return,
                Err(error) => error.into_inner(),
            },
            None => manager,
        };
        let spawned = thread::Builder::new()
            .name(RETIRE_THREAD_NAME.to_owned())
            .spawn(move || drop(fallback));
        if let Err(error) = spawned {
            tracing::error!("could not start the secret manager retirement worker: {error}");
        }
    }
}

impl Drop for RetireWorker {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker_thread) = self.worker_thread.take()
            && let Err(_panic) = worker_thread.join()
        {
            // A failed retirement worker must not unwind a service destructor.
        }
    }
}

pub struct SelectingSecretManager {
    pub manager: SharedManager,
    pub settings: Settings,
    pub ssl_verify: Option<VerifySetting>,
    worker: RetireWorker,
}

impl SelectingSecretManager {
    #[must_use]
    pub fn new(
        manager: SharedManager,
        settings: Settings,
        ssl_verify: Option<VerifySetting>,
    ) -> Self {
        Self {
            manager,
            settings,
            ssl_verify,
            worker: RetireWorker::start(),
        }
    }
}

impl SecretManagerSelection for SelectingSecretManager {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        let current = self
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        current.as_ref()?.system
    }

    fn drop_active_manager(&mut self) {
        let mut current = self.manager.write().unwrap_or_else(PoisonError::into_inner);
        let previous = current.take();
        drop(current);
        self.worker.retire(previous);
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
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
                self.worker.retire(previous);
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
