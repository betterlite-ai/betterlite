use std::sync::Arc;
use std::thread;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use crate::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials, SecretBillingCredentials,
};
use crate::spend::capture_rate::store::{CapturedSpendSource, PostgresCapturedSpend};
use crate::spend::capture_route::handler::CaptureRateHandle;
use crate::state::ServerState;

#[derive(Clone)]
struct LiveBilling {
    secrets: LiveSecrets,
    tasks: TaskTracker,
    slots: Arc<Semaphore>,
}

#[async_trait]
impl BillingCredentials for LiveBilling {
    fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let environment = self.secrets.environment.blocking_lock().clone();
        SecretBillingCredentials {
            lookup: &self.secrets.lookup,
            environment: &environment,
        }
        .admin_key()
    }

    async fn resolve(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let permit = Arc::clone(&self.slots).acquire_owned().await?;
        let billing = self.clone();
        // Tokio's blocking pool still enters the runtime, which Vault's blocking transport rejects.
        self.tasks
            .spawn_blocking(move || {
                let worker = thread::Builder::new()
                    .name("billing-credential".to_owned())
                    .spawn(move || billing.admin_key())?;
                let result = worker
                    .join()
                    .map_err(|_panic| BillingCredentialError::Panicked)?;
                drop(permit);
                result
            })
            .await?
    }
}

pub(super) fn capture_handle(state: &ServerState) -> CaptureRateHandle {
    let shared = &state.shared;
    let spend = shared
        .db
        .as_deref()
        .cloned()
        .map(|store| -> Arc<dyn CapturedSpendSource> { Arc::new(PostgresCapturedSpend { store }) });
    CaptureRateHandle {
        spend,
        http_get: Arc::new(shared.http.clone()),
        credentials: Arc::new(LiveBilling {
            secrets: shared.live_secrets.clone(),
            tasks: state.auth_key_lookup.tasks.clone(),
            slots: Arc::new(Semaphore::new(4)),
        }),
    }
}
